//! Extra benchmark measurements cannot bypass the production gate or hide
//! missing evidence, failed measurements, or their additional provider cost.

use serde_json::json;
use skillranker::evaluation::batch::{
    CaseExecutionStatus, EvaluationBatchReport, LiveBatchLimits, LiveEvaluationCase,
    LiveRankOutcome, execute_live_frame_evaluation,
};
use skillranker::evaluation::{CaseKey, EvaluationSplit};
use skillranker::output::{GateStatus, RunStatus};
use skillranker::pipeline::{RerankEvidence, StageEvidence, WideEvidence};
use skillranker::runtime::EntryClock;
use std::collections::BTreeSet;
use std::io::Cursor;

fn case(id: &str) -> LiveEvaluationCase {
    LiveEvaluationCase {
        schema_version: 1,
        key: CaseKey::new("frame", format!("family-{id}"), id, 0, "baseline"),
        split: EvaluationSplit::Holdout,
        context: json!({"current_request": {"text": "Inspect the failing parser"}, "events": []}),
        near_miss: Some(false),
    }
}

fn run(
    ids: &[&str],
    complete_stages: bool,
    max_requests: usize,
    rank: impl FnMut(&LiveEvaluationCase) -> LiveRankOutcome,
) -> EvaluationBatchReport {
    let labels = ids
        .iter()
        .map(|id| {
            let no_match = *id == "low-no-match";
            format!(
                "{}\n",
                json!({
                    "schema_version": 1, "case_id": id, "revision": 1,
                    "acceptable_skills": if no_match { vec![] } else { vec!["target"] },
                    "no_skill_needed": no_match, "adjudicator": "independent-reviewer",
                    "created_at_unix_ms": 1
                })
            )
        })
        .collect::<String>();
    execute_live_frame_evaluation(
        ids.iter().map(|id| case(id)).collect(),
        Cursor::new(labels),
        None,
        &BTreeSet::from(["target".into()]),
        LiveBatchLimits {
            max_requests,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages,
        },
        &EntryClock::capture().unwrap(),
        1,
        |_| Ok(None),
        rank,
    )
    .unwrap()
}

fn outcome(low_need: bool, complete_stages: bool) -> LiveRankOutcome {
    let measured = !low_need || complete_stages;
    let supplemental = low_need && complete_stages;
    LiveRankOutcome {
        decision: if low_need { "abstain" } else { "ranked" }.into(),
        suggested_skills: if low_need {
            Vec::new()
        } else {
            vec!["target".into()]
        },
        requests: if measured { 2 } else { 1 },
        http_attempts: if measured { 2 } else { 1 },
        input_tokens: if measured { 200 } else { 100 },
        output_tokens: if measured { 20 } else { 10 },
        elapsed_ms: if supplemental { 100 } else { 13 },
        evidence: Some(StageEvidence {
            complete_stages,
            measurement_elapsed_ms: if supplemental { 87 } else { 0 },
            admitted: vec!["target".into()],
            lexical: Some(vec!["target".into()]),
            lexical_elapsed_ms: 3,
            wide: Some(WideEvidence {
                needs_skill: if low_need { 0.1 } else { 0.8 },
                none_probability: 0.1,
                low_need,
                shortlist: if low_need {
                    Vec::new()
                } else {
                    vec![("target".into(), 0.9)]
                },
                intrinsic_shortlist: vec!["target".into()],
            }),
            rerank: measured.then_some(RerankEvidence {
                none_probability: 0.1,
                candidates: vec![("target".into(), 0.9, 0.95)],
            }),
            ..StageEvidence::default()
        }),
        ..LiveRankOutcome::default()
    }
}

fn failed_measurement(kind: &str) -> LiveRankOutcome {
    let mut result = outcome(true, true);
    result.input_tokens = 100;
    result.output_tokens = 10;
    result.unknown_usage_attempts = 1;
    let stages = result.evidence.as_mut().unwrap();
    stages.rerank = None;
    stages.measurement_error = Some(kind.into());
    result
}

