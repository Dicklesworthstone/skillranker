//! Live ranking from one explicitly selected, repeatable session source.
//!
//! The terminal remains responsive while a region-owned blocking worker drives
//! one ordinary bounded ranking invocation. Cancellation reaches that
//! invocation's Cx. An incomplete runtime drain withholds selection and reports
//! unknown work; the driver never starts a skill loader or shell.
//! Started filesystem leaves retain the same bounded-local-filesystem contract
//! as `sr rank` and cannot be forcibly preempted by a terminal key.

use super::*;
use crate::cli::{ConfigFiles, Failure};
use crate::experiments::{TUI_SCHEMA, TuiCandidateRow};
use crate::limits::DurationMillis;
use crate::output::OutputDocument;
use crate::pipeline::{RankArgs, TuiScope, TuiScopeBinding};
use crate::runtime::{EntryClock, ProcessInvocation};
use asupersync::runtime::{TaskHandle, yield_now};
use serde::Serialize;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const CLEANUP_BUDGET: Duration = Duration::from_secs(1);

/// A key can cancel before the worker has constructed its bounded runtime.
/// Registration checks the flag again while holding the same short-lived lock.
#[derive(Default)]
struct Cancellation {
    requested: AtomicBool,
    invocation: Mutex<Option<Cx>>,
}

impl Cancellation {
    fn cancel(&self) {
        self.requested.store(true, Ordering::Release);
        if let Some(cx) = self
            .invocation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cx.cancel_with(CancelKind::User, Some("live TUI refresh cancelled"));
        }
    }

    fn register(&self, cx: &Cx) {
        let mut slot = self
            .invocation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(cx.clone());
        if self.requested.load(Ordering::Acquire) {
            cx.cancel_with(CancelKind::User, Some("live TUI refresh cancelled"));
        }
    }

    fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
}

struct Evaluated {
    document: OutputDocument,
    scope: Option<TuiScope>,
}

fn evaluate(
    args: RankArgs,
    binding: TuiScopeBinding,
    cancel: &Cancellation,
) -> Result<Evaluated, Failure> {
    let clock = EntryClock::capture()
        .map_err(|_| (6, "timeout", "Live ranking clock unavailable".into()))?;
    if cancel.requested() {
        return Err((
            6,
            "timeout",
            "Live ranking cancelled before admission".into(),
        ));
    }
    // Each accepted refresh gets a fresh clock, but configuration reading,
    // provider work and cleanup all consume that one invocation's budget.
    let timeout = ConfigFiles::new(args.workspace.clone(), args.user_config_root.clone())
        .load(&clock, args.sources.clone())
        .map_or(clock.deadline().total().as_millis(), |resolved| {
            resolved.effective().timeout_ms()
        });
    let clock = DurationMillis::new("timeout_ms", timeout, crate::config::MAX_TIMEOUT_MS)
        .map_err(crate::runtime::RuntimeError::from)
        .and_then(|total| clock.with_total(total))
        .map_err(|_| (6, "timeout", "Live ranking deadline unavailable".into()))?;
    let invocation = ProcessInvocation::from_clock(clock)
        .map_err(|_| (6, "timeout", "Live ranking runtime unavailable".into()))?;
    let outcome = invocation
        .request_cx()
        .map_err(|_| (6, "timeout", "Live ranking context unavailable".into()))
        .and_then(|cx| {
            cancel.register(&cx);
            // The terminal driver owns signal delivery and the cancellation
            // bridge. This worker must never compete for terminal input.
            invocation
                .runtime()
                .block_on(crate::pipeline::execute_pipeline_for_tui(
                    &invocation,
                    &cx,
                    args,
                    None,
                    &binding,
                ))
        });
    let scope = outcome
        .as_ref()
        .ok()
        .and_then(|value| value.tui_scope.clone());
    let ledger_recorded = outcome.as_ref().is_ok_and(|value| value.ledger_recorded);
    let completed = outcome.as_ref().map_or_else(
        |_| {
            clock
                .admit_new_work()
                .map(|_| ())
                .map_err(|_| (6, "timeout", "Live ranking exceeded its deadline".into()))
        },
        |value| crate::cli::rank_work_completed(&clock, value.completed_at),
    );
    let document = crate::cli::finish_rank_invocation(
        invocation,
        outcome.map(|value| value.document),
        ledger_recorded,
    )?;
    let document = match crate::cli::validate_rank_completion(completed, &document) {
        Ok(()) => document,
        Err(error) => crate::cli::rank_failure_receipt(
            document,
            error,
            clock.now().as_millis(),
            ledger_recorded,
        )?,
    };
    Ok(Evaluated { document, scope })
}

