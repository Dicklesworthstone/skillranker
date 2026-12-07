//! Description interventions are explicitly opted in, digest bound, and scored
//! on a fixed paired cohort. Synthetic callbacks never contact a provider.

use serde_json::json;
use skillranker::evaluation::batch::{
    LiveBatchLimits, LiveEvaluationCase, LiveRankOutcome, VariantKind,
    execute_live_frame_evaluation_with_description_overlays,
};
use skillranker::experiments::{
    DESCRIPTION_OVERLAY_MAX_BYTES, DESCRIPTION_OVERLAY_SCHEMA, DescriptionOverlays,
};
use skillranker::identity::ContentHash;
use skillranker::runtime::EntryClock;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

fn artifact(description: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "schema": DESCRIPTION_OVERLAY_SCHEMA,
        "overlays": [{
            "skill_id": "s_alpha",
            "expected_content_hash": ContentHash::from_bytes(b"source"),
            "proposed_description": description
        }]
    }))
    .unwrap()
}

fn case(id: &str) -> LiveEvaluationCase {
    serde_json::from_value(json!({
        "schema_version": 1,
        "key": {"frame_id": "f", "family_id": format!("fam-{id}"), "case_id": id,
                "replicate": 0, "policy_id": "p"},
        "split": "holdout",
        "context": {"request": id}
    }))
    .unwrap()
}

