//! Real local policy outcomes remain complete judged evidence even when no
//! provider stage runs. Missing inference and operational failures stay distinct.

mod support;

#[path = "support/calibration_fixture.rs"]
mod calibration_fixture;

use asupersync::Cx;
use serde_json::{Value, json};
use skillranker::config::ConfigSources;
use skillranker::context::source::SourceOptions;
use skillranker::effects::{EffectGate, Scope};
use skillranker::evaluation::batch::{BatchConfig, execute_evaluation_batch};
use skillranker::evaluation::calibration_replay::calibration_case_from_replay;
use skillranker::evaluation::{CaseKey, EvaluationCaseRecord, EvaluationSplit, JudgedLabel};
use skillranker::jev::OriginScopedCredential;
use skillranker::jev::client::TransportFuture;
use skillranker::jev::codec::Request;
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, CalibrationCaseInput, ManagedRankingPolicy, PriorSnapshot,
    evaluate_case_loss,
};
use skillranker::limits::DurationMillis;
use skillranker::output::{ErrorKind, GateStatus, OutputDocument, RunStatus};
use skillranker::pipeline::{
    EvaluationInput, EvaluationReplayCapture, JevTransport, RankArgs, StageEvidence,
    execute_pipeline_with_context_and_capture,
};
use skillranker::privacy::{EffectFlags, NetworkConsent};
use skillranker::replay::frozen::{FrozenReplayInputs, FrozenScoreInput};
use skillranker::replay::{CapturedCandidate, ReplayCase, ReplayPolicy, execute_replay};
use skillranker::roster::LocalPath;
use skillranker::runtime::{EntryClock, ProcessInvocation};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PROMPT: &str = "Inspect the failing parser test and explain the next step.";

#[derive(Clone, Copy, Debug)]
enum LocalPolicy {
    Excluded,
    ManualOnly,
    Snoozed,
    AlreadyLoaded,
}

impl LocalPolicy {
    fn reason(self) -> &'static str {
        match self {
            Self::Excluded | Self::ManualOnly => "excluded",
            Self::Snoozed => "snoozed",
            Self::AlreadyLoaded => "already-loaded",
        }
    }
}

struct NoProvider;

impl JevTransport for NoProvider {
    fn send<'a>(
        &'a self,
        _request: &'a Request,
        _credential: Option<&'a OriginScopedCredential>,
        _consent: NetworkConsent,
        _cx: &'a Cx,
        _clock: &'a EntryClock,
    ) -> TransportFuture<'a> {
        panic!("local admission must finish without provider work");
    }
}