#[derive(Clone)]
enum Work {
    Rank,
    Select(TuiCandidateRow),
}

struct Running {
    generation: u64,
    work: Work,
    cancel: Arc<Cancellation>,
    task: TaskHandle<Result<Evaluated, Failure>>,
}

/// These are observed totals across all settled ranking generations, including
/// discarded results. An absent receipt is unknown cost, never zero requests.
#[derive(Default, Serialize)]
struct Usage {
    requests: u64,
    http_attempts: u64,
    input_tokens: u64,
    output_tokens: u64,
    unknown_usage_attempts: u64,
    missing_receipts: u64,
}

impl Usage {
    fn record(&mut self, result: &Result<Evaluated, Failure>) {
        let Some(usage) = result.as_ref().ok().and_then(|value| {
            value
                .document
                .as_value()
                .get("usage")
                .and_then(Value::as_object)
        }) else {
            self.missing_receipts = self.missing_receipts.saturating_add(1);
            return;
        };
        for (field, total) in [
            ("requests", &mut self.requests),
            ("http_attempts", &mut self.http_attempts),
            ("input_tokens", &mut self.input_tokens),
            ("output_tokens", &mut self.output_tokens),
            ("unknown_usage_attempts", &mut self.unknown_usage_attempts),
        ] {
            if let Some(value) = usage.get(field).and_then(Value::as_u64) {
                *total = total.saturating_add(value);
            } else {
                self.missing_receipts = self.missing_receipts.saturating_add(1);
            }
        }
    }
}

struct Coordinator {
    state: TuiState,
    distribution: Option<Value>,
    scope: Option<TuiScope>,
    binding: TuiScopeBinding,
    pending_refresh: bool,
    last_start_ms: Option<u64>,
    last_finish_ms: Option<u64>,
    running: Option<Running>,
    usage: Usage,
    refreshes_started: u64,
    refreshes_completed: u64,
    discarded_generations: u64,
}

impl Coordinator {
    fn new() -> Self {
        let mut state = TuiState::empty();
        state.decision = "refreshing".into();
        state.reason = "initial-ranking".into();
        state.freshness = "pending".into();
        Self {
            state,
            distribution: None,
            scope: None,
            binding: TuiScopeBinding::default(),
            pending_refresh: true,
            last_start_ms: None,
            last_finish_ms: None,
            running: None,
            usage: Usage::default(),
            refreshes_started: 0,
            refreshes_completed: 0,
            discarded_generations: 0,
        }
    }

    fn replace(&mut self, mut next: TuiState) {
        next.watch_enabled = self.state.watch_enabled;
        next.show_evidence = self.state.show_evidence;
        next.active_generation = self.state.active_generation;
        self.state = next;
        self.distribution = None;
    }

    fn unavailable(&mut self, reason: &str) {
        let mut next = TuiState::empty();
        next.reason = reason.to_owned();
        next.freshness = "unavailable".into();
        self.replace(next);
    }

    fn request_refresh(&mut self) {
        if !self.pending_refresh {
            self.state.active_generation = self.state.active_generation.saturating_add(1);
        }
        self.pending_refresh = true;
        if let Some(running) = &self.running {
            running.cancel.cancel();
        }
        // An old row must stop being selectable as soon as refresh is asked
        // for, including a key burst containing both `r` and a number.
        let mut next = TuiState::empty();
        next.decision = "refreshing".into();
        next.reason = "refresh-queued".into();
        next.freshness = "pending".into();
        self.replace(next);
    }

    fn ready_to_start(&self, now_ms: u64) -> bool {
        self.running.is_none()
            && self.pending_refresh
            && self
                .last_start_ms
                .is_none_or(|last| now_ms.saturating_sub(last) >= MIN_WATCH_INTERVAL_MS)
    }

