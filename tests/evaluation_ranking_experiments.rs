//! Opt-in ranking strategies compare fresh arms on a fixed, independently
//! judged cohort. These callbacks are synthetic; no provider is contacted.

use serde_json::{Value, json};
use skillranker::evaluation::EvaluationError;
use skillranker::evaluation::batch::{
    EvaluationBatchReport, LiveBatchLimits, LiveEvaluationCase, LiveRankOutcome, RankingExperiment,
    VariantKind, execute_live_frame_evaluation_with_ranking_experiment,
};
use skillranker::experiments::{DESCRIPTION_OVERLAY_SCHEMA, DescriptionOverlays};
use skillranker::identity::ContentHash;
use skillranker::pipeline::{PassageEvidence, RerankEvidence, StageEvidence, WideEvidence};
use skillranker::runtime::EntryClock;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

const EXPERIMENTS: [RankingExperiment; 2] = [
    RankingExperiment::MultiviewRetrieval,
    RankingExperiment::PassageExcerpts,
];

fn case(id: &str) -> LiveEvaluationCase {
    serde_json::from_value(json!({
        "schema_version": 1,
        "key": {"frame_id": "f", "family_id": format!("fam-{id}"), "case_id": id,
                "replicate": 0, "policy_id": "p"},
        "split": "holdout",
        "context": {"current_request": {"text": id}, "events": []}
    }))
    .unwrap()
}

fn labels(ids: &[&str]) -> Cursor<Vec<u8>> {
    Cursor::new(
        ids.iter()
            .filter(|id| **id != "unjudged")
            .map(|id| {
                let mut label = json!({
                    "schema_version": 1, "case_id": id, "revision": 1,
                    "acceptable_skills": if *id == "no-match" {
                        Vec::<&str>::new()
                    } else if *id == "off-roster" {
                        vec!["s_missing"]
                    } else {
                        vec!["s_alpha"]
                    },
                    "no_skill_needed": *id == "no-match",
                    "adjudicator": "independent-fixture-judge", "created_at_unix_ms": 1u64
                });
                if *id == "explicit" {
                    label["explicit_directive"] = json!("s_alpha");
                }
                label.to_string() + "\n"
            })
            .collect::<String>()
            .into_bytes(),
    )
}

fn limits(max_requests: usize) -> LiveBatchLimits {
    LiveBatchLimits {
        max_requests,
        max_runtime_ms: 10_000,
        attempts_per_case: 1,
        fit_threshold: 0.3,
        gate_threshold: 0.3,
        robustness_variants: false,
        complete_stages: false,
    }
}

fn answered() -> LiveRankOutcome {
    LiveRankOutcome {
        decision: "ranked".into(),
        suggested_skills: vec!["s_alpha".into()],
        requests: 1,
        http_attempts: 1,
        input_tokens: 100,
        output_tokens: 10,
        elapsed_ms: 20,
        ..LiveRankOutcome::default()
    }
}

fn failure(kind: &str) -> LiveRankOutcome {
    LiveRankOutcome {
        decision: "unavailable".into(),
        suggested_skills: Vec::new(),
        error_kind: Some(kind.into()),
        ..answered()
    }
}

fn run(
    experiment: Option<RankingExperiment>,
    ids: &[&str],
    limits: LiveBatchLimits,
    preflight: impl FnMut(&LiveEvaluationCase, Option<VariantKind>) -> Result<Option<Value>, String>,
    rank: impl FnMut(&LiveEvaluationCase, Option<VariantKind>) -> LiveRankOutcome,
) -> Result<EvaluationBatchReport, EvaluationError> {
    execute_live_frame_evaluation_with_ranking_experiment(
        ids.iter().map(|id| case(id)).collect(),
        labels(ids),
        None,
        &BTreeSet::from(["s_alpha".into(), "s_beta".into()]),
        &BTreeMap::new(),
        None,
        experiment,
        limits,
        &EntryClock::capture().unwrap(),
        0,
        preflight,
        rank,
    )
}

