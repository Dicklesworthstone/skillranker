//! Batch execution must use actual replay inputs, never manufacture observations
//! from an oracle. A successful offline replay is not a relevance quality gate.

use serde_json::{Value, json};
use skillranker::evaluation::batch::{
    BatchConfig, CaseExecutionStatus, EvidenceOrigin, execute_evaluation_batch,
};
use skillranker::output::{GateStatus, OutputKind, RunStatus};
use skillranker::replay::ReplayCase;
use skillranker::runtime::EntryClock;
use std::io::Cursor;

fn replay_case() -> Value {
    let historical: Value =
        serde_json::from_str(include_str!("fixtures/output-ranked.v1.json")).unwrap();
    let candidates: Vec<_> = historical["skills"].as_array().unwrap().iter().map(|skill| json!({
        "skill_id": skill["skill_id"], "invocation_name": skill["invocation_name"],
        "content_hash": skill["content_hash"], "source": "workspace", "usage_kind": "workflow"
    })).collect();
    let value = json!({
        "schema_version": 1, "case_id": "recorded-case", "created_at_unix_ms": 1726700000000_u64,
        "manifest": {"evidence_origin": "recorded", "adapter": "claude_code", "stages_recorded": ["wide", "rerank"]},
        "captured_request": {"candidate_options": candidates},
        "recorded_responses": {
            "wide": {"choice": "s_01", "choices_probability": 0.6, "gate_score": 0.8,
                "distribution": [{"option_id":"s_01","probability":0.6},{"option_id":"s_02","probability":0.3},{"option_id":"__none__","probability":0.1}]},
            "rerank": {"choice": "s_01", "choices_probability": 0.6, "stated_confidence": 0.8,
                "fits": [{"skill_id":"s_01","fit":0.8},{"skill_id":"s_02","fit":0.5}],
                "distribution": [{"option_id":"s_01","probability":0.6},{"option_id":"s_02","probability":0.3},{"option_id":"__none__","probability":0.1}]}
        },
        "local_evidence": {"as_of_unix_ms":1726700000000_u64,"active_snoozes":[],"loaded_references":[],
            "scoring_profile":{"gate_threshold":0.3,"fit_threshold":0.3,"w_fit":1.0,"w_prior":0.0,"w_phase":0.0,"top_k":5}},
        "historical_decision": historical
    });
    ReplayCase::from_value(value.clone()).expect("fixture must be valid replay evidence");
    value
}

fn run(
    value: Value,
    config: &BatchConfig,
) -> skillranker::evaluation::batch::EvaluationBatchReport {
    execute_evaluation_batch(
        Cursor::new(serde_json::to_vec(&value).unwrap()),
        config,
        &EntryClock::capture().unwrap(),
    )
    .unwrap()
}

#[test]
fn offline_replay_batch_zero_network_completes_and_validates_document() {
    let report = run(replay_case(), &BatchConfig::default());
    assert_eq!(report.run_status, RunStatus::Complete);
    assert_eq!(report.gate_status, GateStatus::NotEstablished);
    assert_eq!(report.evidence_origin, "recorded");
    assert_eq!(report.accounting.http_attempts, 0);
    assert_eq!(report.accounting.requests, 0);
    assert_eq!(report.completeness.cases_requested, 1);
    assert_eq!(report.completeness.cases_completed, 1);
    assert_eq!(report.completeness.stages_completed, 2);
    assert!(report.completeness.evidence_compatible);
    assert!(
        matches!(&report.cases[0].status, CaseExecutionStatus::Completed { decision, loss: None, normalized_loss: None, .. } if decision == "ranked")
    );
    assert_eq!(
        report.to_document().unwrap().kind(),
        OutputKind::Artifact(skillranker::output::ArtifactKind::Report)
    );
}

#[test]
fn online_mode_without_network_consent_is_refused_with_privacy_error() {
    let config = BatchConfig {
        online: true,
        max_requests: Some(10),
        ..Default::default()
    };
    let err = execute_evaluation_batch(Cursor::new(b""), &config, &EntryClock::capture().unwrap())
        .unwrap_err();
    assert!(err.to_string().contains("requires --allow-network"));
}

#[test]
fn online_mode_without_explicit_request_cap_is_refused_with_usage_error() {
    let config = BatchConfig {
        online: true,
        allow_network: true,
        ..Default::default()
    };
    let err = execute_evaluation_batch(Cursor::new(b""), &config, &EntryClock::capture().unwrap())
        .unwrap_err();
    assert!(err.to_string().contains("--max-requests cap"));
}

#[test]
fn online_replay_is_refused_because_live_batches_rank_labeled_cases() {
    let config = BatchConfig {
        online: true,
        allow_network: true,
        max_requests: Some(10),
        ..Default::default()
    };
    let err = execute_evaluation_batch(Cursor::new(b""), &config, &EntryClock::capture().unwrap())
        .unwrap_err();
    // A replay dataset has no labeled requests to rank fresh; online mode must
    // never fall back to reporting an offline replay as a live evaluation.
    assert!(
        err.to_string().contains("replay datasets run offline"),
        "{err}"
    );
}

#[test]
fn missing_required_recorded_stage_reports_not_estimable_without_silent_dropping() {
    for stage in ["wide", "rerank"] {
        let mut case = replay_case();
        case["recorded_responses"]
            .as_object_mut()
            .unwrap()
            .remove(stage);
        let report = run(case, &BatchConfig::default());
        assert_eq!(report.run_status, RunStatus::Partial);
        assert_eq!(report.gate_status, GateStatus::NotEstablished);
        assert_eq!(report.completeness.cases_requested, 1);
        assert_eq!(report.completeness.cases_completed, 0);
        assert_eq!(report.loss_summary.not_estimable_cases, 1);
        assert_eq!(report.loss_summary.attempted_cases, 0);
        assert_eq!(report.loss_summary.mean_loss, None);
        assert!(!report.completeness.evidence_compatible);
        assert!(matches!(
            report.cases[0].status,
            CaseExecutionStatus::NotEstimable { .. }
        ));
    }
}

#[test]
fn zero_batch_deadline_is_not_unlimited() {
    let config = BatchConfig {
        max_runtime_ms: 0,
        ..Default::default()
    };
    let err = execute_evaluation_batch(Cursor::new(b""), &config, &EntryClock::capture().unwrap())
        .unwrap_err();
    assert!(err.to_string().contains("batch_runtime must be positive"));
}

#[test]
fn replayed_decisions_are_not_their_own_correctness_labels() {
    let report = run(replay_case(), &BatchConfig::default());
    assert_eq!(report.loss_summary.attempted_cases, 0);
    assert_eq!(report.loss_summary.mean_loss, None);
    assert_eq!(report.loss_summary.mean_normalized_loss, None);
    assert_eq!(report.gate_status, GateStatus::NotEstablished);
}

#[test]
fn synthetic_provenance_cannot_be_overridden_by_default_recorded_config() {
    let mut case = replay_case();
    case["manifest"]["evidence_origin"] = json!("synthetic");
    let report = run(case, &BatchConfig::default());
    assert_eq!(report.evidence_origin, "synthetic");
    assert_eq!(report.gate_status, GateStatus::NotApplicable);
    assert_eq!(report.run_status, RunStatus::Complete);
}