    fn request_watch_if_due(&mut self, now_ms: u64) -> bool {
        if self.state.watch_enabled
            && self.running.is_none()
            && !self.pending_refresh
            && self
                .last_finish_ms
                .is_some_and(|last| now_ms.saturating_sub(last) >= MIN_WATCH_INTERVAL_MS)
        {
            self.request_refresh();
            true
        } else {
            false
        }
    }

    fn start(
        &mut self,
        cx: &Cx,
        args: &RankArgs,
        work: Work,
        now_ms: u64,
    ) -> Result<(), ExperimentError> {
        debug_assert!(self.running.is_none());
        let mut args = args.clone();
        if let Work::Select(target) = &work {
            let id = crate::identity::SkillId::new(&target.skill_id).map_err(|_| {
                ExperimentError::InvalidInput("Invalid selected skill identity".into())
            })?;
            args.require_skills = vec![id];
            // Local manual selection must not make another model request,
            // alter observational denominators, or open persistent stores.
            args.gate = crate::effects::EffectGate::new(
                crate::privacy::EffectFlags {
                    offline: true,
                    no_cache: true,
                    no_ledger: true,
                    no_persist: true,
                    ..Default::default()
                },
                crate::effects::Scope::Rank,
            )
            .map_err(|_| ExperimentError::InvalidInput("Invalid local selection policy".into()))?;
        }
        let cancel = Arc::new(Cancellation::default());
        let worker_cancel = cancel.clone();
        let binding = self.binding.clone();
        let task = cx
            .spawn_blocking(move |child| {
                if child.is_cancel_requested() {
                    worker_cancel.cancel();
                }
                evaluate(args, binding, &worker_cancel)
            })
            .map_err(|_| terminal_error("live worker admission"))?;
        if matches!(work, Work::Rank) {
            self.last_start_ms = Some(now_ms);
            self.pending_refresh = false;
            self.refreshes_started = self.refreshes_started.saturating_add(1);
            self.state.reason = "ranking".into();
        } else {
            self.state.freshness = "checking-selection".into();
        }
        self.running = Some(Running {
            generation: self.state.active_generation,
            work,
            cancel,
            task,
        });
        Ok(())
    }

    fn selected_target(&self, key: char, now_ms: u64) -> Option<TuiCandidateRow> {
        if self.running.is_some() || self.pending_refresh || self.scope.is_none() {
            return None;
        }
        let mut state = self.state.clone();
        state
            .handle_key(key, now_ms)
            .then_some(state.selected_skill)
            .flatten()
    }

    /// Consume only an actually completed worker. A superseded generation
    /// contributes accounting and initial scope, but never visible advice.
    fn settle(&mut self, now_ms: u64, publish: bool) -> (bool, bool) {
        let Some(running) = self.running.as_mut() else {
            return (false, false);
        };
        let result = match running.task.try_join() {
            Ok(None) => return (false, false),
            Ok(Some(result)) => result,
            Err(_) => Err((6, "timeout", "Live ranking worker did not settle".into())),
        };
        let running = self.running.take().expect("completed worker is owned");
        if matches!(running.work, Work::Rank) {
            self.usage.record(&result);
            self.refreshes_completed = self.refreshes_completed.saturating_add(1);
            self.last_finish_ms = Some(now_ms);
        }
        // The source is bound before roster or provider work. That identity
        // survives cancellation, a lost receipt, and failed runtime cleanup.
        self.scope = self.binding.snapshot();
        if !publish
            || running.cancel.requested()
            || running.generation != self.state.active_generation
        {
            self.discarded_generations = self.discarded_generations.saturating_add(1);
            return (true, false);
        }
        let evaluated = match result {
            Ok(value) => value,
            Err((_, reason, _)) => {
                self.unavailable(reason);
                return (true, false);
            }
        };
        if evaluated.document.as_value()["decision"] != "unavailable"
            && evaluated.scope != self.scope
        {
            self.unavailable("superseded");
            return (true, false);
        }
        let mut next = state_from_document(&evaluated.document);
        if let Work::Select(target) = running.work {
            let usage = &evaluated.document.as_value()["usage"];
            let matched = next
                .candidates
                .iter()
                .find(|candidate| {
                    candidate.skill_id == target.skill_id
                        && candidate.invocation_name == target.invocation_name
                        && candidate.content_hash == target.content_hash
                })
                .cloned();
            if next.decision != "explicit"
                || matched.is_none()
                || usage["http_attempts"].as_u64() != Some(0)
                || usage["requests"].as_u64() != Some(0)
            {
                let reason = if next.decision == "unavailable" {
                    next.reason.as_str()
                } else {
                    "selection-changed"
                };
                self.unavailable(reason);
                return (true, false);
            }
            let mut selected = matched.expect("checked selected target");
            selected.rank_score = None;
            selected.fit = None;
            next.candidates = vec![selected.clone()];
            next.selected_skill = Some(selected);
            next.reason = "selected-local-reference".into();
            self.replace(next);
            return (true, true);
        }
        self.replace(next);
        if matches!(self.state.decision.as_str(), "ranked" | "abstain") {
            let value = evaluated.document.as_value();
            self.distribution = Some(json!({
                "none_probability": value["none_probability"],
                "omitted_rank_mass": value["omitted_rank_mass"],
                "candidates": value["skills"].as_array().into_iter().flatten().take(5)
                    .map(|skill| json!({
                        "skill_id": skill["skill_id"],
                        "wide_probability": skill["wide_probability"],
                        "rerank_probability": skill["rerank_probability"],
                    })).collect::<Vec<_>>(),
            }));
        }
        (true, false)
    }