#[test]
fn fixed_cohort_retains_failed_baselines_and_needless_suggestions() {
    for experiment in EXPERIMENTS {
        let ids = ["base-failed", "no-match", "intervention-failed"];
        let previews = RefCell::new(Vec::new());
        let calls = RefCell::new(Vec::new());
        let report = run(
            Some(experiment),
            &ids,
            limits(6),
            |case, kind| {
                previews.borrow_mut().push((case.key.clone(), kind));
                Ok(Some(json!({
                    "wide_request_bytes": if kind.is_some() { 120 } else { 100 },
                    "disclosed_bytes": 80,
                    "total_truncated": if kind.is_some() { 2 } else { 1 }
                })))
            },
            |case, kind| {
                assert_eq!(
                    previews.borrow().len(),
                    6,
                    "preflight the complete batch first"
                );
                calls.borrow_mut().push((case.key.clone(), kind));
                if (case.key.case_id == "base-failed" && kind.is_none())
                    || (case.key.case_id == "intervention-failed" && kind.is_some())
                {
                    failure("timeout")
                } else if case.key.case_id == "no-match" && kind.is_none() {
                    LiveRankOutcome {
                        decision: "abstain".into(),
                        suggested_skills: Vec::new(),
                        ..answered()
                    }
                } else {
                    answered()
                }
            },
        )
        .unwrap();
        assert!(report.to_document().is_ok());
        assert!(!report.actionable);
        let comparison = report
            .baselines
            .as_ref()
            .unwrap()
            .ranking_experiment
            .as_ref()
            .unwrap();
        assert_eq!(comparison.experiment, experiment);
        assert_eq!(comparison.algorithm_version, experiment.version());
        assert_eq!(comparison.cohort_cases, 3);
        assert_eq!(comparison.paired_cases, 3);
        assert_eq!(comparison.unknown_cases, 0);
        assert!(comparison.complete);
        assert_eq!(comparison.baseline.operational_failures, 1);
        assert_eq!(comparison.intervention.operational_failures, 1);
        assert_eq!(comparison.baseline.mean_loss, Some(2.0 / 3.0));
        assert_eq!(comparison.intervention.mean_loss, Some(4.0 / 3.0));
        assert_eq!(comparison.mean_loss_delta, Some(2.0 / 3.0));
        assert_eq!(
            comparison.intervention.needless_suggestion_rate.successes,
            1
        );
        assert_eq!(
            comparison.intervention.needless_suggestion_rate.denominator,
            1
        );
        assert_eq!(comparison.baseline_accounting.http_attempts, 3);
        assert_eq!(comparison.intervention_accounting.http_attempts, 3);
        assert_eq!(report.accounting.http_attempts, 6);
        assert_eq!(comparison.disclosure.baseline.total_truncated, 3);
        assert_eq!(comparison.disclosure.intervention.total_truncated, 6);
        assert_eq!(comparison.disclosure.baseline.wide_request_bytes, 300);
        assert_eq!(comparison.disclosure.intervention.wide_request_bytes, 360);
        assert_eq!(comparison.cohort_digest.len(), 64);
        assert!(
            comparison
                .interpretation
                .contains("does not establish a promotion gate")
        );
        let calls = calls.borrow();
        assert!(calls[..3].iter().all(|(_, kind)| kind.is_none()));
        assert!(
            calls[3..]
                .iter()
                .all(|(_, kind)| *kind == Some(experiment.variant_kind()))
        );
    }
}

#[test]
fn shared_request_cap_keeps_unstarted_interventions_unknown() {
    for experiment in EXPERIMENTS {
        let calls = RefCell::new(Vec::new());
        let report = run(
            Some(experiment),
            &["first", "second"],
            limits(3),
            |_, _| Ok(None),
            |case, kind| {
                calls.borrow_mut().push((case.key.case_id.clone(), kind));
                answered()
            },
        )
        .unwrap();
        let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
        assert_eq!(calls.borrow().len(), 3);
        assert_eq!(report.accounting.http_attempts, 3);
        assert_eq!(comparison.cohort_cases, 2);
        assert_eq!(comparison.paired_cases, 1);
        assert_eq!(comparison.unknown_cases, 1);
        assert!(!comparison.complete);
        assert_eq!(comparison.baseline.mean_loss, Some(0.0));
        assert_eq!(comparison.intervention.mean_loss, None);
        assert_eq!(comparison.intervention.not_evaluated_cases, 1);
        assert_eq!(comparison.intervention.operational_failures, 0);
        assert_eq!(comparison.mean_loss_delta, None);
        assert_eq!(comparison.attempts_per_case, 1);
        assert_eq!(comparison.shared_max_requests, 3);
    }
}

