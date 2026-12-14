#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Learned ranking must use the selected snapshot, never an invisible zero or
//! a legacy snapshot revived by corruption of the active evidence.

mod support;

use asupersync::Cx;
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::{TransportError, TransportErrorKind, TransportFuture};
use skillranker::jev::codec::{Question, Request, Response};
use skillranker::jev::retry::RetryAfter;
use skillranker::jev::{rerank, wide};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, PooledPriorCell, PriorSnapshot, SerializedPriorSnapshot,
    save_active_prior_snapshot,
};
use skillranker::limits::DurationMillis;
use skillranker::pipeline::{
    EvaluationReplayCapture, JevTransport, RankArgs, StageEvidence,
    execute_pipeline_with_context_and_capture,
};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::roster::discovery::claude_code_plan;
use skillranker::roster::resolution::resolve_claude_plan;
use skillranker::roster::{LocalPath, Visibility};
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn clock() -> EntryClock {
    EntryClock::capture_with(
        DurationMillis::new("test", 10_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 200, 30_000).unwrap(),
    )
    .unwrap()
}

fn private_write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Provider {
    requests: AtomicUsize,
    before_rerank_reply: Option<Box<dyn Fn() + Send + Sync>>,
}

impl JevTransport for Provider {
    fn send<'a>(
        &'a self,
        request: &'a Request,
        _credential: Option<&'a OriginScopedCredential>,
        _consent: NetworkConsent,
        _cx: &'a Cx,
        _clock: &'a EntryClock,
    ) -> TransportFuture<'a> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if request.questions().contains_key(rerank::RERANK)
                && let Some(change) = &self.before_rerank_reply
            {
                change();
            }
            response(request)
        })
    }
}

fn response(request: &Request) -> Result<Response, TransportError> {
    let mut answers = serde_json::Map::new();
    for (key, question) in request.questions() {
        let answer = match question {
            Question::Choice { criteria, .. } => {
                let phase = key == wide::PHASE;
                let chosen = if phase {
                    "debugging"
                } else {
                    criteria
                        .keys()
                        .find(|id| id.as_str() != wide::NONE_OPTION)
                        .unwrap()
                };
                let probabilities: BTreeMap<_, _> = criteria
                    .keys()
                    .map(|id| {
                        let probability = if phase {
                            if id == chosen { 1.0 } else { 0.0 }
                        } else if id == wide::NONE_OPTION {
                            0.1
                        } else {
                            0.9 / (criteria.len() - 1) as f64
                        };
                        (id, probability)
                    })
                    .collect();
                json!({"type":"choice", "choice":chosen, "probabilities":probabilities, "confidence":0.9})
            }
            Question::Noul { .. } => json!({
                "type":"noul", "noul":if key == wide::GATE_CONTEXT_SUFFICES { 0.1 } else { 0.9 }
            }),
        };
        answers.insert(key.clone(), answer);
    }
    request
        .decode_response(
            &serde_json::to_vec(&json!({
                "model":"jev-fixture", "answers":answers,
                "usage":{"input_tokens":100, "output_tokens":10}
            }))
            .unwrap(),
        )
        .map_err(|error| TransportError {
            kind: TransportErrorKind::Response(error),
            http_attempt_started: true,
            retry_after: RetryAfter::Absent,
        })
}

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    config: PathBuf,
    ledger: PathBuf,
}

struct Run {
    output: Value,
    capture: EvaluationReplayCapture,
    requests: usize,
}