    fn cancel(&self) {
        if let Some(running) = &self.running {
            running.cancel.cancel();
        }
    }
}

fn state_from_document(document: &OutputDocument) -> TuiState {
    let value = document.as_value();
    let mut state = TuiState::empty();
    state.event_id = value["event_id"].as_str().map(str::to_owned);
    state.decision = value["decision"]
        .as_str()
        .unwrap_or("unavailable")
        .to_owned();
    state.reason = value["reason"]
        .as_str()
        .unwrap_or("ranking-unavailable")
        .to_owned();
    state.phase = value["phase"].as_str().map(str::to_owned);
    state.needs_skill = value["needs_skill"].as_f64();
    state.context_complete = value["context_quality"]
        .as_str()
        .map(|quality| quality == "complete");
    state.choice_confidence = value["choice_confidence"].as_f64();
    state.freshness = if state.decision == "unavailable" {
        "unavailable"
    } else if value["cache"]["hit"] == true {
        "cached"
    } else {
        "current"
    }
    .into();
    if matches!(state.decision.as_str(), "ranked" | "explicit") {
        state.candidates = value["skills"]
            .as_array()
            .into_iter()
            .flatten()
            .take(5)
            .map(|skill| TuiCandidateRow {
                rank: skill["rank"].as_u64().unwrap_or(0) as usize,
                skill_id: skill["skill_id"].as_str().unwrap_or_default().to_owned(),
                invocation_name: skill["invocation_name"].as_str().map(str::to_owned),
                rank_score: skill["rank_score"].as_f64(),
                fit: skill["fits"].as_f64(),
                source: if state.decision == "explicit" {
                    "local-resolution"
                } else if state.freshness == "cached" {
                    "cached-ranking"
                } else {
                    "jev-ranking"
                }
                .into(),
                content_hash: skill["content_hash"].as_str().map(str::to_owned),
            })
            .collect();
    }
    state
}

