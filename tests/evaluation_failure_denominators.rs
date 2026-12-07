//! Ranking failures remain in independently judged evaluation cohorts. The
//! summary, live baseline comparison, and CLI must report the same denominator.

mod support;

use serde::Serialize;
use serde_json::{Value, json};
use skillranker::evaluation::batch::{
    CaseExecutionStatus, EvaluationBatchReport, FrameSampling, LiveBatchLimits, LiveEvaluationCase,
    LiveRankOutcome, execute_labeled_frame_evaluation, execute_live_frame_evaluation,
};
use skillranker::evaluation::{
    CaseKey, EvaluationCaseRecord, EvaluationSplit, JudgedLabel, RelevanceClass, compute_metrics,
    join_evaluation_frame,
};
use skillranker::pipeline::{RerankEvidence, StageEvidence, WideEvidence};
use skillranker::runtime::EntryClock;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::process::Command;

fn case(id: &str, decision: &str, suggested: &[&str]) -> EvaluationCaseRecord {
    EvaluationCaseRecord {
        schema_version: 1,
        key: CaseKey::new("frame", format!("family-{id}"), id, 0, "baseline"),
        split: EvaluationSplit::Holdout,
        prompt_summary: Some("Inspect an independently judged request".into()),
        roster_skills: vec!["target".into(), "other".into()],
        decision: decision.into(),
        suggested_skills: suggested.iter().map(|id| (*id).into()).collect(),
        fits: BTreeMap::new(),
        gate_score: None,
        relevance_abstention: decision == "abstain",
        operational_failure: decision == "unavailable",
    }
}

fn label(id: &str, acceptable: &[&str]) -> JudgedLabel {
    JudgedLabel {
        schema_version: 1,
        case_id: id.into(),
        revision: 1,
        acceptable_skills: acceptable.iter().map(|id| (*id).into()).collect(),
        explicit_directive: None,
        no_skill_needed: acceptable.is_empty(),
        constraints: Vec::new(),
        adjudicator: "independent-reviewer".into(),
        created_at_unix_ms: 1,
        notes: None,
    }
}

fn jsonl<T: Serialize>(records: &[T]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn report(cases: &[EvaluationCaseRecord], labels: &[JudgedLabel]) -> EvaluationBatchReport {
    execute_labeled_frame_evaluation(
        Cursor::new(jsonl(cases)),
        Cursor::new(jsonl(labels)),
        None,
        1,
    )
    .unwrap()
}

#[test]
fn positive_failures_are_misses_without_becoming_abstentions_or_emissions() {
    let cases = [
        case("hit", "ranked", &["target"]),
        case("quiet", "abstain", &[]),
        case("wrong", "ranked", &["other"]),
        case("failed", "unavailable", &[]),
    ];
    let labels: Vec<_> = cases
        .iter()
        .map(|case| label(&case.key.case_id, &["target"]))
        .collect();
    let report = report(&cases, &labels);
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics.advisory_cases, 4);
    assert_eq!(metrics.positive_advisory_cases, 4);
    assert_eq!(metrics.no_match_advisory_cases, 0);
    assert_eq!(metrics.operational_failures, 1);
    assert_eq!(metrics.positive_suggestion_rate, Some(0.25));
    assert_eq!(metrics.candidate_coverage_rate, Some(0.25));
    assert_eq!(metrics.false_abstention_rate, Some(0.25));
    assert_eq!(metrics.top1_precision, Some(0.5));
    assert_eq!(report.loss_summary.attempted_cases, 4);
    assert_eq!(report.loss_summary.total_loss, 5);

    // Ordinary success/abstention behavior uses the same judged denominator.
    let (resolved, _) = join_evaluation_frame(&cases[..3], &labels[..3]).unwrap();
    let successful = compute_metrics(&resolved);
    assert_eq!(successful.positive_advisory_cases, 3);
    assert_eq!(successful.positive_suggestion_rate, Some(1.0 / 3.0));
    assert_eq!(successful.false_abstention_rate, Some(1.0 / 3.0));
    assert_eq!(successful.top1_precision, Some(0.5));
}

#[test]
fn unavailable_decisions_keep_failure_loss_without_a_redundant_flag() {
    let mut unavailable = serde_json::to_value(case("missing", "unavailable", &[])).unwrap();
    unavailable
        .as_object_mut()
        .unwrap()
        .remove("operational_failure");
    let mut stale = case("stale", "unavailable", &["target"]);
    stale.operational_failure = false;
    let records = [unavailable, serde_json::to_value(stale).unwrap()];
    let labels = [label("missing", &[]), label("stale", &["target"])];
    let report = execute_labeled_frame_evaluation(
        Cursor::new(jsonl(&records)),
        Cursor::new(jsonl(&labels)),
        None,
        1,
    )
    .unwrap();
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics.operational_failures, 2);
    assert_eq!(metrics.positive_suggestion_rate, Some(0.0));
    assert_eq!(metrics.top1_precision, None);
    assert_eq!(report.loss_summary.operational_failures, 2);
    assert_eq!(report.loss_summary.total_loss, 4);
}