#[test]
fn measured_low_gate_fits_leave_production_and_gated_baseline_scores_unchanged() {
    let ids = ["low-positive", "high-positive", "low-no-match"];
    let normal = run(&ids, false, 24, |case| {
        outcome(case.key.case_id.starts_with("low"), false)
    });
    let measured = run(&ids, true, 24, |case| {
        outcome(case.key.case_id.starts_with("low"), true)
    });
    assert_eq!(normal.metrics, measured.metrics);
    assert_eq!(normal.loss_summary, measured.loss_summary);
    let original = normal.baselines.as_ref().unwrap();
    let complete = measured.baselines.as_ref().unwrap();
    assert_eq!(original.policies, complete.policies);
    assert_eq!(original.coverage, complete.coverage);
    for name in ["choice-only", "fit-only", "cookbook-approx", "blend"] {
        let policy = complete
            .policies
            .iter()
            .find(|policy| policy.policy == name)
            .unwrap();
        assert_eq!(policy.positive_suggestion_rate.rate, Some(0.5), "{name}");
        assert_eq!(policy.needless_suggestion_rate.rate, Some(0.0), "{name}");
        assert_eq!(policy.false_abstention_rate.rate, Some(0.5), "{name}");
    }
    assert_eq!(original.fit_calibration.as_ref().unwrap().pairs, 1);
    let fits = complete.fit_calibration.as_ref().unwrap();
    assert_eq!(fits.pairs, 3);
    // The high fit on the no-match case is observed, even though production
    // correctly abstains. It must not disappear from the calibration pairs.
    assert!((fits.brier - 0.3025).abs() < 1e-12);
    assert_eq!(normal.accounting.http_attempts, 4);
    assert_eq!(measured.accounting.http_attempts, 6);
    assert_eq!(measured.accounting.input_tokens, 600);
    assert_eq!(original.latency_ms, complete.latency_ms);
    assert_eq!(complete.latency_ms.as_ref().unwrap().p50, 10);
    assert!(normal.stage_measurement.is_none());
    assert!(normal.resource_usage.as_ref().unwrap().projection.is_some());
    assert!(
        measured
            .resource_usage
            .as_ref()
            .unwrap()
            .projection
            .is_none()
    );
    let receipt = measured.stage_measurement.as_ref().unwrap();
    assert!(receipt.complete_stages_requested);
    assert!(receipt.complete);
    assert_eq!(receipt.cases_requested, 3);
    assert_eq!(receipt.cases_completed, 3);
    assert_eq!(receipt.unknown_cases, 0);
    assert_eq!(receipt.wide_completed, 3);
    assert_eq!(receipt.rerank_completed, 3);
    assert_eq!(receipt.low_gate_cases, 2);
    assert_eq!(receipt.low_gate_rerank_completed, 2);
    assert_eq!(receipt.low_gate_rerank_missing, 0);
    assert_eq!(measured.completeness.stages_required, 6);
    assert_eq!(measured.completeness.stages_completed, 6);
    assert_eq!(measured.run_status, RunStatus::Complete);
    assert_eq!(measured.gate_status, GateStatus::NotEstablished);
    measured.to_document().unwrap();
}

#[test]
fn a_failed_supplemental_measurement_is_partial_evidence_not_a_failed_gate_decision() {
    let report = run(&["low-positive"], true, 4, |_| {
        failed_measurement("network-failure")
    });
    assert_eq!(report.run_status, RunStatus::Partial);
    assert_eq!(report.gate_status, GateStatus::NotEstablished);
    assert_eq!(report.loss_summary.total_loss, 1);
    assert_eq!(report.loss_summary.operational_failures, 0);
    let metrics = report.metrics.as_ref().unwrap();
    assert_eq!(metrics.false_abstention_rate, Some(1.0));
    assert_eq!(metrics.operational_failures, 0);
    assert_eq!(report.completeness.cases_completed, 1);
    assert_eq!(report.completeness.stages_required, 2);
    assert_eq!(report.completeness.stages_completed, 1);
    let receipt = report.stage_measurement.as_ref().unwrap();
    assert!(!receipt.complete);
    assert_eq!(receipt.unknown_cases, 1);
    assert_eq!(receipt.low_gate_rerank_missing, 1);
    assert_eq!(receipt.failures.get("network-failure"), Some(&1));
    assert_eq!(report.accounting.http_attempts, 2);
    assert_eq!(report.accounting.unknown_usage_attempts, 1);
    assert_eq!(report.accounting.input_tokens, 100);
    assert_eq!(report.accounting.output_tokens, 10);
    assert!(report.baselines.as_ref().unwrap().fit_calibration.is_none());
    report.to_document().unwrap();
}