fn lines(
    state: &TuiState,
    distribution: Option<&Value>,
    max_rows: usize,
    rows: usize,
) -> Vec<String> {
    let mut lines = state.render_inline(max_rows);
    if let Some(header) = lines.first_mut() {
        *header = format!(
            "SkillRanker live [decision={} freshness={}]",
            state.decision, state.freshness
        );
    }
    if max_rows >= 4 && lines.len() >= 2 {
        lines[1] = format!(
            "Reason={} gate={} choice_confidence={}",
            state.reason,
            state
                .needs_skill
                .map_or_else(|| "unknown".into(), |value| format!("{value:.2}")),
            state
                .choice_confidence
                .map_or_else(|| "unknown".into(), |value| format!("{value:.2}"))
        );
    }
    if state.show_evidence && max_rows >= 5 {
        let metric = |value: Option<f64>| {
            value.map_or_else(|| "unknown".into(), |value| format!("{value:.2}"))
        };
        lines[2] = format!(
            "None={} omitted_mass={} phase={} context={}",
            metric(distribution.and_then(|value| value["none_probability"].as_f64())),
            metric(distribution.and_then(|value| value["omitted_rank_mass"].as_f64())),
            state.phase.as_deref().unwrap_or("unknown"),
            match state.context_complete {
                Some(true) => "complete",
                Some(false) => "incomplete",
                None => "unknown",
            }
        );
        for (index, candidate) in state
            .candidates
            .iter()
            .take(max_rows.saturating_sub(4).min(5))
            .enumerate()
        {
            let probabilities = distribution
                .and_then(|value| value["candidates"].as_array())
                .and_then(|values| {
                    values.iter().find(|value| {
                        value["skill_id"].as_str() == Some(candidate.skill_id.as_str())
                    })
                });
            lines[index + 3] = format!(
                "[{}] {} wide={} rerank={} fit={}",
                candidate.rank,
                candidate.invocation_name.as_deref().unwrap_or("unresolved"),
                metric(probabilities.and_then(|value| value["wide_probability"].as_f64())),
                metric(probabilities.and_then(|value| value["rerank_probability"].as_f64())),
                metric(candidate.fit)
            );
        }
    }
    for line in &mut lines {
        if line == "No recorded candidates" {
            *line = "No current candidates".into();
        }
    }
    if let Some(footer) = lines.last_mut() {
        *footer = format!(
            "Keys: 1-5 select  r refresh  w watch={}  e evidence  q quit [gen={}]",
            if state.watch_enabled { "on" } else { "off" },
            state.active_generation
        );
    }
    if lines.len() > rows {
        let footer = lines.pop().unwrap_or_default();
        lines.truncate(rows.saturating_sub(1));
        if rows > 0 {
            lines.push(footer);
        }
    }
    lines
}

async fn event_loop(
    terminal: &mut TerminalGuard,
    cx: &Cx,
    signals: &mut [Signal],
    coordinator: &mut Coordinator,
    args: &RankArgs,
    max_rows: usize,
) -> Result<&'static str, ExperimentError> {
    let started = Instant::now();
    let mut parser = InputParser::new();
    let mut size = terminal.dimensions()?;
    let mut redraw = true;
    let mut last_input = Instant::now();
    loop {
        if take_signal(signals) || cx.is_cancel_requested() {
            return Ok("cancelled");
        }
        let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let current_size = terminal.dimensions()?;
        if current_size != size {
            size = current_size;
            redraw = true;
        }
        if redraw {
            let rows = max_rows.min(usize::from(size.1.saturating_sub(1).max(1)));
            render_lines(
                terminal,
                cx,
                &lines(
                    &coordinator.state,
                    coordinator.distribution.as_ref(),
                    max_rows,
                    rows,
                ),
                max_rows,
                size,
            )?;
            redraw = false;
        }
        let mut fd = PollFd::new(terminal.file.as_fd(), PollFlags::POLLIN);
        match poll(std::slice::from_mut(&mut fd), POLL_MS) {
            Err(Errno::EINTR) => continue,
            Err(_) => return Err(terminal_error("input poll")),
            Ok(_) => {}
        }
        let flags = fd.revents().unwrap_or(PollFlags::empty());
        if flags.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
            return Err(terminal_error("input disconnected"));
        }
        let mut events = Vec::new();
        if flags.contains(PollFlags::POLLIN) {
            let mut input = [0_u8; 4096];
            match terminal.file.read(&mut input) {
                Ok(0) => return Err(terminal_error("input closed")),
                Ok(count) => {
                    last_input = Instant::now();
                    parser.parse_into(&input[..count], &mut events);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err(terminal_error("input read")),
            }
        } else if last_input.elapsed() >= Duration::from_millis(u64::from(POLL_MS))
            && let Some(event) = parser.timeout()
        {
            events.push(event);
        }
        for event in events {
            let Event::Key(key) = event else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            if key.ctrl() && matches!(key.code, KeyCode::Char('c' | 'd')) {
                return Ok("cancelled");
            }
            match key.code {
                KeyCode::Escape | KeyCode::Char('q') => return Ok("quit"),
                KeyCode::Char('r') => coordinator.request_refresh(),
                KeyCode::Char('w') => {
                    coordinator.state.watch_enabled = !coordinator.state.watch_enabled
                }
                KeyCode::Char('e') => {
                    coordinator.state.show_evidence = !coordinator.state.show_evidence
                }
                KeyCode::Char(ch @ '1'..='5') => {
                    if let Some(target) = coordinator.selected_target(ch, now_ms) {
                        coordinator.start(cx, args, Work::Select(target), now_ms)?;
                    }
                }
                _ => continue,
            }
            redraw = true;
        }
        let (settled, selected) = coordinator.settle(now_ms, true);
        if selected {
            return Ok("selected");
        }
        redraw |= settled;
        redraw |= coordinator.request_watch_if_due(now_ms);
        if coordinator.ready_to_start(now_ms) {
            coordinator.start(cx, args, Work::Rank, now_ms)?;
            redraw = true;
        }
        // The outer runtime must actually dispatch its owned blocking wrapper;
        // polling a synchronous terminal loop alone would never start it.
        yield_now().await;
    }
}