#[test]
fn refused_intervention_preview_is_not_sent_or_charged_as_failure() {
    for experiment in EXPERIMENTS {
        let calls = RefCell::new(Vec::new());
        let report = run(
            Some(experiment),
            &["refused", "allowed"],
            limits(4),
            |case, kind| {
                if case.key.case_id == "refused" && kind.is_some() {
                    Err("redaction-failure".into())
                } else {
                    Ok(None)
                }
            },
            |case, kind| {
                calls.borrow_mut().push((case.key.case_id.clone(), kind));
                answered()
            },
        )
        .unwrap();
        let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
        let preflight = report.disclosure_preflight.unwrap();
        assert_eq!(preflight.ranking_experiment_checked, 2);
        assert_eq!(preflight.ranking_experiment_refused, 1);
        assert_eq!(preflight.description_overlay_checked, 0);
        assert_eq!(comparison.intervention_preflight_refused, 1);
        assert_eq!(comparison.disclosure.intervention.refused, 1);
        assert_eq!(comparison.paired_cases, 1);
        assert_eq!(comparison.unknown_cases, 1);
        assert_eq!(comparison.intervention.operational_failures, 0);
        assert_eq!(comparison.intervention.mean_loss, None);
        assert_eq!(comparison.mean_loss_delta, None);
        assert!(
            !calls
                .borrow()
                .contains(&("refused".into(), Some(experiment.variant_kind())))
        );
        assert_eq!(report.accounting.http_attempts, 3);
    }
}