#[test]
fn fatal_measurement_errors_stop_later_attempts_without_relabeling_the_abstention() {
    let mut calls = 0;
    let report = run(&["low-positive", "later"], true, 8, |_| {
        calls += 1;
        failed_measurement("authentication")
    });
    assert_eq!(calls, 1);
    assert_eq!(report.accounting.http_attempts, 2);
    assert_eq!(report.run_status, RunStatus::Partial);
    assert_eq!(report.loss_summary.unfinished_cases, 1);
    assert_eq!(report.loss_summary.operational_failures, 0);
    assert_eq!(report.loss_summary.total_loss, 1);
    assert_eq!(report.error.as_ref().unwrap().kind, "authentication");
    let receipt = report.stage_measurement.as_ref().unwrap();
    assert_eq!(receipt.cases_requested, 2);
    assert_eq!(receipt.unknown_cases, 2);
    assert_eq!(receipt.low_gate_cases, 1);
    assert_eq!(receipt.failures.get("authentication"), Some(&1));
    report.to_document().unwrap();
}

#[test]
fn fatal_errors_in_either_outcome_stop_scheduling_even_when_the_other_error_is_nonfatal() {
    for fatal in ["authentication", "credential-absent", "network-denied"] {
        for fatal_is_primary in [false, true] {
            let (primary, measurement) = if fatal_is_primary {
                (fatal, "timeout")
            } else {
                ("timeout", fatal)
            };
            let mut calls = 0;
            let report = run(&["low-positive", "later"], true, 8, |_| {
                calls += 1;
                let mut result = failed_measurement(measurement);
                result.decision = "unavailable".into();
                result.error_kind = Some(primary.into());
                result
            });
            assert_eq!(calls, 1, "{primary} plus {measurement}");
            assert_eq!(report.error.as_ref().unwrap().kind, fatal);
            assert_eq!(report.accounting.http_attempts, 2);
            assert_eq!(report.accounting.unknown_usage_attempts, 1);
            assert_eq!(report.loss_summary.unfinished_cases, 1);
            // Scheduling inspects both errors, but does not turn the observed
            // primary failure back into a successful gate abstention.
            assert_eq!(report.loss_summary.operational_failures, 1);
            assert_eq!(report.loss_summary.total_loss, 2);
            assert_eq!(report.metrics.as_ref().unwrap().operational_failures, 1);
            assert!(matches!(
                report.cases[0].status,
                CaseExecutionStatus::OperationalFailure { loss: Some(2), .. }
            ));
            assert_eq!(
                report
                    .stage_measurement
                    .as_ref()
                    .unwrap()
                    .failures
                    .get(measurement),
                Some(&1)
            );
            report.to_document().unwrap();
        }
    }
}

#[test]
fn unstarted_measurements_stay_unknown_and_proved_local_decisions_need_no_stages() {
    let mut calls = 0;
    let unstarted = run(&["low-positive"], true, 3, |_| {
        calls += 1;
        outcome(true, true)
    });
    assert_eq!(calls, 0);
    assert_eq!(unstarted.run_status, RunStatus::Partial);
    let receipt = unstarted.stage_measurement.as_ref().unwrap();
    assert!(receipt.complete_stages_requested);
    assert_eq!(receipt.cases_requested, 1);
    assert_eq!(receipt.unknown_cases, 1);
    assert_eq!(receipt.wide_completed, 0);
    assert_eq!(receipt.low_gate_cases, 0);
    assert_eq!(unstarted.completeness.stages_required, 2);
    assert_eq!(unstarted.completeness.stages_completed, 0);

    let local = run(&["low-no-match"], true, 4, |_| LiveRankOutcome {
        decision: "abstain".into(),
        evidence: Some(StageEvidence {
            complete_stages: true,
            ..StageEvidence::default()
        }),
        ..LiveRankOutcome::default()
    });
    let receipt = local.stage_measurement.as_ref().unwrap();
    assert!(receipt.complete);
    assert_eq!(receipt.cases_completed, 1);
    assert_eq!(receipt.local_cases, 1);
    assert_eq!(receipt.unknown_cases, 0);
    assert_eq!(local.accounting.http_attempts, 0);
    assert_eq!(local.completeness.stages_required, 0);
    assert_eq!(local.completeness.stages_completed, 0);
    assert_eq!(local.run_status, RunStatus::Complete);
    local.to_document().unwrap();
}