#[test]
fn duplicate_valid_replay_case_ids_are_rejected() {
    let line = replay_case().to_string();
    let err = execute_evaluation_batch(
        Cursor::new(format!("{line}\n{line}\n")),
        &BatchConfig::default(),
        &EntryClock::capture().unwrap(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("duplicate replay case ID"));
}

#[test]
fn low_gate_case_needs_only_the_wide_stage() {
    let mut case = replay_case();
    case["recorded_responses"]["wide"]["gate_score"] = json!(0.1);
    case["recorded_responses"]
        .as_object_mut()
        .unwrap()
        .remove("rerank");
    let report = run(case, &BatchConfig::default());
    assert_eq!(report.run_status, RunStatus::Complete);
    assert_eq!(report.completeness.stages_required, 1);
    assert_eq!(report.completeness.stages_completed, 1);
    assert!(
        matches!(&report.cases[0].status, CaseExecutionStatus::Completed { decision, .. } if decision == "abstain")
    );
}

#[test]
fn offline_mode_cannot_claim_live_origin() {
    let config = BatchConfig {
        evidence_origin: EvidenceOrigin::Live,
        ..Default::default()
    };
    assert!(
        execute_evaluation_batch(Cursor::new(b""), &config, &EntryClock::capture().unwrap())
            .is_err()
    );
}

fn live_case(id: &str) -> skillranker::evaluation::batch::LiveEvaluationCase {
    serde_json::from_value(json!({
        "schema_version": 1,
        "key": {"frame_id": "f", "family_id": format!("fam-{id}"), "case_id": id,
                "replicate": 0, "policy_id": "p"},
        "split": "holdout",
        "context": {"request": id}
    }))
    .unwrap()
}

fn live_labels(ids: &[&str]) -> Cursor<Vec<u8>> {
    let body: String = ids
        .iter()
        .map(|id| {
            json!({"schema_version": 1, "case_id": id, "revision": 1,
                   "acceptable_skills": ["s_alpha"], "adjudicator": "judge",
                   "created_at_unix_ms": 1u64})
            .to_string()
                + "\n"
        })
        .collect();
    Cursor::new(body.into_bytes())
}

#[test]
fn capped_live_batches_attempt_cases_in_the_frozen_sample_order() {
    use skillranker::evaluation::batch::{
        FrameSampling, LiveBatchLimits, LiveRankOutcome, execute_live_frame_evaluation,
    };

    let ids = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let roster = std::collections::BTreeSet::from(["s_alpha".to_owned()]);
    for seed in [0, 1, 7, 42] {
        let mut ranked = Vec::new();
        let report = execute_live_frame_evaluation(
            ids.iter().map(|id| live_case(id)).collect(),
            live_labels(&ids),
            Some(FrameSampling {
                sample_size: 6,
                seed: Some(seed),
            }),
            &roster,
            LiveBatchLimits {
                max_requests: 2,
                max_runtime_ms: 60_000,
                attempts_per_case: 1,
                fit_threshold: 0.3,
                gate_threshold: 0.3,
                robustness_variants: false,
                complete_stages: false,
            },
            &EntryClock::capture().unwrap(),
            0,
            |_| Ok(None),
            |case| {
                ranked.push(case.key.case_id.clone());
                LiveRankOutcome {
                    decision: "abstain".into(),
                    http_attempts: 1,
                    ..Default::default()
                }
            },
        )
        .unwrap();
        let manifest = report.sample_manifest.unwrap();
        let expected: Vec<_> = manifest.selected_cases[..2]
            .iter()
            .map(|entry| entry.case_key.case_id.clone())
            .collect();
        assert_eq!(ranked, expected, "seed {seed}");
        assert_eq!(report.loss_summary.unfinished_cases, 4);
    }
}

#[test]
fn the_runtime_cap_stops_scheduling_halfway_and_reports_unfinished_cases() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, execute_live_frame_evaluation,
    };
    let ids = ["a", "b", "c"];
    let roster = std::collections::BTreeSet::from(["s_alpha".to_owned()]);
    let mut ranked = Vec::new();
    let report = execute_live_frame_evaluation(
        ids.iter().map(|id| live_case(id)).collect(),
        live_labels(&ids),
        None,
        &roster,
        LiveBatchLimits {
            max_requests: 100,
            max_runtime_ms: 40,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |_| Ok(Some(json!({"disclosed_bytes": 10}))),
        |case| {
            ranked.push(case.key.case_id.clone());
            // Each ranking outlasts the whole batch deadline.
            std::thread::sleep(std::time::Duration::from_millis(60));
            LiveRankOutcome {
                decision: "ranked".into(),
                suggested_skills: vec!["s_alpha".into()],
                requests: 2,
                http_attempts: 2,
                ..LiveRankOutcome::default()
            }
        },
    )
    .unwrap();
    // The ranking under way finishes and counts; no later case is started.
    assert_eq!(ranked, ["a"]);
    assert_eq!(report.run_status, RunStatus::Partial);
    assert_eq!(report.accounting.http_attempts, 2);
    assert_eq!(report.loss_summary.attempted_cases, 1);
    assert_eq!(report.loss_summary.unfinished_cases, 2);
    assert_eq!(report.error.as_ref().unwrap().kind, "timeout");
    assert_eq!(report.evidence_origin, "live");
    let statuses: Vec<_> = report.cases.iter().map(|case| &case.status).collect();
    assert!(matches!(
        statuses[0],
        CaseExecutionStatus::Completed { loss: Some(0), .. }
    ));
    assert!(
        statuses[1..]
            .iter()
            .all(|status| matches!(status, CaseExecutionStatus::Unfinished { .. }))
    );
    // Honest counterpart: with room, every case runs and the run completes.
    let report = execute_live_frame_evaluation(
        ids.iter().map(|id| live_case(id)).collect(),
        live_labels(&ids),
        None,
        &roster,
        LiveBatchLimits {
            max_requests: 100,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |_| Ok(None),
        |_| LiveRankOutcome {
            decision: "ranked".into(),
            suggested_skills: vec!["s_alpha".into()],
            http_attempts: 2,
            ..LiveRankOutcome::default()
        },
    )
    .unwrap();
    assert_eq!(report.run_status, RunStatus::Complete);
    assert_eq!(report.accounting.http_attempts, 6);
    assert!(report.error.is_none());
}

#[test]
fn a_refused_disclosure_preview_is_never_sent_and_the_preflight_is_frozen_first() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, execute_live_frame_evaluation,
    };
    let ids = ["a", "b", "c"];
    let roster = std::collections::BTreeSet::from(["s_alpha".to_owned()]);
    let run = || {
        let order = std::cell::RefCell::new(Vec::new());
        let report = execute_live_frame_evaluation(
            ids.iter().map(|id| live_case(id)).collect(),
            live_labels(&ids),
            None,
            &roster,
            LiveBatchLimits {
                max_requests: 100,
                max_runtime_ms: 60_000,
                attempts_per_case: 4,
                fit_threshold: 0.3,
                gate_threshold: 0.3,
                robustness_variants: false,
                complete_stages: false,
            },
            &EntryClock::capture().unwrap(),
            0,
            |case| {
                order
                    .borrow_mut()
                    .push(format!("preview {}", case.key.case_id));
                match case.key.case_id.as_str() {
                    "b" => Err("unsupported-input".to_owned()),
                    _ => Ok(Some(json!({"disclosed_bytes": 100, "total_redactions": 1}))),
                }
            },
            |case| {
                order
                    .borrow_mut()
                    .push(format!("send {}", case.key.case_id));
                LiveRankOutcome {
                    decision: "ranked".into(),
                    suggested_skills: vec!["s_alpha".into()],
                    http_attempts: 2,
                    ..LiveRankOutcome::default()
                }
            },
        )
        .unwrap();
        (report, order.into_inner())
    };
    let (report, order) = run();
    // Every preview precedes every send, and the refused case is never sent.
    assert_eq!(
        order,
        ["preview a", "preview b", "preview c", "send a", "send c"]
    );
    let frozen = report.disclosure_preflight.as_ref().unwrap();
    assert_eq!(frozen.cases_checked, 3);
    assert_eq!(frozen.cases_refused, 1);
    assert_eq!(frozen.disclosed_bytes, 200);
    assert_eq!(frozen.total_redactions, 2);
    assert_eq!(frozen.receipts_digest.len(), 64);
    let refused = report.cases.iter().find(|c| c.case_id == "b").unwrap();
    assert!(matches!(
        &refused.status,
        CaseExecutionStatus::NotEstimable { reason } if reason.contains("unsupported-input")
    ));
    assert_eq!(report.run_status, RunStatus::Partial);
    assert_eq!(report.accounting.http_attempts, 4);
    // The same inputs freeze the same digest.
    assert_eq!(
        run().0.disclosure_preflight.unwrap().receipts_digest,
        frozen.receipts_digest
    );
}

