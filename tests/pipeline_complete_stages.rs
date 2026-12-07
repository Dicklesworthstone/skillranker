//! Explicit evaluation measurements exercise the real two-stage pipeline while
//! retaining the production gate, deadline, and provider-attempt accounting.

mod support;

use asupersync::Cx;
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::evaluation::calibration_replay::calibration_case_from_replay;
use skillranker::evaluation::{CaseKey, EvaluationCaseRecord, EvaluationSplit, JudgedLabel};
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::{TransportError, TransportErrorKind, TransportFuture};
use skillranker::jev::codec::{Question, Request, Response};
use skillranker::jev::retry::RetryAfter;
use skillranker::jev::{rerank, wide};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, ManagedRankingPolicy, PriorSnapshot, evaluate_case_loss,
};
use skillranker::limits::DurationMillis;
use skillranker::output::{GateStatus, RunStatus};
use skillranker::pipeline::{
    EvaluationInput, EvaluationReplayCapture, JevTransport, RankArgs, StageEvidence,
    execute_pipeline_with_context, execute_pipeline_with_context_and_capture,
};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::replay::frozen::FrozenReplayInputs;
use skillranker::replay::{ReplayPolicy, execute_replay};
use skillranker::roster::LocalPath;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Copy)]
enum DetailedReply {
    Answer,
    Authentication,
    Malformed,
    Overrun,
}

struct Provider {
    gate: f64,
    detailed: DetailedReply,
    requests: Mutex<Vec<Request>>,
}

fn transport_error(kind: TransportErrorKind) -> TransportError {
    TransportError {
        kind,
        http_attempt_started: true,
        retry_after: RetryAfter::Absent,
    }
}

impl JevTransport for Provider {
    fn send<'a>(
        &'a self,
        request: &'a Request,
        credential: Option<&'a OriginScopedCredential>,
        _consent: NetworkConsent,
        _cx: &'a Cx,
        clock: &'a EntryClock,
    ) -> TransportFuture<'a> {
        assert!(
            credential.is_none(),
            "an originless test double gets no key"
        );
        self.requests.lock().unwrap().push(request.clone());
        let wide_request = request.questions().contains_key(wide::WHICH);
        Box::pin(async move {
            if !wide_request {
                match self.detailed {
                    DetailedReply::Authentication => {
                        return Err(transport_error(TransportErrorKind::HttpStatus(401)));
                    }
                    DetailedReply::Malformed => {
                        return request
                            .decode_response(b"{}")
                            .map_err(|error| transport_error(TransportErrorKind::Response(error)));
                    }
                    DetailedReply::Overrun => {
                        // Cross the final publication deadline, not merely a
                        // provider timeout within an otherwise live invocation.
                        let remaining = clock
                            .deadline()
                            .expires_at()
                            .as_millis()
                            .saturating_add(10)
                            .saturating_sub(clock.now().as_millis());
                        std::thread::sleep(Duration::from_millis(remaining));
                        return Err(transport_error(TransportErrorKind::Deadline));
                    }
                    DetailedReply::Answer => {}
                }
            }
            answered(request, self.gate)
        })
    }
}

fn answered(request: &Request, gate: f64) -> Result<Response, TransportError> {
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
                        .as_str()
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
                json!({
                    "type": "choice", "choice": chosen,
                    "probabilities": probabilities, "confidence": 0.85
                })
            }
            Question::Noul { .. } => {
                let score = if key == wide::GATE_CONTEXT_SUFFICES {
                    1.0 - gate
                } else if key.starts_with(rerank::FIT_PREFIX) {
                    0.9
                } else {
                    gate
                };
                json!({"type": "noul", "noul": score})
            }
        };
        answers.insert(key.clone(), answer);
    }
    request
        .decode_response(
            &serde_json::to_vec(&json!({
                "model": "jev-latest", "answers": answers,
                "usage": {"input_tokens": 100, "output_tokens": 10}
            }))
            .unwrap(),
        )
        .map_err(|error| transport_error(TransportErrorKind::Response(error)))
}

struct Run {
    output: Value,
    evidence: StageEvidence,
    capture: EvaluationReplayCapture,
    requests: Vec<Request>,
}