fn labels(ids: &[&str]) -> Cursor<Vec<u8>> {
    Cursor::new(
        ids.iter()
            .map(|id| {
                json!({
                    "schema_version": 1, "case_id": id, "revision": 1,
                    "acceptable_skills": if *id == "no-match" { vec![] } else { vec!["s_alpha"] },
                    "no_skill_needed": *id == "no-match",
                    "adjudicator": "independent-fixture-judge", "created_at_unix_ms": 1u64
                })
                .to_string()
                    + "\n"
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
        ..LiveRankOutcome::default()
    }
}

#[test]
fn strict_overlay_input_is_bounded_and_debug_never_discloses_description() {
    let private = "private-description-canary";
    let overlays = DescriptionOverlays::parse(&artifact(private)).unwrap();
    assert_eq!(overlays.identity().targets.len(), 1);
    assert_eq!(overlays.digest().len(), 64);
    assert!(!format!("{overlays:?}").contains(private));
    assert!(
        !serde_json::to_string(&overlays.identity())
            .unwrap()
            .contains(private)
    );
    assert!(DescriptionOverlays::parse(&artifact("  \n ")).is_err());
    assert!(DescriptionOverlays::parse(&artifact(&"é".repeat(1_000))).is_ok());
    assert!(DescriptionOverlays::parse(&artifact(&"é".repeat(1_001))).is_err());
    assert!(DescriptionOverlays::parse(&vec![b' '; DESCRIPTION_OVERLAY_MAX_BYTES + 1]).is_err());

    let value: serde_json::Value = serde_json::from_slice(&artifact("usable description")).unwrap();
    for field in ["schema", "overlays"] {
        let repeated = format!("{{\"{field}\":{},{}", value[field], &value.to_string()[1..]);
        assert!(DescriptionOverlays::parse(repeated.as_bytes()).is_err());
    }
    for mutation in [
        "unknown",
        "duplicate-target",
        "invalid-hash",
        "empty",
        "too-many",
        "version",
    ] {
        let mut bad = value.clone();
        match mutation {
            "unknown" => bad["overlays"][0]["source_path"] = json!("/not-authority"),
            "duplicate-target" => {
                bad["overlays"] = json!([value["overlays"][0], value["overlays"][0]])
            }
            "invalid-hash" => bad["overlays"][0]["expected_content_hash"] = json!("not-a-digest"),
            "empty" => bad["overlays"] = json!([]),
            "too-many" => bad["overlays"] = json!(vec![value["overlays"][0].clone(); 129]),
            "version" => bad["schema"] = json!("sr.description_overlay.v2"),
            _ => unreachable!(),
        }
        assert!(
            DescriptionOverlays::parse(&serde_json::to_vec(&bad).unwrap()).is_err(),
            "{mutation}"
        );
    }
}

#[test]
fn paired_cohort_keeps_failures_and_false_suggestions_in_both_arms() {
    let overlays =
        DescriptionOverlays::parse(&artifact("Revised rust testing description")).unwrap();
    let ids = ["base-failed", "no-match", "overlay-failed"];
    let calls = RefCell::new(Vec::new());
    let previews = RefCell::new(Vec::new());
    let report = execute_live_frame_evaluation_with_description_overlays(
        ids.iter().map(|id| case(id)).collect(),
        labels(&ids),
        None,
        &BTreeSet::from(["s_alpha".into()]),
        &BTreeMap::new(),
        Some(&overlays),
        limits(6),
        &EntryClock::capture().unwrap(),
        0,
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
                "all preflights precede the first send"
            );
            calls.borrow_mut().push((case.key.clone(), kind));
            let failed = (case.key.case_id == "base-failed" && kind.is_none())
                || (case.key.case_id == "overlay-failed" && kind.is_some());
            if failed {
                LiveRankOutcome {
                    decision: "unavailable".into(),
                    error_kind: Some("timeout".into()),
                    requests: 1,
                    http_attempts: 1,
                    ..LiveRankOutcome::default()
                }
            } else if case.key.case_id == "no-match" && kind.is_none() {
                LiveRankOutcome {
                    decision: "abstain".into(),
                    suggested_skills: vec![],
                    ..answered()
                }
            } else {
                answered()
            }
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().description_overlay.unwrap();
    assert_eq!(comparison.cohort_cases, 3);
    assert_eq!(comparison.paired_cases, 3);
    assert_eq!(comparison.unknown_cases, 0);
    assert!(comparison.complete);
    assert_eq!(comparison.baseline.operational_failures, 1);
    assert_eq!(comparison.overlay.operational_failures, 1);
    assert_eq!(comparison.baseline.mean_loss, Some(2.0 / 3.0));
    assert_eq!(comparison.overlay.mean_loss, Some(4.0 / 3.0));
    assert_eq!(comparison.mean_loss_delta, Some(2.0 / 3.0));
    assert_eq!(comparison.overlay.needless_suggestion_rate.successes, 1);
    assert_eq!(comparison.overlay.needless_suggestion_rate.denominator, 1);
    assert_eq!(comparison.baseline_accounting.http_attempts, 3);
    assert_eq!(comparison.overlay_accounting.http_attempts, 3);
    assert_eq!(report.accounting.http_attempts, 6);
    assert_eq!(comparison.disclosure.original.total_truncated, 3);
    assert_eq!(comparison.disclosure.overlay.total_truncated, 6);
    assert_eq!(comparison.disclosure.original.wide_request_bytes, 300);
    assert_eq!(comparison.disclosure.overlay.wide_request_bytes, 360);
    assert_eq!(comparison.identity, overlays.identity());
    assert_eq!(comparison.cohort_digest.len(), 64);
    assert_eq!(
        calls
            .borrow()
            .iter()
            .filter(|(_, kind)| *kind == Some(VariantKind::DescriptionOverlay))
            .count(),
        3
    );
}

#[test]
fn budget_preview_and_send_refusals_leave_unknown_arms_without_a_favorable_mean() {
    for mode in ["budget", "preflight", "send", "fatal"] {
        let overlays = DescriptionOverlays::parse(&artifact("Revised description")).unwrap();
        let calls = RefCell::new(Vec::new());
        let report = execute_live_frame_evaluation_with_description_overlays(
            vec![case("a"), case("b")],
            labels(&["a", "b"]),
            None,
            &BTreeSet::from(["s_alpha".into()]),
            &BTreeMap::new(),
            Some(&overlays),
            limits(if mode == "budget" { 3 } else { 10 }),
            &EntryClock::capture().unwrap(),
            0,
            |case, kind| {
                if mode == "preflight" && case.key.case_id == "b" && kind.is_some() {
                    Err("stale-description".into())
                } else {
                    Ok(None)
                }
            },
            |case, kind| {
                calls.borrow_mut().push((case.key.case_id.clone(), kind));
                if mode == "send" && case.key.case_id == "b" && kind.is_some() {
                    LiveRankOutcome {
                        preview_refused: true,
                        ..LiveRankOutcome::default()
                    }
                } else if mode == "fatal" && kind.is_some() {
                    LiveRankOutcome {
                        decision: "unavailable".into(),
                        error_kind: Some("authentication".into()),
                        requests: 1,
                        http_attempts: 1,
                        ..LiveRankOutcome::default()
                    }
                } else {
                    answered()
                }
            },
        )
        .unwrap();
        let comparison = report.baselines.unwrap().description_overlay.unwrap();
        assert_eq!(comparison.cohort_cases, 2, "{mode}");
        assert_eq!(comparison.paired_cases, 1, "{mode}");
        assert_eq!(comparison.unknown_cases, 1, "{mode}");
        assert!(!comparison.complete, "{mode}");
        assert_eq!(comparison.mean_loss_delta, None, "{mode}");
        assert_eq!(comparison.overlay.mean_loss, None, "{mode}");
        assert_eq!(comparison.overlay.not_evaluated_cases, 1, "{mode}");
        assert_eq!(
            comparison.overlay.operational_failures,
            usize::from(mode == "fatal"),
            "{mode}"
        );
        assert_eq!(
            comparison.overlay_preflight_refused,
            usize::from(mode == "preflight"),
            "{mode}"
        );
        assert_eq!(report.accounting.http_attempts, 3, "{mode}");
        assert_eq!(
            calls.borrow().len(),
            if mode == "send" { 4 } else { 3 },
            "{mode}"
        );
    }
}

#[test]
fn a_refused_baseline_is_still_in_the_declared_paired_cohort() {
    let overlays = DescriptionOverlays::parse(&artifact("Revised description")).unwrap();
    let calls = RefCell::new(0);
    let report = execute_live_frame_evaluation_with_description_overlays(
        vec![case("a")],
        labels(&["a"]),
        None,
        &BTreeSet::from(["s_alpha".into()]),
        &BTreeMap::new(),
        Some(&overlays),
        limits(10),
        &EntryClock::capture().unwrap(),
        0,
        |_, _| Err("source-changed".into()),
        |_, _| {
            *calls.borrow_mut() += 1;
            answered()
        },
    )
    .unwrap();
    let comparison = report.baselines.unwrap().description_overlay.unwrap();
    assert_eq!(comparison.cohort_cases, 1);
    assert_eq!(comparison.paired_cases, 0);
    assert_eq!(comparison.unknown_cases, 1);
    assert_eq!(comparison.baseline.not_evaluated_cases, 1);
    assert_eq!(comparison.overlay.not_evaluated_cases, 1);
    assert_eq!(comparison.baseline.mean_loss, None);
    assert_eq!(comparison.overlay.mean_loss, None);
    assert_eq!(comparison.mean_loss_delta, None);
    assert_eq!(*calls.borrow(), 0);
}

#[test]
fn no_overlay_means_no_additional_arm_or_report() {
    let calls = RefCell::new(Vec::new());
    let report = execute_live_frame_evaluation_with_description_overlays(
        vec![case("a")],
        labels(&["a"]),
        None,
        &BTreeSet::from(["s_alpha".into()]),
        &BTreeMap::new(),
        None,
        limits(10),
        &EntryClock::capture().unwrap(),
        0,
        |_, kind| {
            assert!(kind.is_none());
            Ok(None)
        },
        |_, kind| {
            calls.borrow_mut().push(kind);
            answered()
        },
    )
    .unwrap();
    assert_eq!(*calls.borrow(), vec![None]);
    assert!(report.baselines.unwrap().description_overlay.is_none());
    assert_eq!(report.accounting.http_attempts, 1);
}