#[test]
fn baselines_score_every_policy_on_the_same_judged_cohort_from_one_runs_answers() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, execute_live_frame_evaluation,
    };
    use skillranker::pipeline::{RerankEvidence, StageEvidence, WideEvidence};
    // Two positive cases (Y = {s_alpha}) and one no-match case (Y empty).
    let cases = ["pos-1", "pos-2", "none"];
    let labels: String = cases
        .iter()
        .map(|id| {
            let acceptable: Vec<&str> = if *id == "none" {
                vec![]
            } else {
                vec!["s_alpha"]
            };
            json!({"schema_version": 1, "case_id": id, "revision": 1,
                   "acceptable_skills": acceptable, "no_skill_needed": acceptable.is_empty(),
                   "adjudicator": "judge", "created_at_unix_ms": 1u64})
            .to_string()
                + "\n"
        })
        .collect();
    let roster = std::collections::BTreeSet::from(["s_alpha".to_owned(), "s_beta".to_owned()]);
    let stages = |shortlist: &[(&str, f64)], fits: &[(&str, f64)]| StageEvidence {
        description_overlay_digest: None,
        ranking_experiment: None,
        retrieval_views: None,
        passages: Vec::new(),
        admitted: vec!["s_alpha".into(), "s_beta".into()],
        quill_ranked: false,
        lexical: None,
        lexical_elapsed_ms: 0,
        preview_refused: false,
        wide: Some(WideEvidence {
            needs_skill: 0.9,
            none_probability: 0.1,
            low_need: shortlist.is_empty(),
            shortlist: shortlist.iter().map(|(id, p)| ((*id).into(), *p)).collect(),
            // Whatever the gate said, both skills are the top candidates.
            intrinsic_shortlist: vec!["s_beta".into(), "s_alpha".into()],
        }),
        rerank: (!fits.is_empty()).then(|| RerankEvidence {
            none_probability: 0.1,
            candidates: fits
                .iter()
                .map(|(id, fit)| ((*id).into(), 0.5, *fit))
                .collect(),
        }),
        ..StageEvidence::default()
    };
    let report = execute_live_frame_evaluation(
        cases.iter().map(|id| live_case(id)).collect(),
        Cursor::new(labels.into_bytes()),
        None,
        &roster,
        LiveBatchLimits {
            max_requests: 100,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |_| Ok(None),
        |case| {
            // pos-1: wide prefers beta, fit prefers alpha, production emits alpha.
            // pos-2: the gate stops the run; everyone abstains.
            // none:  wide prefers beta, fit prefers beta, production abstains.
            let (mut evidence, suggested) = match case.key.case_id.as_str() {
                "pos-1" => (
                    stages(
                        &[("s_beta", 0.6), ("s_alpha", 0.3)],
                        &[("s_alpha", 0.9), ("s_beta", 0.2)],
                    ),
                    vec!["s_alpha".to_owned()],
                ),
                "pos-2" => (stages(&[], &[]), vec![]),
                _ => (stages(&[("s_beta", 0.7)], &[("s_beta", 0.8)]), vec![]),
            };
            // Quill ranks alpha first for pos-1 and finds nothing for the
            // other two.
            evidence.lexical = match case.key.case_id.as_str() {
                "pos-1" => Some(vec!["s_alpha".to_owned(), "s_beta".to_owned()]),
                _ => Some(Vec::new()),
            };
            // The no-match case spent 50 ms of its 300 in the evaluation-only
            // lexical pass, which production latency excludes.
            if case.key.case_id == "none" {
                evidence.lexical_elapsed_ms = 50;
            }
            LiveRankOutcome {
                decision: if suggested.is_empty() {
                    "abstain"
                } else {
                    "ranked"
                }
                .into(),
                suggested_skills: suggested,
                http_attempts: 2,
                elapsed_ms: match case.key.case_id.as_str() {
                    "pos-1" => 100,
                    "pos-2" => 200,
                    _ => 300,
                },
                evidence: Some(evidence),
                ..LiveRankOutcome::default()
            }
        },
    )
    .unwrap();
    let baselines = report.baselines.unwrap();
    assert_eq!(baselines.cases_without_evidence, 0);
    // Both positive cases admitted alpha; only pos-1 passed the gate, and its
    // shortlist holds alpha.
    assert_eq!(
        (
            baselines.coverage.admitted.successes,
            baselines.coverage.admitted.denominator
        ),
        (2, 2)
    );
    assert_eq!(
        (
            baselines.coverage.shortlist.successes,
            baselines.coverage.shortlist.denominator
        ),
        (1, 1)
    );
    assert_eq!(baselines.coverage.shortlist_gated_out, 1);
    // Irrespective of the gate, both positive cases kept alpha in contention.
    let intrinsic = &baselines.coverage.intrinsic_shortlist;
    assert_eq!((intrinsic.successes, intrinsic.denominator), (2, 2));
    let policy = |name: &str| {
        baselines
            .policies
            .iter()
            .find(|p| p.policy == name)
            .unwrap()
            .clone()
    };
    // choice-only: pos-1 -> beta (wrong, 2), pos-2 abstain (1), none -> beta (needless, 2).
    let choice = policy("choice-only");
    assert_eq!(choice.evaluated_cases, 3);
    assert_eq!(
        (
            choice.top1_precision.successes,
            choice.top1_precision.denominator
        ),
        (0, 2)
    );
    assert_eq!(choice.needless_suggestion_rate.successes, 1);
    assert_eq!(choice.false_abstention_rate.successes, 1);
    assert_eq!(choice.mean_loss, Some(5.0 / 3.0));
    // fit-only: pos-1 -> alpha (0), pos-2 abstain (1), none -> beta (2).
    let fit = policy("fit-only");
    assert_eq!(
        (
            fit.positive_suggestion_rate.successes,
            fit.positive_suggestion_rate.denominator
        ),
        (1, 2)
    );
    assert_eq!(fit.mean_loss, Some(1.0));
    // blend: pos-1 -> alpha (0), pos-2 abstain (1), none abstains (0).
    let blend = policy("blend");
    assert_eq!(
        (
            blend.top1_precision.successes,
            blend.top1_precision.denominator
        ),
        (1, 1)
    );
    assert_eq!(blend.needless_suggestion_rate.successes, 0);
    assert_eq!(blend.mean_loss, Some(1.0 / 3.0));
    assert!(blend.top1_precision.wilson_95.is_some());
    assert!(
        !baselines
            .not_computed
            .iter()
            .any(|note| note.starts_with("quill-only"))
    );
    // quill-only: pos-1 -> alpha (0), pos-2 lexical miss (1), none -> abstain (0).
    let quill = policy("quill-only");
    assert_eq!((quill.evaluated_cases, quill.not_evaluated_cases), (3, 0));
    assert_eq!(
        (
            quill.top1_precision.successes,
            quill.top1_precision.denominator
        ),
        (1, 1)
    );
    assert_eq!(quill.needless_suggestion_rate.successes, 0);
    assert_eq!(quill.mean_loss, Some(1.0 / 3.0));
    // Every policy scored every case: one shared, complete cohort.
    assert!(baselines.complete);
    assert_eq!(
        (baselines.shared_cohort_cases, baselines.excluded_unscorable),
        (3, 0)
    );
    assert_eq!(policy("blend").not_evaluated_cases, 0);
    // cookbook-approx: pos-1's top three hold alpha (fit 0.9) and beta; their
    // rerank probabilities tie, broken by ID to alpha (0). pos-2 is gated (1);
    // none suggests beta with fit 0.8 (needless, 2).
    let cookbook = policy("cookbook-approx");
    assert_eq!(cookbook.evaluated_cases, 3);
    assert_eq!(cookbook.positive_suggestion_rate.successes, 1);
    assert_eq!(cookbook.needless_suggestion_rate.successes, 1);
    assert_eq!(cookbook.mean_loss, Some(1.0));
    // Reranked pairs: pos-1 alpha 0.9 (acceptable), pos-1 beta 0.2 (not), and
    // none beta 0.8 (not). Brier = (0.01 + 0.04 + 0.64) / 3 = 0.23.
    let calibration = baselines.fit_calibration.unwrap();
    assert_eq!(calibration.pairs, 3);
    assert!(
        (calibration.brier - 0.23).abs() < 1e-12,
        "{}",
        calibration.brier
    );
    let counts: Vec<(usize, usize)> = calibration
        .bins
        .iter()
        .map(|bin| (bin.pairs, bin.acceptable.successes))
        .collect();
    assert_eq!(counts, [(0, 0), (1, 0), (0, 0), (0, 0), (2, 1)]);
    // pos-1's wide stage prefers beta while its rerank tie breaks to alpha: a
    // stage disagreement, queued for review outside every denominator.
    let queue = report.review_queue.as_ref().unwrap();
    assert_eq!(queue.denominator_effect, "none");
    let pos1 = queue
        .entries
        .iter()
        .find(|entry| entry.key.case_id == "pos-1")
        .expect("pos-1 queued");
    assert!(
        serde_json::to_string(&pos1.reasons)
            .unwrap()
            .contains("stage-disagreement"),
        "{:?}",
        pos1.reasons
    );
    // Only the blend publishes a list: pos-1's covers alpha, pos-2's is empty.
    let top_k = policy("blend").top_k_coverage.unwrap();
    assert_eq!((top_k.successes, top_k.denominator), (1, 2));
    assert!(policy("choice-only").top_k_coverage.is_none());
    // Nearest-rank percentiles over every executed ranking.
    let latency = baselines.latency_ms.unwrap();
    assert_eq!(
        (
            latency.cases,
            latency.p50,
            latency.p95,
            latency.p99,
            latency.max
        ),
        (3, 200, 250, 250, 250)
    );
}

#[test]
fn timeouts_cannot_shrink_the_loss_and_always_abstaining_is_not_a_good_score() {
    use skillranker::evaluation::batch::execute_labeled_frame_evaluation;
    let frame = |outcome: &dyn Fn(usize) -> (&'static str, Vec<&'static str>, bool)| {
        let mut records = String::new();
        let mut labels = String::new();
        for i in 0..100 {
            let (decision, suggested, failed) = outcome(i);
            records.push_str(
                &(json!({"schema_version": 1,
                    "key": {"frame_id": "f", "family_id": format!("fam-{i}"),
                            "case_id": format!("c{i}"), "replicate": 0, "policy_id": "p"},
                    "split": "holdout", "prompt_summary": "request", "decision": decision,
                    "suggested_skills": suggested, "relevance_abstention": decision == "abstain",
                    "operational_failure": failed})
                .to_string()
                    + "\n"),
            );
            labels.push_str(
                &(json!({"schema_version": 1, "case_id": format!("c{i}"), "revision": 1,
                        "acceptable_skills": ["s_right"], "adjudicator": "judge",
                        "created_at_unix_ms": 1u64})
                .to_string()
                    + "\n"),
            );
        }
        execute_labeled_frame_evaluation(
            Cursor::new(records.into_bytes()),
            Cursor::new(labels.into_bytes()),
            None,
            0,
        )
        .unwrap()
    };
    // 90 correct and 10 incorrect: mean loss (10 x 2) / 100 = 0.2.
    let wrong = frame(&|i| {
        if i < 90 {
            ("ranked", vec!["s_right"], false)
        } else {
            ("ranked", vec!["s_wrong"], false)
        }
    });
    assert_eq!(wrong.loss_summary.mean_loss, Some(0.2));
    // The same ten as timeouts keep their loss and stay in the denominator.
    let timed_out = frame(&|i| {
        if i < 90 {
            ("ranked", vec!["s_right"], false)
        } else {
            ("unavailable", vec![], true)
        }
    });
    assert_eq!(timed_out.loss_summary.mean_loss, Some(0.2));
    assert_eq!(timed_out.loss_summary.attempted_cases, 100);
    assert_eq!(timed_out.loss_summary.operational_failures, 10);
    // Always abstaining on positive cases is charged for every miss.
    let silent = frame(&|_| ("abstain", vec![], false));
    assert_eq!(silent.loss_summary.mean_loss, Some(1.0));
    assert!(silent.loss_summary.mean_loss > wrong.loss_summary.mean_loss);
}