fn isolated_flags() -> EffectFlags {
    EffectFlags {
        allow_network: true,
        no_cache: true,
        no_ledger: true,
        no_persist: true,
        ..EffectFlags::default()
    }
}

fn run(
    complete_stages: bool,
    gate: f64,
    detailed: DetailedReply,
    prompt: &str,
    retain_capture: bool,
    flags: EffectFlags,
) -> Run {
    let root = support::private_store_dir("complete-stages");
    let workspace = root.join("workspace");
    let skill = workspace.join(".claude/skills/parser_diagnostic");
    let home = root.join("home");
    let config = root.join("config");
    for directory in [&skill, &home, &config] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: parser_diagnostic\ndescription: Diagnose failing parser tests\n---\nInspect the parser failure and run a targeted test.\n",
    )
    .unwrap();
    let context = json!({
        "schema_version": 1, "harness": "claude_code",
        "producer_id": "complete-stages-test", "workspace_root": workspace,
        "session_id": "session", "agent_id": null, "branch_id": null,
        "context_epoch": null,
        "current_request": {
            "event_id": "request", "text": prompt,
            "attachments_omitted": false, "essential_attachment_missing": false
        },
        "events": [{
            "event_id": "request", "parent_id": null, "turn_id": "turn",
            "agent_id": null, "branch_id": null, "role": "user",
            "kind": "message", "timestamp_unix_ms": null, "text": prompt,
            "tool": null
        }],
        "explicit_skill_references": [], "supplied_loads": []
    });
    let mut sources = ConfigSources::default();
    sources.environment.push((
        "TYPESAFE_API_KEY".into(),
        "complete-stages-fake-credential".into(),
    ));
    let args = RankArgs {
        workspace,
        user_config_root: Some(config),
        home: Some(home),
        cache_dir: Some(root.join("cache")),
        ledger_dir: Some(root.join("ledger")),
        sources,
        gate: EffectGate::new(flags, Scope::Rank).unwrap(),
        source_options: SourceOptions {
            context: Some(LocalPath::new(root.join("in-memory.json"))),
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
    let clock = EntryClock::capture_with(
        DurationMillis::new(
            "test",
            if matches!(detailed, DetailedReply::Overrun) {
                5_000
            } else {
                10_000
            },
            30_000,
        )
        .unwrap(),
        DurationMillis::new("cleanup", 200, 30_000).unwrap(),
    )
    .unwrap();
    let invocation = ProcessInvocation::from_clock(clock).unwrap();
    let cx = invocation.request_cx().unwrap();
    let provider = Provider {
        gate,
        detailed,
        requests: Mutex::new(Vec::new()),
    };
    let input = EvaluationInput::from(serde_json::to_vec(&context).unwrap());
    let input = if complete_stages {
        input.with_complete_stages()
    } else {
        input
    };
    let mut evidence = StageEvidence::default();
    let mut capture = EvaluationReplayCapture::default();
    let result = invocation.runtime().block_on(async {
        if retain_capture {
            execute_pipeline_with_context_and_capture(
                &invocation,
                &cx,
                args,
                Some(&provider),
                input,
                &mut evidence,
                None,
                &mut capture,
            )
            .await
        } else {
            execute_pipeline_with_context(
                &invocation,
                &cx,
                args,
                Some(&provider),
                input,
                &mut evidence,
                None,
            )
            .await
        }
    });
    let output = match result {
        Ok(document) => document.as_value().clone(),
        Err((exit_code, kind, message)) => json!({
            "decision": "unavailable", "exit_code": exit_code,
            "error": {"kind": kind, "message": message}
        }),
    };
    assert!(invocation.shutdown_within(Duration::from_secs(5)));
    assert!(!root.join("cache").exists());
    assert!(!root.join("ledger").exists());
    Run {
        output,
        evidence,
        capture,
        requests: provider.requests.into_inner().unwrap(),
    }
}

const PROMPT: &str = "Inspect the failing parser test and explain the next step.";

fn assert_stage_counts(output: &Value, required: usize, completed: usize) {
    assert_eq!(output["completeness"]["stages_required"], required);
    assert_eq!(output["completeness"]["stages_completed"], completed);
}

#[test]
fn low_gate_measurement_is_opt_in_and_keeps_the_production_abstention() {
    for complete in [false, true] {
        let result = run(
            complete,
            0.2,
            DetailedReply::Answer,
            PROMPT,
            false,
            isolated_flags(),
        );
        let calls = if complete { 2 } else { 1 };
        assert_eq!(result.requests.len(), calls, "{}", result.output);
        assert_eq!(result.output["decision"], "abstain");
        assert_eq!(result.output["reason"], "low-need");
        assert_eq!(result.output["skills"], json!([]));
        assert_eq!(result.output["usage"]["requests"], calls);
        assert_eq!(result.output["usage"]["http_attempts"], calls);
        assert_eq!(result.evidence.complete_stages, complete);
        let wide = result.evidence.wide.as_ref().unwrap();
        assert!(wide.low_need);
        assert!(wide.shortlist.is_empty());
        assert_eq!(wide.intrinsic_shortlist.len(), 1);
        assert_eq!(result.evidence.rerank.is_some(), complete);
        assert!(result.evidence.measurement_error.is_none());
        if complete {
            assert!(result.requests[1].questions().contains_key(rerank::RERANK));
            assert_eq!(result.output["usage"]["input_tokens"], 200);
            assert_eq!(result.output["usage"]["output_tokens"], 20);
        } else {
            assert!(result.output["choice_confidence"].is_null());
            assert!(result.output["none_probability"].is_null());
        }
    }
}

#[test]
fn real_low_gate_capture_supports_lower_gate_replay_and_calibration() {
    let result = run(
        true,
        0.2,
        DetailedReply::Answer,
        PROMPT,
        true,
        isolated_flags(),
    );
    assert_eq!(result.output["decision"], "abstain", "{}", result.output);
    assert!(result.capture.error.is_none(), "{:?}", result.capture.error);
    let replay = result.capture.replay.unwrap();
    assert_eq!(replay.local_evidence.scoring_profile.gate_threshold, 0.3);
    assert_eq!(replay.frozen_inputs.as_ref().unwrap().stages.len(), 2);
    assert!(
        replay
            .frozen_inputs
            .as_ref()
            .unwrap()
            .stages
            .iter()
            .all(|stage| stage.response_json.is_some())
    );
    let baseline = execute_replay(&replay, None).unwrap();
    assert_eq!(baseline.recomputed_decision.as_deref(), Some("abstain"));
    assert_eq!(baseline.run_status, RunStatus::Complete);
    assert_eq!(baseline.gate_status, GateStatus::Passed);
    for field in ["choice_confidence", "none_probability"] {
        assert!(result.output[field].is_number());
        assert_eq!(
            baseline.document.as_value()["recomputed"][field],
            result.output[field]
        );
        // A digest is an integrity check, not a truth source. Resealing altered
        // history must not make replay copy it instead of checking the answer.
        let mut forged = replay.clone();
        forged.historical_decision[field] = json!(0.35);
        FrozenReplayInputs::seal(&mut forged).unwrap();
        let checked = execute_replay(&forged, None).unwrap();
        assert_eq!(checked.gate_status, GateStatus::Failed, "{field}");
        assert_eq!(
            checked.document.as_value()["recomputed"][field],
            result.output[field]
        );
    }
    assert_stage_counts(baseline.document.as_value(), 2, 2);
    let lowered = ReplayPolicy {
        gate_threshold: Some(0.1),
        ..ReplayPolicy::default()
    };
    let lower_replay = execute_replay(&replay, Some(&lowered)).unwrap();
    assert_eq!(lower_replay.recomputed_decision.as_deref(), Some("ranked"));
    assert_eq!(lower_replay.run_status, RunStatus::Complete);
    assert_stage_counts(lower_replay.document.as_value(), 2, 2);

    let winner = result.evidence.rerank.as_ref().unwrap().candidates[0]
        .0
        .clone();
    let record = EvaluationCaseRecord {
        schema_version: 1,
        key: CaseKey::new("frame", "family", &replay.case_id, 0, "baseline"),
        split: EvaluationSplit::Holdout,
        prompt_summary: None,
        roster_skills: replay
            .frozen_inputs
            .as_ref()
            .unwrap()
            .visible_roster
            .iter()
            .map(|member| member.skill_id.clone())
            .collect(),
        decision: "abstain".into(),
        suggested_skills: Vec::new(),
        fits: BTreeMap::new(),
        gate_score: replay.recorded_responses.wide.as_ref().unwrap().gate_score,
        relevance_abstention: true,
        operational_failure: false,
    };
    let label = JudgedLabel {
        schema_version: 1,
        case_id: replay.case_id.clone(),
        revision: 1,
        acceptable_skills: BTreeSet::from([winner]),
        explicit_directive: None,
        no_skill_needed: false,
        constraints: Vec::new(),
        adjudicator: "independent-reviewer".into(),
        created_at_unix_ms: replay.created_at_unix_ms,
        notes: None,
    };
    let calibration = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
    assert!(calibration.stage2_present);
    assert_eq!(calibration.candidates.len(), 1);
    let priors = PriorSnapshot::from_judgments(&[], 0).unwrap();
    let score =
        |policy| evaluate_case_loss(&calibration, policy, &priors, CURRENT_PRIOR_POLICY_VERSION);
    assert_eq!(score(&ManagedRankingPolicy::BASELINE), Some(1));
    assert_eq!(
        score(&ManagedRankingPolicy {
            gate_threshold: 0.1,
            ..ManagedRankingPolicy::BASELINE
        }),
        Some(0)
    );
}

#[test]
fn ordinary_low_gate_capture_keeps_unmeasured_fields_null_and_replays_exactly() {
    let result = run(
        false,
        0.2,
        DetailedReply::Answer,
        PROMPT,
        true,
        isolated_flags(),
    );
    assert_eq!(result.requests.len(), 1);
    assert!(result.capture.error.is_none(), "{:?}", result.capture.error);
    let replay = result.capture.replay.unwrap();
    assert!(replay.recorded_responses.rerank.is_none());
    let baseline = execute_replay(&replay, None).unwrap();
    assert_eq!(baseline.gate_status, GateStatus::Passed);
    assert_eq!(baseline.recomputed_decision.as_deref(), Some("abstain"));
    assert_stage_counts(baseline.document.as_value(), 1, 1);
    for field in ["choice_confidence", "none_probability"] {
        assert!(baseline.document.as_value()["recomputed"][field].is_null());
    }
}

#[test]
fn a_raised_replay_gate_preserves_observed_fields_without_authorizing_a_suggestion() {
    let result = run(
        false,
        0.8,
        DetailedReply::Answer,
        PROMPT,
        true,
        isolated_flags(),
    );
    assert_eq!(result.output["decision"], "ranked");
    assert!(result.capture.error.is_none(), "{:?}", result.capture.error);
    let replay = result.capture.replay.unwrap();
    let raised = execute_replay(
        &replay,
        Some(&ReplayPolicy {
            gate_threshold: Some(0.9),
            ..ReplayPolicy::default()
        }),
    )
    .unwrap();
    assert_eq!(raised.run_status, RunStatus::Complete);
    assert_eq!(raised.gate_status, GateStatus::NotEstablished);
    let recomputed = &raised.document.as_value()["recomputed"];
    assert_eq!(recomputed["decision"], "abstain");
    assert_eq!(recomputed["reason"], "low-need");
    assert_eq!(recomputed["skills"], json!([]));
    for field in ["choice_confidence", "none_probability"] {
        assert_eq!(recomputed[field], result.output[field]);
    }
}

#[test]
fn immediate_supplemental_failures_keep_the_gate_and_actual_attempt_cost() {
    for (detailed, expected_error) in [
        (DetailedReply::Authentication, "authentication"),
        (DetailedReply::Malformed, "invalid-provider-response"),
    ] {
        let result = run(true, 0.2, detailed, PROMPT, true, isolated_flags());
        assert_eq!(result.requests.len(), 2, "{}", result.output);
        assert_eq!(result.output["decision"], "abstain");
        assert_eq!(result.output["reason"], "low-need");
        assert_eq!(result.output["skills"], json!([]));
        assert_eq!(result.output["usage"]["requests"], 2);
        assert_eq!(result.output["usage"]["http_attempts"], 2);
        assert_eq!(result.output["usage"]["unknown_usage_attempts"], 1);
        assert_eq!(
            result.evidence.measurement_error.as_deref(),
            Some(expected_error)
        );
        assert!(result.evidence.rerank.is_none());
        assert!(result.capture.error.is_none(), "{:?}", result.capture.error);
        let replay = result.capture.replay.unwrap();
        let stages = &replay.frozen_inputs.as_ref().unwrap().stages;
        assert_eq!(stages.len(), 2);
        assert!(stages[1].response_json.is_none());
        let baseline = execute_replay(&replay, None).unwrap();
        assert_eq!(baseline.run_status, RunStatus::Complete);
        assert_eq!(baseline.gate_status, GateStatus::Passed);
        assert_eq!(baseline.recomputed_decision.as_deref(), Some("abstain"));
        for field in ["choice_confidence", "none_probability"] {
            assert!(result.output[field].is_null());
            assert!(baseline.document.as_value()["recomputed"][field].is_null());
        }
        assert_stage_counts(baseline.document.as_value(), 1, 1);
        assert_eq!(
            baseline.document.as_value()["input_completeness"]["stages"][1]["response"],
            false
        );
        let lowered = ReplayPolicy {
            gate_threshold: Some(0.1),
            ..ReplayPolicy::default()
        };
        let missing = execute_replay(&replay, Some(&lowered)).unwrap();
        assert_eq!(missing.run_status, RunStatus::Partial);
        assert!(missing.recomputed_decision.is_none());
        assert_stage_counts(missing.document.as_value(), 2, 1);
    }
}

#[test]
fn measurement_cannot_publish_a_gate_result_after_the_invocation_deadline() {
    let result = run(
        true,
        0.2,
        DetailedReply::Overrun,
        PROMPT,
        false,
        isolated_flags(),
    );
    assert_eq!(result.requests.len(), 2, "{}", result.output);
    assert_eq!(result.output["decision"], "unavailable");
    assert_eq!(result.output["error"]["kind"], "timeout");
    assert_eq!(result.output["usage"]["http_attempts"], 2);
    assert!(result.evidence.wide.as_ref().unwrap().low_need);
    assert_eq!(
        result.evidence.measurement_error.as_deref(),
        Some("timeout")
    );
    assert!(result.evidence.rerank.is_none());
}

#[test]
fn high_gate_success_and_explicit_requirements_keep_their_existing_paths() {
    let high = run(
        true,
        0.8,
        DetailedReply::Answer,
        PROMPT,
        false,
        isolated_flags(),
    );
    assert_eq!(high.output["decision"], "ranked", "{}", high.output);
    assert_eq!(
        high.output["skills"][0]["invocation_name"],
        "parser_diagnostic"
    );
    assert_eq!(high.requests.len(), 2);
    assert!(!high.evidence.wide.as_ref().unwrap().low_need);
    assert!(high.evidence.measurement_error.is_none());
    assert_eq!(high.evidence.measurement_elapsed_ms, 0);

    let explicit = run(
        true,
        0.2,
        DetailedReply::Answer,
        "Please use skill: parser_diagnostic to examine the parser.",
        false,
        isolated_flags(),
    );
    assert_eq!(
        explicit.output["decision"], "explicit",
        "{}",
        explicit.output
    );
    assert_eq!(
        explicit.output["skills"][0]["invocation_name"],
        "parser_diagnostic"
    );
    assert!(explicit.requests.is_empty());
    assert!(explicit.evidence.wide.is_none());
    assert!(explicit.evidence.rerank.is_none());
}

#[test]
fn complete_stages_require_isolated_cache_and_ledger_effects() {
    for (no_cache, no_ledger) in [(false, true), (true, false), (false, false)] {
        let result = run(
            true,
            0.2,
            DetailedReply::Answer,
            PROMPT,
            false,
            EffectFlags {
                allow_network: true,
                no_cache,
                no_ledger,
                ..EffectFlags::default()
            },
        );
        assert_eq!(result.output["exit_code"], 2);
        assert_eq!(result.output["error"]["kind"], "invalid-usage");
        assert!(result.requests.is_empty());
    }
}