impl Fixture {
    fn new() -> Self {
        let root = fs::canonicalize(support::private_store_dir("active-prior-pipeline")).unwrap();
        let fixture = Self {
            workspace: root.join("workspace"),
            config: root.join("config"),
            ledger: root.join("ledger"),
            root,
        };
        for directory in [fixture.config.join("sr"), fixture.root.join("home")] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)
                .unwrap();
        }
        for name in ["alpha", "beta"] {
            let directory = fixture.workspace.join(".claude/skills").join(name);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("SKILL.md"), format!(
                "---\nname: {name}\ndescription: Diagnose the failing parser and plan a targeted repair\n---\nInspect the test failure and repair the parser.\n"
            )).unwrap();
        }
        fixture.policy(0.5, false);
        fixture
    }

    fn policy(&self, weight: f64, exclude: bool) {
        let exclusions = if exclude {
            "exclude_skills=['alpha','beta']\n"
        } else {
            ""
        };
        private_write(
            &self.config.join("sr/config.toml"),
            format!("[ranking]\nw_prior={weight}\ntop=1\n{exclusions}").as_bytes(),
        );
    }

    fn snapshot(&self, preferred: &str) -> PriorSnapshot {
        let read_clock = clock();
        let invocation = ProcessInvocation::from_clock(read_clock).unwrap();
        let cx = invocation.request_cx().unwrap();
        let plan = claude_code_plan(&self.workspace, None, Visibility::Unverified).unwrap();
        let roster = resolve_claude_plan(&plan, &BTreeMap::new(), &cx, &read_clock).unwrap();
        let snapshot = PriorSnapshot::from_serialized(SerializedPriorSnapshot {
            schema_version: 1,
            as_of_unix_ms: 1,
            pooled: roster
                .skills()
                .iter()
                .map(|skill| PooledPriorCell {
                    skill_id: skill.binding.id.as_str().into(),
                    content_hash: skill.record.source_content.as_str().into(),
                    policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
                    useful: if skill.binding.invocation.as_str() == preferred {
                        20
                    } else {
                        0
                    },
                    judged: 20,
                })
                .collect(),
            by_phase: Vec::new(),
        })
        .unwrap();
        assert!(invocation.shutdown_within(Duration::from_secs(5)));
        snapshot
    }

    fn run(
        &self,
        flags: EffectFlags,
        explicit: bool,
        change: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Run {
        let prompt = if explicit {
            "/alpha Inspect the parser failure"
        } else {
            "Inspect the failing parser test and explain the next step."
        };
        let context = json!({
            "schema_version":1, "harness":"claude_code", "producer_id":"prior-evidence-test",
            "workspace_root":self.workspace, "session_id":"session", "agent_id":null,
            "branch_id":null, "context_epoch":null,
            "current_request":{"event_id":"request", "text":prompt,
                "attachments_omitted":false, "essential_attachment_missing":false},
            "events":[{"event_id":"request", "parent_id":null, "turn_id":"turn",
                "agent_id":null, "branch_id":null, "role":"user", "kind":"message", "text":prompt,
                "timestamp_unix_ms":null, "tool":null}],
            "explicit_skill_references":[], "supplied_loads":[]
        });
        let mut sources = ConfigSources::default();
        sources
            .environment
            .push(("TYPESAFE_API_KEY".into(), "fixture-credential".into()));
        let args = RankArgs {
            workspace: self.workspace.clone(),
            user_config_root: Some(self.config.clone()),
            home: Some(self.root.join("home")),
            cache_dir: Some(self.root.join("cache")),
            ledger_dir: Some(self.ledger.clone()),
            sources,
            gate: EffectGate::new(flags, Scope::Rank).unwrap(),
            source_options: SourceOptions {
                context: Some(LocalPath::new(self.root.join("in-memory.json"))),
                ..SourceOptions::default()
            },
            require_skills: Vec::new(),
            shortlist_ids: Vec::new(),
            roster_file: None,
            explain: false,
            why_not: None,
            cursor: None,
            output_json: true,
            output_table: false,
            dry_run: false,
            save_case: None,
        };
        let invocation = ProcessInvocation::from_clock(clock()).unwrap();
        let cx = invocation.request_cx().unwrap();
        let provider = Provider {
            requests: AtomicUsize::new(0),
            before_rerank_reply: change,
        };
        let mut evidence = StageEvidence::default();
        let mut capture = EvaluationReplayCapture::default();
        let result = invocation
            .runtime()
            .block_on(execute_pipeline_with_context_and_capture(
                &invocation,
                &cx,
                args,
                Some(&provider),
                serde_json::to_vec(&context).unwrap(),
                &mut evidence,
                None,
                &mut capture,
            ));
        let output = match result {
            Ok(document) => document.as_value().clone(),
            Err((exit, kind, message)) => {
                json!({"decision":"unavailable", "exit_code":exit, "error":{"kind":kind, "message":message}})
            }
        };
        assert!(invocation.shutdown_within(Duration::from_secs(5)));
        Run {
            output,
            capture,
            requests: provider.requests.load(Ordering::SeqCst),
        }
    }
}

fn flags() -> EffectFlags {
    EffectFlags {
        allow_network: true,
        no_cache: true,
        ..EffectFlags::default()
    }
}

#[test]
fn unavailable_active_priors_stop_before_inference_and_cache_setup() {
    for defect in [
        "missing",
        "corrupt-current",
        "empty-current",
        "dangling-current",
    ] {
        let fixture = Fixture::new();
        if defect != "missing" {
            save_active_prior_snapshot(&fixture.ledger.join("state"), &fixture.snapshot("alpha"))
                .unwrap();
            let current = fixture.ledger.join("prior_snapshot.json");
            match defect {
                "corrupt-current" => private_write(&current, b"{PRIVATE-CORRUPT-PRIOR"),
                "empty-current" => save_active_prior_snapshot(
                    &fixture.ledger,
                    &PriorSnapshot::from_judgments(&[], 1).unwrap(),
                )
                .unwrap(),
                "dangling-current" => symlink(fixture.root.join("absent"), current).unwrap(),
                _ => unreachable!(),
            }
        }
        // Cache effects are enabled to prove prior failure happens before setup.
        let result = fixture.run(
            EffectFlags {
                no_cache: false,
                ..flags()
            },
            false,
            None,
        );
        assert_eq!(
            result.output["decision"], "unavailable",
            "{defect}: {}",
            result.output
        );
        assert_eq!(
            result.output["error"]["kind"], "storage-failure",
            "{defect}: {}",
            result.output
        );
        assert_eq!(result.requests, 0);
        assert!(!result.output.to_string().contains("PRIVATE-CORRUPT"));
        assert!(!fixture.root.join("cache").exists());
    }
}