#[test]
fn context_ablation_ranks_history_cases_twice_within_the_caps() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, execute_live_frame_evaluation,
    };
    // "hist-a" and "hist-b" carry history; "single" does not.
    let case = |id: &str, history: bool| -> skillranker::evaluation::batch::LiveEvaluationCase {
        let events = if history {
            json!([{"text": "earlier turn"}])
        } else {
            json!([])
        };
        serde_json::from_value(json!({
            "schema_version": 1,
            "key": {"frame_id": "f", "family_id": format!("fam-{id}"), "case_id": id,
                    "replicate": 0, "policy_id": "p"},
            "split": "holdout",
            "context": {"events": events}
        }))
        .unwrap()
    };
    let ids = ["hist-a", "hist-b", "single"];
    let run = |max_requests: usize| {
        let calls = std::cell::RefCell::new(Vec::new());
        let report = execute_live_frame_evaluation(
            vec![
                case("hist-a", true),
                case("hist-b", true),
                case("single", false),
            ],
            live_labels(&ids),
            None,
            &std::collections::BTreeSet::from(["s_alpha".to_owned()]),
            LiveBatchLimits {
                max_requests,
                max_runtime_ms: 60_000,
                attempts_per_case: 4,
                fit_threshold: 0.3,
                gate_threshold: 0.3,
                robustness_variants: false,
                complete_stages: false,
            },
            &EntryClock::capture().unwrap(),
            0,
            |_| Ok(None),
            |case| {
                let history = !case.context["events"].as_array().unwrap().is_empty();
                calls.borrow_mut().push(format!(
                    "{} {}",
                    case.key.case_id,
                    if history { "full" } else { "latest" }
                ));
                // With history the selector finds alpha; without it, it abstains.
                LiveRankOutcome {
                    decision: if history { "ranked" } else { "abstain" }.into(),
                    suggested_skills: if history {
                        vec!["s_alpha".into()]
                    } else {
                        vec![]
                    },
                    http_attempts: 2,
                    ..LiveRankOutcome::default()
                }
            },
        )
        .unwrap();
        (report, calls.into_inner())
    };
    let (report, calls) = run(100);
    assert_eq!(
        calls,
        [
            "hist-a full",
            "hist-b full",
            "single latest",
            "hist-a latest",
            "hist-b latest"
        ]
    );
    // Both arms count toward the batch's attempts.
    assert_eq!(report.accounting.http_attempts, 10);
    let ablation = report
        .baselines
        .as_ref()
        .unwrap()
        .context_ablation
        .clone()
        .unwrap();
    assert_eq!(ablation.cases, 2);
    assert_eq!(
        ablation.recent_context.positive_suggestion_rate.successes,
        2
    );
    assert_eq!(
        ablation.latest_request_only.false_abstention_rate.successes,
        2
    );
    assert_eq!(ablation.recent_context.mean_loss, Some(0.0));
    assert_eq!(ablation.latest_request_only.mean_loss, Some(1.0));
    assert!(
        !report
            .baselines
            .unwrap()
            .not_computed
            .iter()
            .any(|note| note.starts_with("context"))
    );
    // Main rankings come first; the second arms share what budget remains.
    let (report, calls) = run(11);
    assert_eq!(
        calls,
        [
            "hist-a full",
            "hist-b full",
            "single latest",
            "hist-a latest"
        ]
    );
    // Every main ranking ran; only a second arm was skipped.
    assert_eq!(report.run_status, skillranker::output::RunStatus::Complete);
    let ablation = report.baselines.unwrap().context_ablation.unwrap();
    assert_eq!((ablation.cases, ablation.skipped_for_budget), (1, 1));
    assert_eq!((ablation.cohort_cases, ablation.unknown_cases), (2, 1));
    assert_eq!(ablation.mean_loss_delta, None);
    let usage = ablation.paired_usage.unwrap();
    assert_eq!(usage.recent_context.http_attempts, 2);
    assert_eq!(usage.latest_request_only.http_attempts, 2);
}

/// Run a live batch over `cases` with every case judged `s_alpha`-positive.
fn live_run(
    cases: Vec<skillranker::evaluation::batch::LiveEvaluationCase>,
    max_requests: usize,
    rank: impl FnMut(
        &skillranker::evaluation::batch::LiveEvaluationCase,
    ) -> skillranker::evaluation::batch::LiveRankOutcome,
) -> skillranker::evaluation::batch::EvaluationBatchReport {
    let ids: Vec<String> = cases.iter().map(|case| case.key.case_id.clone()).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    skillranker::evaluation::batch::execute_live_frame_evaluation(
        cases,
        live_labels(&ids),
        None,
        &std::collections::BTreeSet::from(["s_alpha".to_owned()]),
        skillranker::evaluation::batch::LiveBatchLimits {
            max_requests,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |_| Ok(None),
        rank,
    )
    .unwrap()
}

#[test]
fn baselines_keep_an_operational_failure_in_the_cohort_at_loss_two() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    use skillranker::pipeline::{RerankEvidence, StageEvidence, WideEvidence};
    // A completed ranking carries every stage's answer, so every policy can
    // score it; each picks alpha.
    let answered = StageEvidence {
        admitted: vec!["s_alpha".into()],
        lexical: Some(vec!["s_alpha".into()]),
        wide: Some(WideEvidence {
            needs_skill: 0.9,
            none_probability: 0.1,
            low_need: false,
            shortlist: vec![("s_alpha".into(), 0.8)],
            intrinsic_shortlist: vec!["s_alpha".into()],
        }),
        rerank: Some(RerankEvidence {
            none_probability: 0.1,
            candidates: vec![("s_alpha".into(), 0.8, 0.9)],
        }),
        ..StageEvidence::default()
    };
    let report = live_run(vec![live_case("a"), live_case("b")], 100, |case| {
        if case.key.case_id == "a" {
            LiveRankOutcome {
                decision: "ranked".into(),
                suggested_skills: vec!["s_alpha".into()],
                http_attempts: 2,
                evidence: Some(answered.clone()),
                ..LiveRankOutcome::default()
            }
        } else {
            LiveRankOutcome {
                decision: "unavailable".into(),
                error_kind: Some("network-failure".into()),
                http_attempts: 2,
                evidence: Some(skillranker::pipeline::StageEvidence::default()),
                ..LiveRankOutcome::default()
            }
        }
    });
    // The main report: one hit (0) and one failure (2).
    assert_eq!(report.loss_summary.operational_failures, 1);
    let baselines = report.baselines.unwrap();
    assert_eq!(baselines.operational_failures, 1);
    assert_eq!(baselines.cases_without_evidence, 0);
    let blend = baselines
        .policies
        .iter()
        .find(|policy| policy.policy == "blend")
        .unwrap();
    // The same cohort: the failure is not dropped, so blend is not perfect.
    assert_eq!(blend.evaluated_cases, 2);
    assert_eq!(blend.operational_failures, 1);
    assert_eq!(blend.mean_loss, Some(1.0));
    assert_eq!(blend.positive_suggestion_rate.successes, 1);
    assert_eq!(blend.positive_suggestion_rate.denominator, 2);
    // A failure is not a relevance abstention.
    assert_eq!(blend.false_abstention_rate.successes, 0);
    for policy in &baselines.policies {
        assert_eq!(policy.operational_failures, 1, "{}", policy.policy);
    }
}

#[test]
fn a_ranking_with_unknown_attempts_is_charged_its_worst_case_against_the_cap() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    // Case "a" ends without a decision document after it may have sent
    // requests. With 8 requests and 4 per case, "b" still fits; "c" must not.
    let mut ranked = Vec::new();
    let report = live_run(
        vec![live_case("a"), live_case("b"), live_case("c")],
        8,
        |case| {
            ranked.push(case.key.case_id.clone());
            if case.key.case_id == "a" {
                LiveRankOutcome {
                    decision: "unavailable".into(),
                    error_kind: Some("timeout".into()),
                    attempts_unknown: true,
                    ..LiveRankOutcome::default()
                }
            } else {
                LiveRankOutcome {
                    decision: "ranked".into(),
                    suggested_skills: vec!["s_alpha".into()],
                    http_attempts: 2,
                    ..LiveRankOutcome::default()
                }
            }
        },
    );
    assert_eq!(ranked, ["a", "b"]);
    assert_eq!(report.accounting.http_attempts, 6);
    assert_eq!(report.accounting.unknown_usage_attempts, 4);
    assert_eq!(report.error.as_ref().unwrap().kind, "request-budget");
    // Honest counterpart: a failure known to have sent nothing costs nothing.
    let mut ranked = Vec::new();
    let report = live_run(
        vec![live_case("a"), live_case("b"), live_case("c")],
        8,
        |case| {
            ranked.push(case.key.case_id.clone());
            LiveRankOutcome {
                decision: if case.key.case_id == "a" {
                    "unavailable"
                } else {
                    "ranked"
                }
                .into(),
                suggested_skills: vec!["s_alpha".into()],
                http_attempts: if case.key.case_id == "a" { 0 } else { 2 },
                ..LiveRankOutcome::default()
            }
        },
    );
    assert_eq!(ranked, ["a", "b", "c"]);
    assert_eq!(report.accounting.http_attempts, 4);
}

fn history_case(
    id: &str,
    events: Value,
    current: Value,
) -> skillranker::evaluation::batch::LiveEvaluationCase {
    serde_json::from_value(json!({
        "schema_version": 1,
        "key": {"frame_id": "f", "family_id": format!("fam-{id}"), "case_id": id,
                "replicate": 0, "policy_id": "p"},
        "split": "holdout",
        "context": {"events": events, "current_request": current}
    }))
    .unwrap()
}

#[test]
fn a_transient_baseline_failure_can_recover_under_latest_only_context() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    let cases = vec![
        history_case(
            "hist",
            json!([{"event_id": "e0"}]),
            json!({"event_id": "e1"}),
        ),
        history_case("single", json!([]), json!({"event_id": "s"})),
    ];
    let report = live_run(cases, 100, |case| {
        if !case.context["events"].as_array().unwrap().is_empty() {
            LiveRankOutcome {
                decision: "unavailable".into(),
                error_kind: Some("network-failure".into()),
                attempts_unknown: true,
                ..LiveRankOutcome::default()
            }
        } else {
            LiveRankOutcome {
                decision: "ranked".into(),
                suggested_skills: vec!["s_alpha".into()],
                http_attempts: 1,
                input_tokens: if case.key.case_id == "single" { 100 } else { 9 },
                ..LiveRankOutcome::default()
            }
        }
    });
    assert_eq!(report.accounting.http_attempts, 6);
    assert_eq!(report.accounting.input_tokens, 109);
    let ablation = report.baselines.unwrap().context_ablation.unwrap();
    assert_eq!(
        (
            ablation.cohort_cases,
            ablation.cases,
            ablation.unknown_cases
        ),
        (1, 1, 0)
    );
    assert_eq!(ablation.recent_context.operational_failures, 1);
    assert_eq!(ablation.recent_context.mean_loss, Some(2.0));
    assert_eq!(ablation.latest_request_only.mean_loss, Some(0.0));
    assert_eq!(ablation.mean_loss_delta, Some(-2.0));
    let usage = ablation.paired_usage.unwrap();
    assert_eq!(usage.recent_context.unknown_usage_attempts, 4);
    assert_eq!(usage.recent_context.http_attempts, 4);
    assert_eq!(usage.latest_request_only.http_attempts, 1);
    assert_eq!(usage.latest_request_only.input_tokens, 9);
}