#[test]
fn no_match_failures_remain_in_the_no_match_cohort() {
    let cases = [
        case("needless", "ranked", &["target"]),
        case("quiet", "abstain", &[]),
        case("failed-a", "unavailable", &[]),
        case("failed-b", "unavailable", &[]),
    ];
    let labels: Vec<_> = cases
        .iter()
        .map(|case| label(&case.key.case_id, &[]))
        .collect();
    let report = report(&cases, &labels);
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics.advisory_cases, 4);
    assert_eq!(metrics.no_match_advisory_cases, 4);
    assert_eq!(metrics.positive_advisory_cases, 0);
    assert_eq!(metrics.operational_failures, 2);
    assert_eq!(metrics.needless_suggestion_rate, Some(0.25));
    assert_eq!(metrics.top1_precision, Some(0.0));
    assert_eq!(metrics.positive_suggestion_rate, None);
    assert_eq!(metrics.false_abstention_rate, None);
    assert_eq!(report.loss_summary.total_loss, 6);
}

#[test]
fn explicit_and_unjudged_failures_do_not_invent_advisory_membership() {
    let cases = [
        case("explicit-hit", "explicit", &["target"]),
        case("explicit-failure", "unavailable", &[]),
        case("unknown-failure", "unavailable", &[]),
        case("unknown-hit", "ranked", &["target"]),
        case("advisory-hit", "ranked", &["target"]),
    ];
    let mut labels = vec![
        label("explicit-hit", &["target"]),
        label("explicit-failure", &["target"]),
        label("advisory-hit", &["target"]),
    ];
    for label in &mut labels[..2] {
        label.explicit_directive = Some("target".into());
    }
    let (resolved, _) = join_evaluation_frame(&cases, &labels).unwrap();
    assert_eq!(
        resolved[1].relevance_class,
        RelevanceClass::OperationalFailure
    );
    let metrics = compute_metrics(&resolved);
    assert_eq!(metrics.total_cases, 5);
    assert_eq!(metrics.judged_cases, 3);
    assert_eq!(metrics.unjudged_cases, 2);
    assert_eq!(metrics.operational_failures, 2);
    assert_eq!(metrics.explicit_cases, 2);
    assert_eq!(metrics.advisory_cases, 1);
    assert_eq!(metrics.positive_advisory_cases, 1);
    assert_eq!(metrics.positive_suggestion_rate, Some(1.0));
    assert_eq!(metrics.top1_precision, Some(1.0));

    let mut report = execute_labeled_frame_evaluation(
        Cursor::new(jsonl(&cases)),
        Cursor::new(jsonl(&labels)),
        Some(FrameSampling {
            sample_size: cases.len(),
            seed: None,
        }),
        1,
    )
    .unwrap();
    assert_eq!(report.completeness.cases_completed, 3);
    assert_eq!(report.loss_summary.not_estimable_cases, 2);
    assert_eq!(report.loss_summary.operational_failures, 2);
    assert_eq!(report.loss_summary.attempted_cases, 1);
    assert_eq!(report.loss_summary.mean_loss, Some(0.0));
    for id in ["explicit-failure", "unknown-failure"] {
        let row = report.cases.iter().find(|row| row.case_id == id).unwrap();
        assert!(matches!(
            row.status,
            CaseExecutionStatus::OperationalFailure {
                loss: None,
                normalized_loss: None,
                ..
            }
        ));
    }
    let design = report.design_weighted_loss.as_ref().unwrap();
    assert_eq!(design.total_missing_labels, 4);
    assert_eq!((design.r_hat_lower, design.r_hat_upper), (0.0, 0.8));
    report.explain();
    let harmful = report
        .explanation
        .unwrap()
        .quantities
        .into_iter()
        .find(|card| card.name == "harmful_outcome_rate_observed")
        .unwrap();
    assert_eq!(harmful.substituted, "0 / 1");
}

#[test]
fn partial_scoring_of_a_random_draw_does_not_bound_the_harmful_outcome_rate() {
    let cases: Vec<_> = (0..6)
        .map(|i| case(&format!("case-{i}"), "ranked", &["target"]))
        .collect();
    // Any five-family draw contains both judged and unjudged outcomes.
    let labels: Vec<_> = cases[..3]
        .iter()
        .map(|case| label(&case.key.case_id, &["target"]))
        .collect();
    let mut report = execute_labeled_frame_evaluation(
        Cursor::new(jsonl(&cases)),
        Cursor::new(jsonl(&labels)),
        Some(FrameSampling {
            sample_size: 5,
            seed: None,
        }),
        1,
    )
    .unwrap();
    report.explain();
    let harmful = report
        .explanation
        .unwrap()
        .quantities
        .into_iter()
        .find(|card| card.name.starts_with("harmful_outcome_rate"))
        .unwrap();
    assert_eq!(harmful.name, "harmful_outcome_rate_observed");
    assert_eq!(harmful.value, Some(0.0));
}