#[test]
fn default_and_explicitly_stateless_policies_do_not_read_invalid_priors() {
    for mode in ["disabled-weight", "no-ledger", "no-persist"] {
        let fixture = Fixture::new();
        save_active_prior_snapshot(&fixture.ledger, &fixture.snapshot("alpha")).unwrap();
        private_write(
            &fixture.ledger.join("prior_snapshot.json"),
            b"invalid evidence",
        );
        let mut flags = flags();
        match mode {
            "disabled-weight" => fixture.policy(0.0, false),
            "no-ledger" => flags.no_ledger = true,
            "no-persist" => flags.no_persist = true,
            _ => unreachable!(),
        }
        let result = fixture.run(flags, false, None);
        assert_eq!(
            result.output["decision"], "ranked",
            "{mode}: {}",
            result.output
        );
        assert_eq!(result.requests, 2);
        let replay = result.capture.replay.unwrap();
        let frozen = replay.frozen_inputs.unwrap();
        assert!(frozen.prior_snapshot.is_none());
        assert!(
            frozen
                .numeric_inputs
                .iter()
                .all(|input| input.prior_delta == 0.0)
        );
    }
}

#[test]
fn current_and_legacy_snapshots_supply_the_actual_scoring_and_capture() {
    for current in [false, true] {
        let fixture = Fixture::new();
        let legacy = fixture.snapshot("alpha");
        save_active_prior_snapshot(&fixture.ledger.join("state"), &legacy).unwrap();
        let expected = if current {
            let latest = fixture.snapshot("beta");
            save_active_prior_snapshot(&fixture.ledger, &latest).unwrap();
            latest
        } else {
            legacy
        };
        let result = fixture.run(flags(), false, None);
        assert_eq!(result.output["decision"], "ranked", "{}", result.output);
        assert_eq!(
            result.output["skills"][0]["invocation_name"],
            if current { "beta" } else { "alpha" }
        );
        assert_eq!(result.requests, 2);
        assert_eq!(
            result
                .capture
                .replay
                .unwrap()
                .frozen_inputs
                .unwrap()
                .prior_snapshot,
            Some(expected.to_serialized())
        );
    }
}

#[test]
fn corruption_or_switch_to_identical_legacy_evidence_withholds_publication() {
    for defect in ["corrupt", "fallback"] {
        let fixture = Fixture::new();
        let snapshot = fixture.snapshot("beta");
        save_active_prior_snapshot(&fixture.ledger, &snapshot).unwrap();
        save_active_prior_snapshot(&fixture.ledger.join("state"), &snapshot).unwrap();
        let path = fixture.ledger.join("prior_snapshot.json");
        let change = Box::new(move || {
            if defect == "corrupt" {
                private_write(&path, b"invalid new snapshot");
            } else {
                fs::rename(&path, path.with_file_name("retired.json")).unwrap();
            }
        });
        let result = fixture.run(flags(), false, Some(change));
        assert_eq!(
            result.output["decision"], "unavailable",
            "{defect}: {}",
            result.output
        );
        assert_eq!(result.output["error"]["kind"], "superseded");
        assert_eq!(result.requests, 2);
        assert_eq!(
            result
                .capture
                .replay
                .unwrap()
                .frozen_inputs
                .unwrap()
                .prior_snapshot,
            Some(snapshot.to_serialized())
        );
    }
}

#[test]
fn local_admission_and_explicit_choices_survive_with_unknown_capture_priors() {
    for explicit in [false, true] {
        let fixture = Fixture::new();
        fixture.policy(0.5, !explicit);
        save_active_prior_snapshot(&fixture.ledger, &fixture.snapshot("alpha")).unwrap();
        private_write(
            &fixture.ledger.join("prior_snapshot.json"),
            b"invalid active evidence",
        );
        let result = fixture.run(flags(), explicit, None);
        assert_eq!(
            result.output["decision"],
            if explicit { "explicit" } else { "abstain" },
            "{}",
            result.output
        );
        assert_eq!(result.requests, 0);
        if !explicit {
            assert!(
                result.output["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|warning| warning["kind"] == "learned-priors-invalid")
            );
            assert!(
                result
                    .capture
                    .replay
                    .unwrap()
                    .frozen_inputs
                    .unwrap()
                    .prior_snapshot
                    .is_none()
            );
        }
        assert!(!fixture.root.join("cache").exists());
    }
}