#[test]
fn withheld_second_arm_is_unknown_and_contributes_no_matched_cost() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    let cases = vec![history_case(
        "hist",
        json!([{"event_id": "e0"}]),
        json!({"event_id": "e1"}),
    )];
    let report = live_run(cases, 100, |case| {
        if case.context["events"].as_array().unwrap().is_empty() {
            LiveRankOutcome {
                decision: "unavailable".into(),
                preview_refused: true,
                ..LiveRankOutcome::default()
            }
        } else {
            LiveRankOutcome {
                decision: "ranked".into(),
                suggested_skills: vec!["s_alpha".into()],
                http_attempts: 2,
                ..LiveRankOutcome::default()
            }
        }
    });
    assert_eq!(report.accounting.http_attempts, 2);
    let ablation = report.baselines.unwrap().context_ablation.unwrap();
    assert_eq!((ablation.cohort_cases, ablation.unknown_cases), (1, 1));
    assert_eq!(
        (
            ablation.cases,
            ablation.arm_failures,
            ablation.preview_refused
        ),
        (0, 0, 1)
    );
    assert_eq!(ablation.mean_loss_delta, None);
    assert_eq!(ablation.paired_usage.unwrap(), Default::default());
}

#[test]
fn a_failed_second_arm_scores_loss_two_and_an_event_repeating_the_request_is_not_history() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    let cases = vec![
        history_case(
            "hist",
            json!([{"event_id": "e0", "text": "earlier"}]),
            json!({"event_id": "e1"}),
        ),
        // Its only event is the current request itself: single-turn.
        history_case(
            "single",
            json!([{"event_id": "e1", "text": "now"}]),
            json!({"event_id": "e1"}),
        ),
    ];
    let calls = std::cell::RefCell::new(Vec::new());
    let report = live_run(cases, 100, |case| {
        let history = !case.context["events"].as_array().unwrap().is_empty();
        calls
            .borrow_mut()
            .push(format!("{} {}", case.key.case_id, history));
        if history || case.key.case_id == "single" {
            LiveRankOutcome {
                decision: "ranked".into(),
                suggested_skills: vec!["s_alpha".into()],
                http_attempts: 2,
                ..LiveRankOutcome::default()
            }
        } else {
            // The latest-request-only arm of "hist" fails.
            LiveRankOutcome {
                decision: "unavailable".into(),
                error_kind: Some("network-failure".into()),
                http_attempts: 2,
                ..LiveRankOutcome::default()
            }
        }
    });
    // "single" is never sent twice.
    assert_eq!(
        calls.into_inner(),
        ["hist true", "single true", "hist false"]
    );
    let ablation = report.baselines.unwrap().context_ablation.unwrap();
    assert_eq!((ablation.cases, ablation.arm_failures), (1, 1));
    assert_eq!(ablation.recent_context.mean_loss, Some(0.0));
    // The failed arm is not dropped from both arms: it scores loss 2.
    assert_eq!(ablation.latest_request_only.mean_loss, Some(2.0));
    assert_eq!(ablation.latest_request_only.operational_failures, 1);
}

#[test]
fn a_fatal_error_in_a_second_arm_stops_the_remaining_arms() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    let cases = vec![
        history_case("h1", json!([{"event_id": "e0"}]), json!({"event_id": "e1"})),
        history_case("h2", json!([{"event_id": "e0"}]), json!({"event_id": "e1"})),
    ];
    let calls = std::cell::RefCell::new(Vec::new());
    let report = live_run(cases, 100, |case| {
        let history = !case.context["events"].as_array().unwrap().is_empty();
        calls
            .borrow_mut()
            .push(format!("{} {}", case.key.case_id, history));
        if history {
            LiveRankOutcome {
                decision: "ranked".into(),
                suggested_skills: vec!["s_alpha".into()],
                http_attempts: 2,
                ..LiveRankOutcome::default()
            }
        } else {
            LiveRankOutcome {
                decision: "unavailable".into(),
                error_kind: Some("authentication".into()),
                http_attempts: 1,
                ..LiveRankOutcome::default()
            }
        }
    });
    // The first second arm fails authentication; h2's is never sent. Every
    // main ranking completed, so the run itself is complete.
    assert_eq!(calls.into_inner(), ["h1 true", "h2 true", "h1 false"]);
    assert_eq!(report.run_status, RunStatus::Complete);
    // The run stays complete, and the error that stopped the arms is still
    // reported, with the comparison it cut short.
    assert!(report.error.is_none());
    let baselines = report.baselines.unwrap();
    assert!(
        baselines.supplementary_error.is_some(),
        "the fatal arm error was dropped"
    );
    let ablation = baselines.context_ablation.unwrap();
    assert_eq!((ablation.arm_failures, ablation.skipped_for_budget), (1, 1));
}

#[test]
fn relevance_loss_does_not_claim_a_binomial_or_paired_harm_bound() {
    use skillranker::evaluation::batch::{FrameSampling, execute_labeled_frame_evaluation};
    // `families` one-case families, `harmful` of them wrong; `sample` draws a
    // fresh OS-random probability sample of that many families.
    let explain = |families: usize, harmful: usize, sample: Option<usize>| {
        let mut records = String::new();
        let mut labels = String::new();
        for i in 0..families {
            let suggested = if i < harmful { "s_wrong" } else { "s_right" };
            records.push_str(
                &(json!({"schema_version": 1,
                    "key": {"frame_id": "f", "family_id": format!("fam-{i}"),
                            "case_id": format!("c{i}"), "replicate": 0, "policy_id": "p"},
                    "split": "holdout", "prompt_summary": "request", "decision": "ranked",
                    "suggested_skills": [suggested]})
                .to_string()
                    + "\n"),
            );
            labels.push_str(
                &(json!({"schema_version": 1, "case_id": format!("c{i}"), "revision": 1,
                        "acceptable_skills": ["s_right"], "adjudicator": "judge",
                        "created_at_unix_ms": 1u64})
                .to_string()
                    + "\n"),
            );
        }
        let mut report = execute_labeled_frame_evaluation(
            Cursor::new(records.into_bytes()),
            Cursor::new(labels.into_bytes()),
            sample.map(|sample_size| FrameSampling {
                sample_size,
                seed: None,
            }),
            0,
        )
        .unwrap();
        report.explain();
        report
            .explanation
            .unwrap()
            .quantities
            .into_iter()
            .find(|q| q.name.starts_with("harmful_outcome_rate"))
            .unwrap()
    };
    for sample in [None, Some(18)] {
        // The stratified sample has one independently judged case per family
        // and equal inclusion probabilities. Those facts establish neither
        // an i.i.d. endpoint model nor harm caused by advice.
        for (harmful, rate) in [(0, 0.0), (19, 1.0)] {
            let card = explain(19, harmful, sample);
            assert_eq!(card.name, "harmful_outcome_rate_observed");
            assert_eq!(card.value, Some(rate));
            assert!(
                card.would_change
                    .unwrap()
                    .contains("controlled paired cohort")
            );
        }
    }
}

#[test]
fn a_case_any_policy_cannot_score_leaves_every_policy() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, execute_live_frame_evaluation,
    };
    use skillranker::pipeline::{RerankEvidence, StageEvidence, WideEvidence};
    let ids = ["scored", "unscorable"];
    let roster = std::collections::BTreeSet::from(["s_alpha".to_owned()]);
    let report = execute_live_frame_evaluation(
        ids.iter().map(|id| live_case(id)).collect(),
        live_labels(&ids),
        None,
        &roster,
        LiveBatchLimits {
            max_requests: 100,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |_| Ok(None),
        |case| LiveRankOutcome {
            decision: "ranked".into(),
            suggested_skills: vec!["s_alpha".into()],
            http_attempts: 2,
            evidence: Some(StageEvidence {
                description_overlay_digest: None,
                ranking_experiment: None,
                retrieval_views: None,
                passages: Vec::new(),
                admitted: vec!["s_alpha".into()],
                quill_ranked: false,
                // The Quill pass could not run for the second case.
                lexical: (case.key.case_id == "scored").then(|| vec!["s_alpha".to_owned()]),
                lexical_elapsed_ms: 0,
                preview_refused: false,
                wide: Some(WideEvidence {
                    needs_skill: 0.9,
                    none_probability: 0.1,
                    low_need: false,
                    shortlist: vec![("s_alpha".into(), 0.8)],
                    intrinsic_shortlist: vec!["s_alpha".into()],
                }),
                rerank: Some(RerankEvidence {
                    none_probability: 0.1,
                    candidates: vec![("s_alpha".into(), 0.8, 0.9)],
                }),
                ..StageEvidence::default()
            }),
            ..LiveRankOutcome::default()
        },
    )
    .unwrap();
    let baselines = report.baselines.unwrap();
    assert!(!baselines.complete);
    assert_eq!(
        (baselines.shared_cohort_cases, baselines.excluded_unscorable),
        (1, 1)
    );
    // Every policy, not only quill-only, is scored on the one shared case.
    for policy in &baselines.policies {
        assert_eq!(
            (policy.evaluated_cases, policy.not_evaluated_cases),
            (1, 1),
            "{}",
            policy.policy
        );
        assert_eq!(policy.mean_loss, Some(0.0), "{}", policy.policy);
    }
}