/// Operate the controlling terminal and return only a machine-readable local
/// reference after current source, target and policy validation. The driver
/// never claims that an on-screen observation was injected into an agent.
pub fn run(args: RankArgs, max_rows: usize) -> Result<Value, ExperimentError> {
    if !(3..=9).contains(&max_rows) {
        return Err(ExperimentError::InvalidInput(
            "--rows must be from 3 to 9".into(),
        ));
    }
    let mut signals = [sigint(), sigterm(), sighup(), sigquit()]
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| terminal_error("signal registration"))?;
    let runtime = RuntimeBuilder::current_thread()
        .blocking_threads(0, 1)
        .build()
        .map_err(|_| terminal_error("runtime setup"))?;
    let cx = runtime.request_cx_with_budget(Budget::unlimited());
    let mut coordinator = Coordinator::new();
    let mut terminal = match TerminalGuard::open() {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = runtime.drain_root_region(FRAME_BUDGET);
            let _ = runtime.shutdown_timeout(FRAME_BUDGET);
            return Err(error);
        }
    };
    let loop_result = runtime.block_on(event_loop(
        &mut terminal,
        &cx,
        &mut signals,
        &mut coordinator,
        &args,
        max_rows,
    ));
    // Restore input immediately on quit, cancellation and every error path,
    // before waiting for a request, its cleanup, or a blocked filesystem leaf.
    let restoration = terminal.restore();
    let terminal_restored = terminal.restored;
    drop(terminal);
    let mut termination = loop_result.unwrap_or("terminal-error");
    if restoration.is_err() {
        termination = "terminal-error";
    }
    coordinator.cancel();
    let cleanup_started = Instant::now();
    runtime.block_on(async {
        while coordinator.running.is_some() && cleanup_started.elapsed() < CLEANUP_BUDGET {
            let _ = coordinator.settle(0, false);
            if coordinator.running.is_some() {
                let mut descriptors: [PollFd<'_>; 0] = [];
                let _ = poll(&mut descriptors, 10u16);
                yield_now().await;
            }
        }
    });
    if let Some(running) = coordinator.running.take() {
        if matches!(running.work, Work::Rank) {
            coordinator.usage.missing_receipts =
                coordinator.usage.missing_receipts.saturating_add(1);
        }
        drop(running);
    }
    cx.cancel_with(CancelKind::User, Some("live TUI complete"));
    let drained = runtime
        .drain_root_region(CLEANUP_BUDGET.saturating_sub(cleanup_started.elapsed()))
        == RootDrainOutcome::Quiescent;
    let stopped =
        runtime.shutdown_timeout(CLEANUP_BUDGET.saturating_sub(cleanup_started.elapsed()));
    if !drained || !stopped {
        termination = "runtime-cleanup-timeout";
    }
    if termination != "selected" || !terminal_restored {
        coordinator.state.selected_skill = None;
    }
    if matches!(termination, "terminal-error" | "runtime-cleanup-timeout") {
        coordinator.unavailable(termination);
    } else if coordinator.state.decision == "refreshing" {
        coordinator.unavailable("cancelled-refresh");
    }
    let state = &coordinator.state;
    let mut usage = serde_json::to_value(&coordinator.usage)
        .map_err(|_| ExperimentError::InvalidInput("Live usage cannot be encoded".into()))?;
    usage["complete"] = json!(
        coordinator.usage.missing_receipts == 0 && coordinator.usage.unknown_usage_attempts == 0
    );
    Ok(json!({
        "schema": TUI_SCHEMA,
        "mode": "interactive-live",
        "historical": false,
        "actionable": state.selected_skill.is_some(),
        "selection_revalidated": state.selected_skill.is_some(),
        "termination_reason": termination,
        "event_id": state.event_id,
        "decision": state.decision,
        "reason": state.reason,
        "phase": state.phase,
        "needs_skill": state.needs_skill,
        "context_complete": state.context_complete,
        "choice_confidence": state.choice_confidence,
        "freshness": state.freshness,
        "max_rows": max_rows,
        "row_count": max_rows,
        "rendered_lines": lines(state, coordinator.distribution.as_ref(), max_rows, max_rows),
        "distribution": coordinator.distribution,
        "selected_skill": state.selected_skill,
        "candidates": state.candidates,
        "watch_enabled": state.watch_enabled,
        "show_evidence": state.show_evidence,
        "active_generation": state.active_generation,
        "refreshes_started": coordinator.refreshes_started,
        "refreshes_completed": coordinator.refreshes_completed,
        "discarded_generations": coordinator.discarded_generations,
        "usage": usage,
        "terminal_state_changed": true,
        "terminal_state_restored": terminal_restored,
        "runtime_drained": drained && stopped,
        "loader_executed": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesced_refreshes_clear_selection_and_obey_the_start_floor() {
        let mut coordinator = Coordinator::new();
        assert!(coordinator.ready_to_start(0));
        coordinator.pending_refresh = false;
        coordinator.last_start_ms = Some(0);
        coordinator.state.decision = "ranked".into();
        coordinator.state.event_id = Some("old".into());
        coordinator.state.candidates.push(TuiCandidateRow {
            rank: 1,
            skill_id: "s_01".into(),
            invocation_name: Some("alpha".into()),
            rank_score: Some(0.9),
            fit: Some(0.8),
            source: "test".into(),
            content_hash: Some("0".repeat(64)),
        });
        coordinator.request_refresh();
        let generation = coordinator.state.active_generation;
        for _ in 0..20 {
            coordinator.request_refresh();
        }
        assert_eq!(coordinator.state.active_generation, generation);
        assert!(coordinator.state.candidates.is_empty());
        assert!(coordinator.state.selected_skill.is_none());
        assert!(!coordinator.ready_to_start(MIN_WATCH_INTERVAL_MS - 1));
        assert!(coordinator.ready_to_start(MIN_WATCH_INTERVAL_MS));
    }

    #[test]
    fn watch_waits_for_a_settled_refresh_and_preserves_its_interval() {
        let mut coordinator = Coordinator::new();
        coordinator.state.watch_enabled = true;
        coordinator.pending_refresh = false;
        assert!(!coordinator.request_watch_if_due(100_000));
        coordinator.last_finish_ms = Some(9000);
        assert!(!coordinator.request_watch_if_due(13_999));
        assert!(coordinator.request_watch_if_due(14_000));
        assert!(!coordinator.request_watch_if_due(14_001));
        assert!(coordinator.state.watch_enabled);
    }

    #[test]
    fn missing_worker_receipts_are_not_zero_cost_observations() {
        let mut usage = Usage::default();
        usage.record(&Err((6, "timeout", "cancelled".into())));
        assert_eq!(usage.missing_receipts, 1);
        assert_eq!(usage.http_attempts, 0);
        let mut coordinator = Coordinator::new();
        coordinator.unavailable("superseded");
        assert!(coordinator.state.candidates.is_empty());
        assert!(coordinator.state.selected_skill.is_none());
    }
}