#[test]
fn baseline_preflight_and_off_roster_refusals_do_not_shrink_the_declared_cohort() {
    let calls = RefCell::new(Vec::new());
    let report = run(
        Some(RankingExperiment::MultiviewRetrieval),
        &["baseline-refused", "off-roster", "allowed"],
        limits(6),
        |case, kind| {
            if case.key.case_id == "baseline-refused" && kind.is_none() {
                Err("unsupported-context".into())
            } else {
                Ok(None)
            }
        },
        |case, kind| {
            calls.borrow_mut().push((case.key.case_id.clone(), kind));
            answered()
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
    assert_eq!(comparison.cohort_cases, 3);
    assert_eq!(comparison.paired_cases, 1);
    assert_eq!(comparison.unknown_cases, 2);
    assert_eq!(comparison.baseline.not_evaluated_cases, 2);
    assert_eq!(comparison.intervention.not_evaluated_cases, 1);
    assert_eq!(comparison.baseline.mean_loss, None);
    assert_eq!(comparison.intervention.mean_loss, None);
    assert_eq!(comparison.mean_loss_delta, None);
    assert_eq!(calls.borrow().len(), 3);
    assert!(
        calls
            .borrow()
            .iter()
            .all(|(id, kind)| { id == "allowed" || (id == "baseline-refused" && kind.is_some()) })
    );
}

#[test]
fn an_intervention_can_run_after_the_baseline_preview_fails() {
    for experiment in EXPERIMENTS {
        let previews = RefCell::new(Vec::new());
        let report = run(
            Some(experiment),
            &["one"],
            limits(1),
            |_, kind| {
                previews.borrow_mut().push(kind);
                if kind.is_none() {
                    Err("retrieval-empty".into())
                } else {
                    Ok(Some(json!({"wide_request_bytes": 200})))
                }
            },
            |_, kind| {
                assert_eq!(kind, Some(experiment.variant_kind()));
                answered()
            },
        )
        .unwrap();
        let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
        assert_eq!(
            previews.borrow().as_slice(),
            &[None, Some(experiment.variant_kind())]
        );
        assert_eq!(comparison.cohort_cases, 1);
        assert_eq!(comparison.paired_cases, 0);
        assert_eq!(comparison.unknown_cases, 1);
        assert_eq!(comparison.baseline.not_evaluated_cases, 1);
        assert_eq!(comparison.baseline.operational_failures, 0);
        assert_eq!(comparison.intervention.evaluated_cases, 1);
        assert_eq!(comparison.intervention.mean_loss, Some(0.0));
        assert_eq!(comparison.mean_loss_delta, None);
        assert_eq!(comparison.disclosure.baseline.refused, 1);
        assert_eq!(comparison.disclosure.intervention.refused, 0);
        assert_eq!(comparison.baseline_accounting.http_attempts, 0);
        assert_eq!(comparison.intervention_accounting.http_attempts, 1);
        assert_eq!(report.accounting.http_attempts, 1);
    }
}

#[test]
fn fatal_baseline_failure_stops_later_arms_without_inventing_outcomes() {
    let calls = RefCell::new(0);
    let report = run(
        Some(RankingExperiment::PassageExcerpts),
        &["first", "second"],
        limits(4),
        |_, _| Ok(None),
        |_, _| {
            *calls.borrow_mut() += 1;
            failure("authentication")
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
    assert_eq!(*calls.borrow(), 1);
    assert_eq!(comparison.cohort_cases, 2);
    assert_eq!(comparison.paired_cases, 0);
    assert_eq!(comparison.unknown_cases, 2);
    assert_eq!(comparison.baseline.operational_failures, 1);
    assert_eq!(comparison.baseline.not_evaluated_cases, 1);
    assert_eq!(comparison.intervention.not_evaluated_cases, 2);
    assert_eq!(comparison.intervention.operational_failures, 0);
    assert_eq!(comparison.mean_loss_delta, None);
    assert_eq!(report.error.unwrap().kind, "authentication");
}

#[test]
fn a_changed_request_at_send_fence_is_an_unknown_arm() {
    let report = run(
        Some(RankingExperiment::PassageExcerpts),
        &["one"],
        limits(2),
        |_, _| Ok(None),
        |_, kind| {
            if kind.is_some() {
                LiveRankOutcome {
                    decision: "unavailable".into(),
                    error_kind: Some("superseded".into()),
                    preview_refused: true,
                    ..LiveRankOutcome::default()
                }
            } else {
                answered()
            }
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
    assert_eq!(comparison.paired_cases, 0);
    assert_eq!(comparison.unknown_cases, 1);
    assert_eq!(comparison.intervention_accounting.http_attempts, 0);
    assert_eq!(comparison.intervention.operational_failures, 0);
    assert_eq!(comparison.intervention.not_evaluated_cases, 1);
    assert_eq!(comparison.intervention.mean_loss, None);
    assert_eq!(comparison.mean_loss_delta, None);
    assert_eq!(report.accounting.http_attempts, 1);
}

#[test]
fn unknown_attempts_debit_the_same_worst_case_in_each_arm() {
    let report = run(
        Some(RankingExperiment::MultiviewRetrieval),
        &["one"],
        LiveBatchLimits {
            attempts_per_case: 4,
            ..limits(8)
        },
        |_, _| Ok(None),
        |_, _| LiveRankOutcome {
            decision: "unavailable".into(),
            error_kind: Some("timeout".into()),
            attempts_unknown: true,
            ..LiveRankOutcome::default()
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
    assert!(comparison.complete);
    assert_eq!(comparison.baseline_accounting.http_attempts, 4);
    assert_eq!(comparison.intervention_accounting.http_attempts, 4);
    assert_eq!(report.accounting.http_attempts, 8);
    assert_eq!(report.accounting.unknown_usage_attempts, 8);
    assert_eq!(comparison.baseline.mean_loss, Some(2.0));
    assert_eq!(comparison.intervention.mean_loss, Some(2.0));
    assert_eq!(comparison.mean_loss_delta, Some(0.0));
}

#[test]
fn explicit_and_unjudged_cases_never_enter_the_advisory_experiment() {
    let calls = RefCell::new(Vec::new());
    let report = run(
        Some(RankingExperiment::MultiviewRetrieval),
        &["advisory", "explicit", "unjudged"],
        limits(6),
        |_, _| Ok(None),
        |case, kind| {
            calls.borrow_mut().push((case.key.case_id.clone(), kind));
            LiveRankOutcome {
                decision: if case.key.case_id == "explicit" {
                    "explicit".into()
                } else {
                    "ranked".into()
                },
                ..answered()
            }
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
    assert_eq!(comparison.cohort_cases, 1);
    assert_eq!(comparison.explicit_cases_excluded, 1);
    assert!(comparison.complete);
    assert_eq!(comparison.baseline_accounting.http_attempts, 1);
    assert_eq!(comparison.intervention_accounting.http_attempts, 1);
    assert_eq!(report.accounting.http_attempts, 3);
    assert_eq!(calls.borrow().len(), 3);
    assert!(
        calls
            .borrow()
            .iter()
            .all(|(id, kind)| { id != "unjudged" && (id != "explicit" || kind.is_none()) })
    );
}

#[test]
fn stage_coverage_and_latency_keep_each_arm_separate() {
    let report = run(
        Some(RankingExperiment::MultiviewRetrieval),
        &["one"],
        limits(2),
        |_, _| Ok(None),
        |_, kind| {
            let (id, elapsed, lexical_elapsed) = if kind.is_none() {
                ("s_beta", 10, 3)
            } else {
                ("s_alpha", 18, 5)
            };
            LiveRankOutcome {
                suggested_skills: vec![id.into()],
                elapsed_ms: elapsed,
                evidence: Some(StageEvidence {
                    admitted: vec![id.into()],
                    lexical: Some(vec![id.into()]),
                    lexical_elapsed_ms: lexical_elapsed,
                    wide: Some(WideEvidence {
                        needs_skill: 0.9,
                        none_probability: 0.1,
                        shortlist: vec![(id.into(), 0.9)],
                        intrinsic_shortlist: vec![id.into()],
                        ..WideEvidence::default()
                    }),
                    rerank: Some(RerankEvidence {
                        none_probability: 0.1,
                        candidates: vec![(id.into(), 0.9, 0.9)],
                    }),
                    ..StageEvidence::default()
                }),
                ..answered()
            }
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
    assert!(comparison.complete);
    assert_eq!(comparison.admitted_coverage.cases, 1);
    assert_eq!(comparison.admitted_coverage.base_covered, 0);
    assert_eq!(comparison.admitted_coverage.variant_covered, 1);
    assert_eq!(comparison.admitted_coverage.gained, 1);
    assert_eq!(comparison.intrinsic_shortlist_coverage.gained, 1);
    assert_eq!(comparison.baseline_latency_ms.unwrap().p50, 7);
    assert_eq!(comparison.intervention_latency_ms.unwrap().p50, 13);
    assert_eq!(comparison.mean_loss_delta, Some(-2.0));
}

#[test]
fn ranking_and_description_interventions_cannot_be_combined() {
    let overlays = DescriptionOverlays::parse(
        &serde_json::to_vec(&json!({
            "schema": DESCRIPTION_OVERLAY_SCHEMA,
            "overlays": [{
                "skill_id": "s_alpha",
                "expected_content_hash": ContentHash::from_bytes(b"source"),
                "proposed_description": "Testing revised wording"
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let result = execute_live_frame_evaluation_with_ranking_experiment(
        vec![case("one")],
        labels(&["one"]),
        None,
        &BTreeSet::from(["s_alpha".into()]),
        &BTreeMap::new(),
        Some(&overlays),
        Some(RankingExperiment::PassageExcerpts),
        limits(2),
        &EntryClock::capture().unwrap(),
        0,
        |_, _| panic!("invalid combined interventions must fail before preflight"),
        |_, _| panic!("invalid combined interventions must fail before sending"),
    );
    assert!(matches!(result, Err(EvaluationError::InvalidField(_))));
}

#[test]
fn no_opt_in_preserves_baseline_only_execution() {
    let previews = RefCell::new(Vec::new());
    let calls = RefCell::new(Vec::new());
    let report = run(
        None,
        &["one", "two"],
        limits(4),
        |case, kind| {
            previews.borrow_mut().push((case.key.clone(), kind));
            Ok(None)
        },
        |case, kind| {
            calls.borrow_mut().push((case.key.clone(), kind));
            answered()
        },
    )
    .unwrap();
    assert_eq!(previews.borrow().len(), 2);
    assert_eq!(calls.borrow().len(), 2);
    assert!(previews.borrow().iter().all(|(_, kind)| kind.is_none()));
    assert!(calls.borrow().iter().all(|(_, kind)| kind.is_none()));
    let baselines = report.baselines.unwrap();
    assert!(baselines.ranking_experiment.is_none());
    assert!(baselines.description_overlay.is_none());
    assert_eq!(report.accounting.http_attempts, 2);
    assert_eq!(
        report
            .disclosure_preflight
            .unwrap()
            .ranking_experiment_checked,
        0
    );
}

#[test]
fn application_distinguishes_inactive_views_from_missing_or_partial_evidence() {
    for incomplete in [false, true] {
        let ids = if incomplete {
            vec!["active", "inactive", "early-failure", "wrong-provenance"]
        } else {
            vec!["active", "inactive"]
        };
        let report = run(
            Some(RankingExperiment::MultiviewRetrieval),
            &ids,
            limits(ids.len() * 2),
            |_, kind| Ok(kind.map(|_| json!({"wide_request_bytes": 100}))),
            |case, kind| {
                if kind.is_none() {
                    return answered();
                }
                let mut stages = StageEvidence {
                    ranking_experiment: Some(RankingExperiment::MultiviewRetrieval),
                    ..StageEvidence::default()
                };
                match case.key.case_id.as_str() {
                    "active" => {
                        stages.retrieval_views = Some(json!({
                            "attempted_views": 3, "completed_views": 1
                        }));
                        stages.quill_ranked = true;
                    }
                    "inactive" => stages.admitted = vec!["s_alpha".into()],
                    "early-failure" => {}
                    "wrong-provenance" => {
                        stages.ranking_experiment = Some(RankingExperiment::PassageExcerpts);
                    }
                    _ => unreachable!(),
                }
                let outcome = if matches!(case.key.case_id.as_str(), "active" | "early-failure") {
                    failure("timeout")
                } else {
                    answered()
                };
                LiveRankOutcome {
                    evidence: Some(stages),
                    ..outcome
                }
            },
        )
        .unwrap();
        let application = report
            .baselines
            .unwrap()
            .ranking_experiment
            .unwrap()
            .application;
        assert!(application.passages.is_none());
        let multiview = application.multiview.unwrap();
        assert_eq!(multiview.activated_cases, 1);
        assert_eq!(multiview.inactive_cases, 1);
        if incomplete {
            assert_eq!(application.recorded_cases, 3);
            assert_eq!(application.unknown_cases, 1);
            assert_eq!(multiview.diagnostics_unknown_cases, 1);
            assert_eq!(multiview.attempted_views, None);
            assert_eq!(multiview.completed_views, None);
        } else {
            assert_eq!(application.recorded_cases, 2);
            assert_eq!(application.unknown_cases, 0);
            assert_eq!(multiview.diagnostics_unknown_cases, 0);
            assert_eq!(multiview.attempted_views, Some(3));
            assert_eq!(multiview.completed_views, Some(1));
        }
    }
}

#[test]
fn application_counts_prepared_excerpts_without_inventing_trimmed_failed_builds() {
    let receipt =
        |skill: &str, selected: bool, cap: Option<usize>, included: bool| PassageEvidence {
            skill_id: skill.into(),
            content_hash: ContentHash::from_bytes(skill.as_bytes()).as_str().into(),
            selection_mode: if selected {
                "quill-heading-passage"
            } else {
                "opening-fallback"
            }
            .into(),
            selected_passage_index: selected.then_some(1),
            passage_count: 2,
            excerpt_scalars: 700,
            max_budget_scalars: 700,
            secrets_redacted: 0,
            query_fuel_budget: 100,
            rerank_body_cap: cap,
            selected_passage_included: included,
        };
    let report = run(
        Some(RankingExperiment::PassageExcerpts),
        &["prepared", "builder-failed", "unknown"],
        limits(6),
        |_, _| Ok(None),
        |case, kind| {
            if kind.is_none() {
                return answered();
            }
            let passages = match case.key.case_id.as_str() {
                "prepared" => vec![
                    receipt("s_alpha", true, Some(700), true),
                    receipt("s_beta", true, Some(0), false),
                    receipt("s_gamma", false, Some(700), false),
                ],
                "builder-failed" => vec![receipt("s_delta", true, None, false)],
                "unknown" => return failure("timeout"),
                _ => unreachable!(),
            };
            let outcome = if case.key.case_id == "builder-failed" {
                failure("oversized-input")
            } else {
                answered()
            };
            LiveRankOutcome {
                evidence: Some(StageEvidence {
                    ranking_experiment: Some(RankingExperiment::PassageExcerpts),
                    passages,
                    ..StageEvidence::default()
                }),
                ..outcome
            }
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().ranking_experiment.unwrap();
    // The attempted timeout remains loss 2, independently of whether its
    // instrumentation could retain a selection receipt.
    assert!(comparison.complete);
    assert_eq!(comparison.intervention.operational_failures, 2);
    let application = comparison.application;
    assert_eq!(application.recorded_cases, 2);
    assert_eq!(application.unknown_cases, 1);
    assert!(application.multiview.is_none());
    let passages = application.passages.unwrap();
    assert_eq!(passages.examined_skills, 4);
    assert_eq!(passages.selected_skills, 3);
    assert_eq!(passages.fallback_skills, 1);
    assert_eq!(
        passages.trimmed_skills, 1,
        "no cap means no observed request build"
    );
    assert_eq!(passages.cases_with_included_passage, 1);
    assert!(application.scope.contains("not confirmed transmission"));
}