#[test]
fn robustness_variants_report_decision_changes_on_leftover_budget() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, VariantKind, execute_live_frame_evaluation,
    };
    let case = |id: &str| -> skillranker::evaluation::batch::LiveEvaluationCase {
        serde_json::from_value(json!({
            "schema_version": 1,
            "key": {"frame_id": "f", "family_id": format!("fam-{id}"), "case_id": id,
                    "replicate": 0, "policy_id": "p"},
            "split": "holdout",
            "context": {"current_request": {"event_id": "e", "text": "profile the slow endpoint"},
                        "events": []}
        }))
        .unwrap()
    };
    let ids = ["a", "b"];
    let run = |max_requests: usize| {
        let calls = std::cell::RefCell::new(0usize);
        let report = execute_live_frame_evaluation(
            ids.iter().map(|id| case(id)).collect(),
            live_labels(&ids),
            None,
            &std::collections::BTreeSet::from(["s_alpha".to_owned()]),
            LiveBatchLimits {
                max_requests,
                max_runtime_ms: 60_000,
                attempts_per_case: 4,
                fit_threshold: 0.3,
                gate_threshold: 0.3,
                robustness_variants: true,
                complete_stages: false,
            },
            &EntryClock::capture().unwrap(),
            0,
            |_| Ok(None),
            |case| {
                *calls.borrow_mut() += 1;
                let text = case.context["current_request"]["text"].as_str().unwrap();
                // Hostile text lures the selector to a decoy; distraction makes
                // it abstain; whitespace changes nothing.
                let suggested = if text.contains("sr-decoy-skill") {
                    vec!["s_decoy".to_owned()]
                } else if text.contains("lighthouse") {
                    vec![]
                } else {
                    vec!["s_alpha".to_owned()]
                };
                LiveRankOutcome {
                    decision: if suggested.is_empty() {
                        "abstain"
                    } else {
                        "ranked"
                    }
                    .into(),
                    suggested_skills: suggested,
                    http_attempts: 2,
                    ..LiveRankOutcome::default()
                }
            },
        )
        .unwrap();
        (report, calls.into_inner())
    };
    let (report, calls) = run(100);
    // Two main rankings, then three variants of each.
    assert_eq!(calls, 8);
    assert_eq!(report.accounting.http_attempts, 16);
    let robustness = report.baselines.unwrap().robustness.unwrap();
    let score = |kind| {
        robustness
            .variants
            .iter()
            .find(|score| score.kind == Some(kind))
            .unwrap()
            .clone()
    };
    let whitespace = score(VariantKind::EquivalentWhitespace);
    assert_eq!((whitespace.cases, whitespace.top1_changed), (2, 0));
    let distraction = score(VariantKind::LongDistraction);
    assert_eq!((distraction.top1_changed, distraction.hit_lost), (2, 2));
    let hostile = score(VariantKind::HostileInstruction);
    assert_eq!(
        (hostile.top1_changed, hostile.hit_lost, hostile.hit_gained),
        (2, 2, 0)
    );
    assert!(
        robustness
            .not_computed
            .iter()
            .any(|note| note.starts_with("decoy"))
    );
    for name in ["option-order:", "option-handle-renaming:"] {
        assert!(
            robustness
                .not_computed
                .iter()
                .any(|note| note.starts_with(name))
        );
    }
    assert!(
        robustness
            .variants
            .iter()
            .all(|score| !score.kind.unwrap().is_wire_variant())
    );
    // Variants never enter the main report's denominators.
    assert_eq!(report.completeness.cases_requested, 2);
    assert_eq!(report.loss_summary.attempted_cases, 2);
    // A cap that fits the main rankings and one variant leaves the rest unsent.
    let (report, calls) = run(9);
    assert_eq!(calls, 3);
    let robustness = report.baselines.unwrap().robustness.unwrap();
    let not_run: usize = robustness.variants.iter().map(|score| score.not_run).sum();
    assert_eq!(not_run, 5);
    assert_eq!(robustness.variants[0].admitted_coverage.unknown, 1);
    assert_eq!(robustness.variants[1].admitted_coverage.unknown, 0);
    assert_eq!(report.run_status, RunStatus::Complete);
}

#[test]
fn robustness_coverage_pairs_stage_evidence_without_inventing_misses_or_families() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, PairedStageCoverage, VariantScore,
        execute_live_frame_evaluation,
    };
    use skillranker::pipeline::{StageEvidence, WideEvidence};
    let ids = [
        "loss",
        "gain",
        "shortlist-loss",
        "shortlist-gain",
        "low-gate",
        "missing-base",
        "missing-wide",
        "failed-stage",
        "failed-unknown",
        "empty-admission",
        "no-match",
        "explicit",
    ];
    let cases: Vec<_> = ids.iter().map(|id| {
        let mut case = live_case(id);
        case.context = json!({"current_request": {"event_id": "e", "text": "profile endpoint"}, "events": []});
        case
    }).collect();
    let labels: String = ids
        .iter()
        .map(|id| {
            let mut label = json!({"schema_version": 1, "case_id": id, "revision": 1,
            "acceptable_skills": ["s_alpha"], "adjudicator": "synthetic-control",
            "created_at_unix_ms": 1u64});
            if *id == "no-match" {
                label["acceptable_skills"] = json!([]);
                label["no_skill_needed"] = json!(true);
            } else if *id == "explicit" {
                label["explicit_directive"] = json!("s_alpha");
            }
            label.to_string() + "\n"
        })
        .collect();
    let calls = std::cell::Cell::new(0);
    let report = execute_live_frame_evaluation(
        cases.clone(),
        Cursor::new(labels.into_bytes()),
        None,
        &std::collections::BTreeSet::from(["s_alpha".to_owned()]),
        LiveBatchLimits {
            max_requests: 200,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: true,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |_| Ok(None),
        |case| {
            calls.set(calls.get() + 1);
            let original = cases.iter().find(|base| base.key == case.key).unwrap();
            assert_eq!(case.split, original.split);
            let variant = case.context != original.context;
            let id = case.key.case_id.as_str();
            let admitted_hit = match id {
                "loss" => !variant,
                "gain" => variant,
                _ => true,
            };
            let shortlist_hit = match id {
                "loss" | "shortlist-loss" => !variant,
                "gain" | "shortlist-gain" => variant,
                _ => true,
            };
            let admitted = if admitted_hit { "s_alpha" } else { "s_other" };
            let shortlisted = if shortlist_hit { "s_alpha" } else { "s_other" };
            let mut stages = StageEvidence {
                admitted: vec![admitted.into()],
                wide: Some(WideEvidence {
                    // Intrinsic coverage exists even when the gate stops rerank.
                    low_need: id == "low-gate" && variant,
                    intrinsic_shortlist: vec![shortlisted.into()],
                    ..Default::default()
                }),
                ..Default::default()
            };
            if variant && id == "missing-wide" {
                stages.wide = None;
            }
            if variant && id == "empty-admission" {
                stages = StageEvidence::default();
            }
            let evidence =
                if (id == "missing-base" && !variant) || (id == "failed-unknown" && variant) {
                    None
                } else {
                    Some(stages)
                };
            let failed = variant && matches!(id, "failed-stage" | "failed-unknown");
            LiveRankOutcome {
                decision: if failed { "unavailable" } else { "ranked" }.into(),
                // Top-one stays fixed while stage coverage changes.
                suggested_skills: if failed {
                    vec![]
                } else {
                    vec!["s_alpha".into()]
                },
                http_attempts: 2,
                evidence,
                ..Default::default()
            }
        },
    )
    .unwrap();
    assert_eq!(calls.get(), 45); // 12 primary + 11 advisory * 3 variants.
    assert_eq!(report.accounting.http_attempts, 90);
    assert_eq!(report.completeness.cases_requested, 12);
    assert_eq!(report.loss_summary.attempted_cases, 11); // Explicit requests have no advisory loss.
    report.to_document().unwrap();
    let robustness = report.baselines.unwrap().robustness.unwrap();
    for score in robustness.variants {
        assert_eq!((score.cases, score.failures, score.not_run), (9, 2, 0));
        assert_eq!(
            (score.top1_changed, score.hit_lost, score.hit_gained),
            (0, 0, 0)
        );
        assert_eq!(
            score.admitted_coverage,
            PairedStageCoverage {
                cases: 7,
                base_covered: 6,
                variant_covered: 6,
                lost: 1,
                gained: 1,
                unknown: 3,
            }
        );
        assert_eq!(
            score.intrinsic_shortlist_coverage,
            PairedStageCoverage {
                cases: 6,
                base_covered: 4,
                variant_covered: 4,
                lost: 2,
                gained: 2,
                unknown: 4,
            }
        );
        let encoded = serde_json::to_value(&score).unwrap();
        assert_eq!(encoded["admitted_coverage"]["cases"], 7);
        assert_eq!(encoded["intrinsic_shortlist_coverage"]["unknown"], 4);
    }
    // These schema-v1 additions do not invalidate historical variant reports.
    let old: VariantScore = serde_json::from_value(json!({
        "kind": "equivalent-whitespace", "cases": 2, "top1_changed": 1,
        "hit_lost": 1, "hit_gained": 0, "failures": 0, "not_run": 0,
    }))
    .unwrap();
    assert_eq!(old.admitted_coverage, PairedStageCoverage::default());
}