#[test]
fn a_fully_unavailable_positive_cohort_has_zero_success_and_no_precision_claim() {
    let report = report(
        &[case("failed", "unavailable", &[])],
        &[label("failed", &["target"])],
    );
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics.positive_advisory_cases, 1);
    assert_eq!(metrics.positive_suggestion_rate, Some(0.0));
    assert_eq!(metrics.false_abstention_rate, Some(0.0));
    assert_eq!(metrics.top1_precision, None);
    assert_eq!(report.loss_summary.total_loss, 2);
}

#[test]
fn live_summary_agrees_with_its_blend_baseline_when_nine_of_ten_cases_fail() {
    let cases: Vec<_> = (0..10)
        .map(|index| {
            let id = format!("case-{index}");
            LiveEvaluationCase {
                schema_version: 1,
                key: CaseKey::new("frame", format!("family-{index}"), &id, 0, "baseline"),
                split: EvaluationSplit::Holdout,
                context: json!({"request": id}),
                near_miss: None,
            }
        })
        .collect();
    let labels: Vec<_> = cases
        .iter()
        .map(|case| label(&case.key.case_id, &["target"]))
        .collect();
    let answered = StageEvidence {
        admitted: vec!["target".into()],
        lexical: Some(vec!["target".into()]),
        wide: Some(WideEvidence {
            needs_skill: 0.9,
            none_probability: 0.1,
            low_need: false,
            shortlist: vec![("target".into(), 0.9)],
            intrinsic_shortlist: vec!["target".into()],
        }),
        rerank: Some(RerankEvidence {
            none_probability: 0.1,
            candidates: vec![("target".into(), 0.9, 0.9)],
        }),
        ..StageEvidence::default()
    };
    let report = execute_live_frame_evaluation(
        cases,
        Cursor::new(jsonl(&labels)),
        None,
        &BTreeSet::from(["target".into()]),
        LiveBatchLimits {
            max_requests: 40,
            max_runtime_ms: 60_000,
            attempts_per_case: 4,
            fit_threshold: 0.3,
            gate_threshold: 0.3,
            robustness_variants: false,
            complete_stages: false,
        },
        &EntryClock::capture().unwrap(),
        1,
        |_| Ok(None),
        |case| {
            if case.key.case_id == "case-0" {
                LiveRankOutcome {
                    decision: "ranked".into(),
                    suggested_skills: vec!["target".into()],
                    http_attempts: 2,
                    evidence: Some(answered.clone()),
                    ..LiveRankOutcome::default()
                }
            } else {
                LiveRankOutcome {
                    decision: "unavailable".into(),
                    error_kind: Some("network-failure".into()),
                    http_attempts: 2,
                    ..LiveRankOutcome::default()
                }
            }
        },
    )
    .unwrap();
    let metrics = report.metrics.unwrap();
    let baselines = report.baselines.unwrap();
    let blend = baselines
        .policies
        .iter()
        .find(|policy| policy.policy == "blend")
        .unwrap();
    assert_eq!(metrics.positive_advisory_cases, 10);
    assert_eq!(metrics.operational_failures, 9);
    assert_eq!(metrics.positive_suggestion_rate, Some(0.1));
    assert_eq!(
        metrics.positive_suggestion_rate,
        blend.positive_suggestion_rate.rate
    );
    assert_eq!(
        metrics.positive_advisory_cases,
        blend.positive_suggestion_rate.denominator
    );
    assert_eq!(
        metrics.false_abstention_rate,
        blend.false_abstention_rate.rate
    );
    assert_eq!(metrics.top1_precision, blend.top1_precision.rate);
}

#[test]
fn eval_cli_keeps_provider_failures_in_its_public_metrics() {
    let root = support::private_store_dir("evaluation-failure-denominators");
    let cases = [
        case("hit", "ranked", &["target"]),
        case("failed", "unavailable", &[]),
    ];
    let labels = [label("hit", &["target"]), label("failed", &["target"])];
    let frame_path = root.join("frame.jsonl");
    let labels_path = root.join("labels.jsonl");
    std::fs::write(&frame_path, jsonl(&cases)).unwrap();
    std::fs::write(&labels_path, jsonl(&labels)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sr"))
        .env_clear()
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .current_dir(&root)
        .arg("eval")
        .arg("--dataset")
        .arg(&frame_path)
        .arg("--labels")
        .arg(&labels_path)
        .arg("--json")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["run_status"], "complete");
    assert_eq!(report["gate_status"], "not-established");
    assert_eq!(report["metrics"]["positive_advisory_cases"], 2);
    assert_eq!(report["metrics"]["positive_suggestion_rate"], 0.5);
    assert_eq!(report["metrics"]["false_abstention_rate"], 0.0);
    assert_eq!(report["metrics"]["top1_precision"], 1.0);
    assert_eq!(report["metrics"]["operational_failures"], 1);
    assert_eq!(report["loss_summary"]["total_loss"], 2);
}