fn run(policy: LocalPolicy, complete_stages: bool) -> (Value, ReplayCase) {
    let root = support::private_store_dir("local-abstention-capture");
    let workspace = root.join("workspace");
    let skill = workspace.join(".claude/skills/parser_diagnostic");
    let home = root.join("home");
    let config = root.join("config");
    for directory in [&skill, &home, &config.join("sr")] {
        fs::create_dir_all(directory).unwrap();
    }
    let restriction = if matches!(policy, LocalPolicy::ManualOnly) {
        "disable-model-invocation: true\n"
    } else {
        ""
    };
    let bytes = format!(
        "---\nname: parser_diagnostic\ndescription: Diagnose failing parser tests\nusage: reference\n{restriction}---\nInspect the parser failure and run a targeted test.\n"
    );
    fs::write(skill.join("SKILL.md"), &bytes).unwrap();
    let workspace = fs::canonicalize(&workspace).unwrap();
    let exclusions = if matches!(policy, LocalPolicy::Excluded) {
        "exclude_skills=['parser_diagnostic']\n"
    } else {
        ""
    };
    fs::write(
        config.join("sr/config.toml"),
        format!(
            "[ranking]\ngate=0.8\nfits=0.7\nw_fit=1.5\nw_prior=0.0\nw_phase=0.25\ntop=1\nshortlist=3\n{exclusions}"
        ),
    )
    .unwrap();

    let event = |id: &str, parent: Option<&str>, role: &str, kind: &str, tool: Value| {
        json!({
            "event_id": id, "parent_id": parent, "turn_id": "turn",
            "agent_id": "agent", "branch_id": "main", "role": role,
            "kind": kind, "text": if role == "user" { PROMPT } else { "" },
            "tool": tool
        })
    };
    let events = if matches!(policy, LocalPolicy::AlreadyLoaded) {
        vec![
            event("earlier", None, "user", "message", Value::Null),
            event(
                "invoke",
                Some("earlier"),
                "assistant",
                "tool_invocation",
                json!({
                    "call_id": "load", "name": "Skill", "status": "attempted",
                    "arguments": "{\"skill\":\"parser_diagnostic\"}", "result": null
                }),
            ),
            event(
                "loaded",
                Some("invoke"),
                "tool",
                "tool_result",
                json!({
                    "call_id": "load", "name": "Skill", "status": "succeeded",
                    "arguments": null, "result": bytes
                }),
            ),
            event("request", Some("loaded"), "user", "message", Value::Null),
        ]
    } else {
        vec![event("request", None, "user", "message", Value::Null)]
    };
    let context = json!({
        "schema_version": 1, "harness": "claude_code",
        "producer_id": "local-abstention-test", "workspace_root": workspace,
        "session_id": "session", "agent_id": "agent", "branch_id": "main",
        "context_epoch": "epoch",
        "current_request": {
            "event_id": "request", "text": PROMPT,
            "attachments_omitted": false, "essential_attachment_missing": false
        },
        "events": events, "explicit_skill_references": [], "supplied_loads": []
    });
    if matches!(policy, LocalPolicy::Snoozed) {
        // Trusted controls use the public normalized-session namespace, not
        // the imported opaque session string or another producer's scope.
        let namespace = json!([
            "skillranker.normalized-ranking.v2",
            1,
            workspace,
            "claude_code",
            "local-abstention-test",
            "agent",
            "session"
        ]);
        let session = format!(
            "ranking-session-v2-{}",
            blake3::hash(&serde_json::to_vec(&namespace).unwrap()).to_hex()
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        fs::write(
            config.join("sr/snoozes.toml"),
            format!(
                "schema_version=1\n[[snooze]]\nevent_id='prior-event'\nworkspace_root={:?}\nsession_id={session:?}\nagent_branch='main'\ncreated_at_unix_ms={now}\nexpires_at_unix_ms={}\n",
                workspace.to_str().unwrap(), now + 1_800_000,
            ),
        )
        .unwrap();
    }

    let args = RankArgs {
        workspace,
        user_config_root: Some(config),
        home: Some(home),
        cache_dir: Some(root.join("cache")),
        ledger_dir: Some(root.join("ledger")),
        sources: ConfigSources::default(),
        gate: EffectGate::new(
            EffectFlags {
                allow_network: true,
                no_cache: true,
                no_ledger: true,
                no_persist: true,
                ..EffectFlags::default()
            },
            Scope::Rank,
        )
        .unwrap(),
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
        DurationMillis::new("test", 10_000, 30_000).unwrap(),
        DurationMillis::new("cleanup", 200, 30_000).unwrap(),
    )
    .unwrap();
    let invocation = ProcessInvocation::from_clock(clock).unwrap();
    let cx = invocation.request_cx().unwrap();
    let input = EvaluationInput::from(serde_json::to_vec(&context).unwrap());
    let input = if complete_stages {
        input.with_complete_stages()
    } else {
        input
    };
    let mut evidence = StageEvidence::default();
    let mut capture = EvaluationReplayCapture::default();
    let output = invocation
        .runtime()
        .block_on(execute_pipeline_with_context_and_capture(
            &invocation,
            &cx,
            args,
            Some(&NoProvider),
            input,
            &mut evidence,
            None,
            &mut capture,
        ))
        .unwrap()
        .as_value()
        .clone();
    assert!(invocation.shutdown_within(Duration::from_secs(5)));
    assert_eq!(output["decision"], "abstain", "{policy:?}: {output}");
    assert_eq!(output["reason"], policy.reason(), "{output}");
    assert!(evidence.admitted.is_empty());
    assert!(evidence.wide.is_none() && evidence.rerank.is_none());
    assert!(evidence.measurement_error.is_none());
    assert_eq!(evidence.complete_stages, complete_stages);
    assert!(!root.join("cache").exists());
    assert!(!root.join("ledger").exists());
    assert!(capture.error.is_none(), "{:?}", capture.error);
    (
        output,
        capture.replay.expect("local outcome must be captured"),
    )
}

fn judged(replay: &ReplayCase, positive: bool) -> (EvaluationCaseRecord, JudgedLabel) {
    let roster: Vec<_> = replay
        .frozen_inputs
        .as_ref()
        .unwrap()
        .visible_roster
        .iter()
        .map(|member| member.skill_id.clone())
        .collect();
    let label = JudgedLabel {
        schema_version: 1,
        case_id: replay.case_id.clone(),
        revision: 1,
        acceptable_skills: if positive {
            BTreeSet::from([roster[0].clone()])
        } else {
            BTreeSet::new()
        },
        explicit_directive: None,
        no_skill_needed: !positive,
        constraints: Vec::new(),
        adjudicator: "independent-reviewer".into(),
        created_at_unix_ms: replay.created_at_unix_ms,
        notes: None,
    };
    let record = EvaluationCaseRecord {
        schema_version: 1,
        key: CaseKey::new("frame", "family", &replay.case_id, 0, "baseline"),
        split: EvaluationSplit::Holdout,
        prompt_summary: None,
        roster_skills: roster,
        decision: "abstain".into(),
        suggested_skills: Vec::new(),
        fits: BTreeMap::new(),
        gate_score: None,
        relevance_abstention: true,
        operational_failure: false,
    };
    (record, label)
}

fn loss(case: &CalibrationCaseInput, policy: &ManagedRankingPolicy) -> Option<u64> {
    evaluate_case_loss(
        case,
        policy,
        &PriorSnapshot::from_judgments(&[], 0).unwrap(),
        CURRENT_PRIOR_POLICY_VERSION,
    )
}

#[test]
fn local_admission_preserves_complete_evidence_without_inventing_provider_answers() {
    for policy in [
        LocalPolicy::Excluded,
        LocalPolicy::ManualOnly,
        LocalPolicy::Snoozed,
        LocalPolicy::AlreadyLoaded,
    ] {
        for complete_stages in [false, true] {
            let (output, replay) = run(policy, complete_stages);
            replay.validate().unwrap();
            let replayed = execute_replay(&replay, None).unwrap();
            assert_eq!(replayed.run_status, RunStatus::Complete);
            assert_eq!(replayed.gate_status, GateStatus::NotApplicable);
            assert_eq!(replayed.recomputed_decision.as_deref(), Some("abstain"));
            let changed = ReplayPolicy {
                gate_threshold: Some(0.0),
                fit_threshold: Some(0.0),
                w_prior: Some(0.5),
                ..ReplayPolicy::default()
            };
            let rerun = execute_replay(&replay, Some(&changed)).unwrap();
            assert_eq!(rerun.run_status, RunStatus::Complete);
            assert_eq!(rerun.recomputed_decision.as_deref(), Some("abstain"));
            let batch = execute_evaluation_batch(
                std::io::Cursor::new(serde_json::to_vec(&replay).unwrap()),
                &BatchConfig {
                    compare_policy: Some(changed),
                    ..BatchConfig::default()
                },
                &EntryClock::capture().unwrap(),
            )
            .unwrap();
            assert_eq!(batch.run_status, RunStatus::Complete);
            assert_eq!(batch.completeness.cases_completed, 1);
            assert_eq!(batch.completeness.stages_required, 0);
            assert_eq!(batch.completeness.stages_completed, 0);
            let comparison = batch.replay_policy_comparison.unwrap();
            assert_eq!(comparison.unchanged_recommendations, 1);
            assert_eq!(comparison.unknown_cases, 0);
            assert!(batch.loss_summary.mean_loss.is_none());
            let frozen = replay.frozen_inputs.as_ref().unwrap();
            assert_eq!(frozen.provider, "local");
            assert!(frozen.roster_complete);
            assert_eq!(frozen.visible_roster.len(), 1);
            assert!(
                frozen
                    .visible_roster
                    .iter()
                    .all(|member| !member.pre_fit_eligible)
            );
            assert!(frozen.stages.is_empty() && frozen.numeric_inputs.is_empty());
            assert!(replay.captured_request.candidate_options.is_empty());
            assert!(replay.recorded_responses.wide.is_none());
            assert!(replay.recorded_responses.rerank.is_none());
            assert!(replay.manifest.stages_recorded.is_empty());
            assert_eq!(
                replay.captured_request.context_text.as_deref(),
                Some(PROMPT)
            );
            for field in [
                "requests",
                "http_attempts",
                "input_tokens",
                "output_tokens",
                "unknown_usage_attempts",
            ] {
                assert_eq!(output["usage"][field], 0);
            }
            for field in [
                "needs_skill",
                "choice_confidence",
                "none_probability",
                "phase",
            ] {
                assert!(output[field].is_null());
            }
            let profile = &replay.local_evidence.scoring_profile;
            assert_eq!((profile.gate_threshold, profile.fit_threshold), (0.8, 0.7));
            assert_eq!(
                (profile.w_fit, profile.w_prior, profile.w_phase),
                (1.5, 0.0, 0.25)
            );
            assert_eq!((profile.top_k, profile.shortlist_m), (1, Some(3)));
            let id = &frozen.visible_roster[0].skill_id;
            if matches!(policy, LocalPolicy::Snoozed) {
                assert!(replay.local_evidence.active_snoozes.contains(id));
            }
            if matches!(policy, LocalPolicy::AlreadyLoaded) {
                let loaded = &replay.local_evidence.loaded_references;
                assert_eq!(loaded.len(), 1);
                assert_eq!(&loaded[0].skill_id, id);
                assert_eq!(
                    loaded[0].content_hash,
                    frozen.visible_roster[0].content_hash
                );
            }

            for positive in [false, true] {
                let (record, label) = judged(&replay, positive);
                let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
                assert!(case.local_advisory_abstention);
                assert!(!case.stage2_present && !case.operationally_unavailable);
                assert!(case.needs_skill_gate.is_none() && case.none_probability.is_none());
                assert!(case.phase.is_none() && case.candidates.is_empty());
                for gate_threshold in [0.0, 1.0] {
                    let proposed = ManagedRankingPolicy {
                        gate_threshold,
                        fit_threshold: 0.0,
                        w_fit: 2.0,
                        w_prior: 0.5,
                        w_phase: 1.0,
                        top_k: 1,
                        shortlist_m: 3,
                    };
                    assert_eq!(loss(&case, &proposed), Some(u64::from(positive)));
                }
            }
        }
    }
}

#[test]
fn resealed_local_claims_need_complete_ineligible_evidence_and_no_provider_work() {
    let (_, original) = run(LocalPolicy::Excluded, false);
    let (record, label) = judged(&original, false);
    for mutation in 0..17 {
        let mut replay = original.clone();
        let frozen = replay.frozen_inputs.as_mut().unwrap();
        match mutation {
            0 => frozen.visible_roster[0].pre_fit_eligible = true,
            1 => frozen.provider = "typesafe".into(),
            2 => {
                frozen.roster_complete = false;
                replay.historical_decision["roster"]["partial"] = json!(true);
            }
            3 => frozen.numeric_inputs.push(FrozenScoreInput {
                skill_id: frozen.visible_roster[0].skill_id.clone(),
                prior_delta: 0.0,
                phase_match: 0.0,
            }),
            4 => replay
                .captured_request
                .candidate_options
                .push(CapturedCandidate {
                    skill_id: frozen.visible_roster[0].skill_id.clone(),
                    invocation_name: "parser_diagnostic".into(),
                    content_hash: frozen.visible_roster[0].content_hash.clone(),
                    source: "claude_code.project".into(),
                    usage_kind: "reference".into(),
                    visibility: Some(frozen.visible_roster[0].visibility.clone()),
                    description: None,
                    excerpt: None,
                }),
            5 => replay.historical_decision["reason"] = json!("low-fit"),
            6 => replay.historical_decision["usage"]["input_tokens"] = json!(1),
            7 => replay.historical_decision["roster"]["eligible"] = json!(1),
            8 => replay.historical_decision["choice_confidence"] = json!(0.8),
            9 => replay.historical_decision["model"]["wide_returned"] = json!("unexpected-model"),
            10 => replay.historical_decision["roster"]["wide_candidates"] = json!(1),
            11 => {
                replay.historical_decision["usage"]["requests"] = json!(1);
                replay.historical_decision["usage"]["http_attempts"] = json!(1);
            }
            12 => {
                let (_, _, provider) = calibration_fixture::fixture(1, &[0]);
                frozen.stages = provider.frozen_inputs.unwrap().stages;
            }
            13 => replay.historical_decision["cache"]["wide_hit"] = json!(true),
            14 => replay.historical_decision["cache"]["age_ms"] = json!(5),
            15 => replay.historical_decision["roster"]["retrieval"] = json!("quill-bm25"),
            _ => replay.historical_decision["roster"]["total"] = json!(0),
        }
        FrozenReplayInputs::seal(&mut replay).unwrap();
        if matches!(mutation, 1 | 2) {
            // Ordinary missing inference or incomplete local membership is
            // unknown, even with an apparent historical local reason.
            replay.validate().unwrap();
            let replayed = execute_replay(&replay, None).unwrap();
            assert_eq!(replayed.run_status, RunStatus::Partial);
            assert_eq!(replayed.gate_status, GateStatus::NotEstablished);
            assert!(replayed.recomputed_decision.is_none());
        } else {
            assert!(replay.validate().is_err(), "local mutation {mutation}");
            assert!(execute_replay(&replay, None).is_err());
        }
        assert!(
            calibration_case_from_replay(&record, &label, false, &replay).is_err(),
            "resealing contradictory local evidence must not admit mutation {mutation}"
        );
    }
}

#[test]
fn local_outcomes_do_not_replace_unknown_measurements_or_operational_failures() {
    let (_, mut replay) = run(LocalPolicy::Excluded, false);
    let (mut record, label) = judged(&replay, true);
    let case = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
    let policy = ManagedRankingPolicy {
        top_k: 1,
        shortlist_m: 3,
        ..ManagedRankingPolicy::BASELINE
    };
    let mut legacy = serde_json::to_value(&case).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("local_advisory_abstention");
    let missing: CalibrationCaseInput = serde_json::from_value(legacy).unwrap();
    assert!(!missing.local_advisory_abstention);
    assert_eq!(loss(&missing, &policy), None);

    for mutation in 0..6 {
        let mut contradictory = case.clone();
        match mutation {
            0 => contradictory.operationally_unavailable = true,
            1 => contradictory.needs_skill_gate = Some(0.0),
            2 => contradictory.none_probability = Some(1.0),
            3 => contradictory.phase = Some("debugging".into()),
            4 => contradictory.stage2_present = true,
            _ => contradictory
                .acceptable_skills
                .push("invalid skill id".into()),
        }
        assert_eq!(loss(&contradictory, &policy), None);
    }

    replay.historical_decision["decision"] = json!("unavailable");
    replay.historical_decision["reason"] = json!("superseded");
    replay.historical_decision["error"] = OutputDocument::failure_with_details(
        ErrorKind::Superseded,
        "Source changed before publication.",
        "Run again using current source.",
        false,
    )
    .as_value()["error"]
        .clone();
    record.decision = "unavailable".into();
    record.operational_failure = true;
    record.relevance_abstention = false;
    FrozenReplayInputs::seal(&mut replay).unwrap();
    let failed = calibration_case_from_replay(&record, &label, false, &replay).unwrap();
    assert!(!failed.local_advisory_abstention);
    assert!(failed.operationally_unavailable);
    assert_eq!(loss(&failed, &policy), Some(2));
}