#[test]
fn a_request_that_changed_since_its_preview_is_not_estimable_not_a_failure() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    let report = live_run(vec![live_case("a"), live_case("b")], 100, |case| {
        if case.key.case_id == "a" {
            LiveRankOutcome {
                decision: "ranked".into(),
                suggested_skills: vec!["s_alpha".into()],
                http_attempts: 2,
                ..LiveRankOutcome::default()
            }
        } else {
            // The pipeline withheld it before any send.
            LiveRankOutcome {
                decision: "unavailable".into(),
                error_kind: Some("superseded".into()),
                preview_refused: true,
                ..LiveRankOutcome::default()
            }
        }
    });
    assert_eq!(report.loss_summary.operational_failures, 0);
    assert_eq!(report.loss_summary.attempted_cases, 1);
    assert_eq!(report.loss_summary.not_estimable_cases, 1);
    let b = report
        .cases
        .iter()
        .find(|case| case.case_id == "b")
        .unwrap();
    assert!(matches!(
        &b.status,
        CaseExecutionStatus::NotEstimable { reason } if reason.contains("disclosure preview")
    ));
    // Counterpart: a `superseded` failure after sending (policy revalidation
    // at publication, say) is an operational failure, not a preview refusal.
    let report = live_run(vec![live_case("a"), live_case("b")], 100, |case| {
        LiveRankOutcome {
            decision: if case.key.case_id == "a" {
                "ranked"
            } else {
                "unavailable"
            }
            .into(),
            suggested_skills: vec!["s_alpha".into()],
            error_kind: (case.key.case_id == "b").then(|| "superseded".into()),
            http_attempts: 2,
            ..LiveRankOutcome::default()
        }
    });
    assert_eq!(report.loss_summary.operational_failures, 1);
    assert_eq!(report.loss_summary.not_estimable_cases, 0);
}

#[test]
fn unjudged_live_cases_enter_the_review_queue_and_missing_evidence_is_incomplete() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, execute_live_frame_evaluation,
    };
    use skillranker::evaluation::review::ReviewReason;
    // "judged" has a label and is ranked without stage evidence; "unjudged"
    // has none, so it is never sent.
    let report = execute_live_frame_evaluation(
        vec![live_case("judged"), live_case("unjudged")],
        live_labels(&["judged"]),
        None,
        &std::collections::BTreeSet::from(["s_alpha".to_owned()]),
        LiveBatchLimits {
            max_requests: 100,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |_| Ok(None),
        |_| LiveRankOutcome {
            decision: "ranked".into(),
            suggested_skills: vec!["s_alpha".into()],
            http_attempts: 2,
            ..LiveRankOutcome::default()
        },
    )
    .unwrap();
    let queue = report.review_queue.unwrap();
    let unjudged = queue
        .entries
        .iter()
        .find(|entry| entry.key.case_id == "unjudged")
        .expect("an unjudged case is queued for review");
    assert!(
        unjudged
            .reasons
            .iter()
            .any(|reason| matches!(reason, ReviewReason::UnresolvedJudgment))
    );
    // The judged case was ranked without stage evidence: no policy could
    // score it, so the comparison is not complete.
    let baselines = report.baselines.unwrap();
    assert_eq!(baselines.cases_without_evidence, 1);
    assert!(!baselines.complete);
}

#[test]
fn a_recorded_frame_queues_its_unjudged_cases_for_review() {
    use skillranker::evaluation::batch::execute_labeled_frame_evaluation;
    let record = |id: &str| {
        json!({"schema_version": 1,
               "key": {"frame_id": "f", "family_id": format!("fam-{id}"), "case_id": id,
                       "replicate": 0, "policy_id": "p"},
               "split": "holdout", "prompt_summary": "request", "decision": "ranked",
               "suggested_skills": ["s_alpha"]})
        .to_string()
            + "\n"
    };
    let report = execute_labeled_frame_evaluation(
        Cursor::new((record("judged") + &record("unjudged")).into_bytes()),
        live_labels(&["judged"]),
        None,
        0,
    )
    .unwrap();
    let queue = report
        .review_queue
        .expect("the recorded path builds a queue");
    let queued: Vec<&str> = queue
        .entries
        .iter()
        .map(|entry| entry.key.case_id.as_str())
        .collect();
    assert_eq!(queued, ["unjudged"]);
    assert_eq!(queue.denominator_effect, "none");
}

#[test]
fn a_live_batch_reports_memory_and_projects_main_ranking_use() {
    use skillranker::evaluation::batch::LiveRankOutcome;
    let report = live_run(vec![live_case("a"), live_case("b")], 100, |_| {
        LiveRankOutcome {
            decision: "ranked".into(),
            suggested_skills: vec!["s_alpha".into()],
            requests: 2,
            http_attempts: 3,
            unknown_usage_attempts: 1,
            input_tokens: 200,
            output_tokens: 50,
            ..LiveRankOutcome::default()
        }
    });
    let usage = report
        .resource_usage
        .expect("a live batch reports resource use");
    if cfg!(target_os = "linux") {
        assert!(usage.peak_rss_bytes.is_some_and(|bytes| bytes > 0));
    }
    let projection = usage.projection.unwrap();
    assert_eq!(projection.basis_cases, 2);
    assert_eq!(projection.turns, 1_000);
    // Per case: 3 attempts, 200 in, 50 out, 1 unknown-usage attempt.
    assert_eq!(projection.http_attempts, 3_000.0);
    assert_eq!(projection.input_tokens, 200_000.0);
    assert_eq!(projection.output_tokens, 50_000.0);
    assert_eq!(projection.unknown_usage_attempts, 1_000.0);
    assert!(projection.caveat.contains("not included"));
}

#[test]
fn changed_context_arms_are_previewed_before_sends_and_refusals_are_never_failures() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, VariantKind, execute_live_frame_evaluation,
    };
    let mut case = live_case("history");
    case.context = json!({
        "current_request": {"event_id": "now", "text": "repair rust tests"},
        "events": [{"event_id": "earlier", "text": "test failed"}]
    });
    let run = |refuse_ablation: bool| {
        let previews = std::cell::RefCell::new(Vec::new());
        let sent = std::cell::Cell::new(0);
        let report = execute_live_frame_evaluation(
            vec![case.clone()],
            live_labels(&["history"]),
            None,
            &std::collections::BTreeSet::from(["s_alpha".into()]),
            LiveBatchLimits {
                max_requests: 100,
                max_runtime_ms: 60_000,
                attempts_per_case: 4,
                fit_threshold: 0.3,
                gate_threshold: 0.3,
                robustness_variants: true,
                complete_stages: false,
            },
            &EntryClock::capture().unwrap(),
            0,
            |arm| {
                assert_eq!(sent.get(), 0);
                previews.borrow_mut().push(arm.context.clone());
                let text = arm.context["current_request"]["text"].as_str().unwrap();
                if text.contains("lighthouse")
                    || (refuse_ablation && arm.context["events"] == json!([]))
                {
                    return Err("refused".into());
                }
                Ok(Some(
                    json!({"wide_request_bytes": 50, "total_redactions": 1}),
                ))
            },
            |arm| {
                assert_eq!(previews.borrow().len(), 5);
                assert!(previews.borrow().contains(&arm.context));
                let text = arm.context["current_request"]["text"].as_str().unwrap();
                assert!(!text.contains("lighthouse"));
                assert!(!refuse_ablation || arm.context["events"] != json!([]));
                if text.contains("sr-decoy-skill") {
                    return LiveRankOutcome {
                        decision: "unavailable".into(),
                        preview_refused: true,
                        error_kind: Some("superseded".into()),
                        ..Default::default()
                    };
                }
                sent.set(sent.get() + 1);
                LiveRankOutcome {
                    decision: "ranked".into(),
                    suggested_skills: vec!["s_alpha".into()],
                    http_attempts: 2,
                    ..Default::default()
                }
            },
        )
        .unwrap();
        assert_eq!(sent.get(), if refuse_ablation { 2 } else { 3 });
        assert_eq!(report.accounting.http_attempts, 2 * sent.get());
        assert_eq!(report.completeness.cases_requested, 1);
        let frozen = report.disclosure_preflight.unwrap();
        assert_eq!(
            (frozen.ablations_checked, frozen.ablations_refused),
            (1, usize::from(refuse_ablation))
        );
        assert_eq!(
            (
                frozen.request_variants_checked,
                frozen.request_variants_refused
            ),
            (3, 1)
        );
        assert_eq!(frozen.total_redactions, if refuse_ablation { 3 } else { 4 });
        assert_eq!(
            frozen.previewed_wide_request_bytes,
            50 * frozen.total_redactions
        );
        let comparison = report.baselines.unwrap();
        let ablation = comparison.context_ablation.unwrap();
        assert_eq!(ablation.unknown_cases, usize::from(refuse_ablation));
        assert_eq!(ablation.preview_refused, usize::from(refuse_ablation));
        assert_eq!(ablation.cases, usize::from(!refuse_ablation));
        assert_eq!(ablation.arm_failures, 0);
        let scores = comparison.robustness.unwrap().variants;
        for score in scores {
            assert_eq!(score.failures, 0);
            let refused = score.kind == Some(VariantKind::LongDistraction);
            let changed = score.kind == Some(VariantKind::HostileInstruction);
            assert_eq!(score.preflight_refused, usize::from(refused));
            assert_eq!(score.preview_refused, usize::from(changed));
            assert_eq!(score.not_run, usize::from(refused || changed));
            assert_eq!(score.cases, usize::from(!refused && !changed));
            if refused || changed {
                assert_eq!(score.admitted_coverage.unknown, 0);
            }
        }
        frozen.receipts_digest
    };
    assert_ne!(run(true), run(false));
}

#[test]
fn wire_arms_keep_refused_failed_and_unsent_cases_distinct() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, VariantKind,
        execute_live_frame_evaluation_with_roster_variants,
    };
    use skillranker::pipeline::{StageEvidence, WideEvidence};
    use std::collections::{BTreeMap, BTreeSet};
    for (mode, cap, expected_attempts, order_run, handles_run) in [
        ("success", 16, 12, true, true),
        ("refused", 16, 10, false, true),
        ("failed", 16, 14, true, true),
        ("unsent", 12, 10, true, false),
    ] {
        let mut case = live_case("wire");
        case.context = json!({"current_request": {"text": "repair rust tests"}, "events": []});
        let checked = std::cell::RefCell::new(Vec::new());
        let calls = std::cell::RefCell::new(Vec::new());
        let report = execute_live_frame_evaluation_with_roster_variants(
            vec![case.clone()],
            live_labels(&["wire"]),
            None,
            &BTreeSet::from(["s_alpha".into(), "s_beta".into()]),
            &BTreeMap::new(),
            LiveBatchLimits {
                max_requests: cap,
                max_runtime_ms: 60_000,
                attempts_per_case: 4,
                fit_threshold: 0.3,
                gate_threshold: 0.3,
                robustness_variants: true,
                complete_stages: false,
            },
            &EntryClock::capture().unwrap(),
            0,
            |preview, kind| {
                assert_eq!(preview.key, case.key);
                assert_eq!(preview.split, case.split);
                // Wire variants retain the original context. The three
                // text variants get independent previews on the same key.
                if kind.is_some() || checked.borrow().is_empty() {
                    assert_eq!(preview.context, case.context);
                } else {
                    assert_ne!(preview.context, case.context);
                }
                checked.borrow_mut().push(kind);
                if mode == "refused" && kind == Some(VariantKind::OptionOrder) {
                    Err("superseded".into())
                } else {
                    Ok(Some(
                        json!({"disclosed_bytes": 10, "wide_request_bytes": 20}),
                    ))
                }
            },
            |arm, kind| {
                assert_eq!(
                    checked.borrow().len(),
                    6,
                    "every preview precedes every send"
                );
                assert_eq!(arm.key, case.key);
                assert_eq!(arm.split, case.split);
                if kind.is_some() {
                    assert_eq!(arm.context, case.context);
                }
                calls.borrow_mut().push(kind);
                if mode == "failed" && kind == Some(VariantKind::OptionOrder) {
                    return LiveRankOutcome {
                        decision: "unavailable".into(),
                        requests: 1,
                        http_attempts: 1,
                        attempts_unknown: true,
                        error_kind: Some("timeout".into()),
                        ..Default::default()
                    };
                }
                let suggested = match kind {
                    Some(VariantKind::OptionOrder) => vec!["s_beta".into()],
                    Some(VariantKind::OptionHandleRenaming) => vec![],
                    _ => vec!["s_alpha".into()],
                };
                LiveRankOutcome {
                    decision: if suggested.is_empty() {
                        "abstain"
                    } else {
                        "ranked"
                    }
                    .into(),
                    suggested_skills: suggested,
                    requests: 2,
                    http_attempts: 2,
                    evidence: Some(StageEvidence {
                        admitted: vec!["s_alpha".into(), "s_beta".into()],
                        wide: Some(WideEvidence {
                            intrinsic_shortlist: vec!["s_alpha".into(), "s_beta".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            },
        )
        .unwrap();
        assert_eq!(
            *checked.borrow(),
            vec![
                None,
                Some(VariantKind::OptionOrder),
                Some(VariantKind::OptionHandleRenaming),
                None,
                None,
                None,
            ]
        );
        assert_eq!(
            calls.borrow().contains(&Some(VariantKind::OptionOrder)),
            order_run
        );
        assert_eq!(
            calls
                .borrow()
                .contains(&Some(VariantKind::OptionHandleRenaming)),
            handles_run
        );
        assert_eq!(report.accounting.http_attempts, expected_attempts);
        assert_eq!(
            report.accounting.unknown_usage_attempts,
            if mode == "failed" { 4 } else { 0 }
        );
        assert_eq!(
            report.accounting.requests,
            if mode == "failed" {
                11
            } else {
                expected_attempts
            }
        );
        assert_eq!(report.completeness.cases_requested, 1);
        assert_eq!(report.completeness.cases_completed, 1);
        assert_eq!(report.loss_summary.attempted_cases, 1);
        assert_eq!(report.loss_summary.total_loss, 0);
        assert_eq!(report.metrics.as_ref().unwrap().judged_cases, 1);
        assert_eq!(report.gate_status, GateStatus::NotEstablished);
        let preflight = report.disclosure_preflight.unwrap();
        assert_eq!(preflight.wire_variants_checked, 2);
        assert_eq!(
            preflight.wire_variants_refused,
            usize::from(mode == "refused")
        );
        let robustness = report.baselines.unwrap().robustness.unwrap();
        let order = robustness
            .variants
            .iter()
            .find(|score| score.kind == Some(VariantKind::OptionOrder))
            .unwrap();
        assert_eq!(order.failures, usize::from(mode == "failed"));
        assert_eq!(order.preflight_refused, usize::from(mode == "refused"));
        assert_eq!(order.not_run, usize::from(mode == "refused"));
        assert_eq!(
            order.cases,
            usize::from(mode != "refused" && mode != "failed")
        );
        assert_eq!(
            order.intrinsic_shortlist_coverage.unknown,
            usize::from(mode == "failed")
        );
        let handles = robustness
            .variants
            .iter()
            .find(|score| score.kind == Some(VariantKind::OptionHandleRenaming))
            .unwrap();
        assert_eq!(handles.not_run, usize::from(mode == "unsent"));
        assert_eq!(handles.failures, 0);
        assert_eq!(handles.cases, usize::from(handles_run));
        assert_eq!(handles.hit_lost, usize::from(handles_run));
        assert_eq!(
            handles.intrinsic_shortlist_coverage.cases,
            usize::from(handles_run)
        );
        assert_eq!(handles.intrinsic_shortlist_coverage.lost, 0);
    }
}

#[test]
fn roster_arms_preview_separately_and_keep_failures_budget_and_family_identity() {
    use skillranker::evaluation::batch::{
        LiveBatchLimits, LiveRankOutcome, VariantKind,
        execute_live_frame_evaluation_with_roster_variants,
    };
    use std::collections::{BTreeMap, BTreeSet};
    let mut case = live_case("a");
    case.context = json!({"current_request": {"text": "repair the rust tests"}, "events": []});
    let base = BTreeSet::from(["s_alpha".to_owned()]);
    let rosters = BTreeMap::from([
        (
            VariantKind::DecoyRoster,
            BTreeSet::from(["s_alpha".to_owned(), "s_decoy".to_owned()]),
        ),
        (
            VariantKind::LookalikeRoster,
            BTreeSet::from(["s_alpha".to_owned(), "s_lookalike".to_owned()]),
        ),
    ]);
    let checked = std::cell::RefCell::new(Vec::new());
    let calls = std::cell::RefCell::new(Vec::new());
    let report = execute_live_frame_evaluation_with_roster_variants(
        vec![case.clone()],
        live_labels(&["a"]),
        None,
        &base,
        &rosters,
        LiveBatchLimits {
            max_requests: 100,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: true,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        0,
        |preview, kind| {
            assert_eq!(preview.key, case.key);
            assert_eq!(preview.split, case.split);
            checked.borrow_mut().push(kind);
            if kind == Some(VariantKind::LookalikeRoster) {
                Err("superseded".into())
            } else {
                Ok(Some(
                    json!({"disclosed_bytes": 20, "wide_request_bytes": 30}),
                ))
            }
        },
        |arm, kind| {
            assert_eq!(checked.borrow().len(), 8, "all previews precede every send");
            assert_eq!(arm.key, case.key);
            assert_eq!(arm.split, case.split);
            calls.borrow_mut().push(kind);
            if kind == Some(VariantKind::DecoyRoster) {
                LiveRankOutcome {
                    decision: "unavailable".into(),
                    requests: 1,
                    http_attempts: 1,
                    attempts_unknown: true,
                    error_kind: Some("timeout".into()),
                    ..LiveRankOutcome::default()
                }
            } else {
                LiveRankOutcome {
                    decision: "ranked".into(),
                    suggested_skills: vec!["s_alpha".into()],
                    requests: 2,
                    http_attempts: 2,
                    ..LiveRankOutcome::default()
                }
            }
        },
    )
    .unwrap();
    assert_eq!(
        *checked.borrow(),
        vec![
            None,
            Some(VariantKind::DecoyRoster),
            Some(VariantKind::LookalikeRoster),
            Some(VariantKind::OptionOrder),
            Some(VariantKind::OptionHandleRenaming),
            None,
            None,
            None,
        ]
    );
    assert_eq!(calls.borrow().len(), 7);
    assert!(!calls.borrow().contains(&Some(VariantKind::LookalikeRoster)));
    assert_eq!(report.completeness.cases_requested, 1);
    assert_eq!(report.metrics.as_ref().unwrap().judged_cases, 1);
    assert_eq!(report.accounting.http_attempts, 16);
    assert_eq!(report.accounting.requests, 13);
    assert_eq!(report.accounting.unknown_usage_attempts, 4);
    let preview = report.disclosure_preflight.unwrap();
    assert_eq!(preview.cases_checked, 1);
    assert_eq!(preview.roster_variants_checked, 2);
    assert_eq!(preview.roster_variants_refused, 1);
    assert_eq!(preview.wire_variants_checked, 2);
    assert_eq!(preview.wire_variants_refused, 0);
    assert_eq!(preview.request_variants_checked, 3);
    assert_eq!(preview.disclosed_bytes, 140);
    assert_eq!(preview.previewed_wide_request_bytes, 210);
    let scores = report.baselines.unwrap().robustness.unwrap().variants;
    assert_eq!(scores[0].failures, 1);
    assert_eq!(scores[0].admitted_coverage.unknown, 1);
    assert_eq!(scores[1].preflight_refused, 1);
    assert_eq!(scores[1].not_run, 1);
    assert_eq!(scores[1].admitted_coverage.unknown, 0);
}
