#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Fitting a prior requires a consistent source-case join in the declared
//! training cohort; event IDs and early timestamps alone do not prove it.

mod support;

use serde_json::{Value, json};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, CalibrationReport, LearningError, ManagedRankingPolicy,
    PriorTrainingEvidenceStatus, run_calibration_from_bytes,
};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::process::Command;

const TARGET_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DECOY_HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn case(id: &str, split: &str, timestamp: u64, useful: bool, near_miss: bool) -> Value {
    json!({
        "case_id": id,
        "family_id": format!("family-{id}"),
        "split": split,
        "timestamp_unix_ms": timestamp,
        "acceptable_skills": if useful { vec!["target"] } else { vec![] },
        "near_miss": near_miss,
        "needs_skill_gate": if useful { 0.8 } else { 0.05 },
        "none_probability": 0.1,
        "stage2_present": true,
        "phase": "debugging",
        "candidates": [
            {"skill_id":"target", "content_hash":TARGET_HASH, "eligible":true,
             "rerank_probability":0.42, "fit":0.55, "phase_match":0.0},
            {"skill_id":"decoy", "content_hash":DECOY_HASH, "eligible":true,
             "rerank_probability":0.48, "fit":0.55, "phase_match":0.0}
        ]
    })
}

fn artifact() -> Value {
    let mut cases = Vec::new();
    for (split, timestamp) in [("training", 100), ("validation", 200), ("holdout", 300)] {
        for (name, useful, near_miss) in [
            ("positive", true, false),
            ("negative", false, false),
            ("near", false, true),
        ] {
            cases.push(case(
                &format!("{split}-{name}"),
                split,
                timestamp,
                useful,
                near_miss,
            ));
        }
    }
    let mut judgments = Vec::new();
    let mut bindings = Vec::new();
    for index in 0..25 {
        let case_id = format!("prior-source-{index}");
        cases.push(case(&case_id, "training", 50 + index, index < 22, false));
        judgments.push(json!({
            "event_id":format!("judgment-{index}"), "skill_id":"target",
            "content_hash":TARGET_HASH, "policy_version":CURRENT_PRIOR_POLICY_VERSION,
            "phase":"debugging", "useful":index < 22,
            "label_source":"independent_judgment", "judged_at_unix_ms":110 + index
        }));
        bindings.push(json!({
            "event_id":format!("judgment-{index}"), "case_id":case_id,
            "family_id":format!("family-prior-source-{index}")
        }));
    }
    json!({
        "schema_version":2, "policy_version":CURRENT_PRIOR_POLICY_VERSION,
        "inference_identity":support::calibration_inference_identity(),
        "min_split_cases":3, "training_judgments":judgments,
        "training_case_bindings":bindings, "candidate_policies":[], "cases":cases
    })
}

fn run(value: &Value) -> Result<CalibrationReport, LearningError> {
    run_calibration_from_bytes(&serde_json::to_vec(value).unwrap())
}

fn rejects(value: &Value, reason: &str) {
    let error = run(value).expect_err("invalid training evidence must not produce a policy report");
    assert!(
        error.to_string().contains(reason),
        "expected {reason:?}, got {error}"
    );
}

#[test]
fn bound_training_labels_enable_a_real_prior_gain_and_freeze_after_judging() {
    let report = run(&artifact()).unwrap();
    assert!(report.promotable);
    assert!(report.selected_policy.w_prior > 0.0);
    assert_eq!(report.baseline_holdout.total_loss, 2);
    assert_eq!(report.selected_holdout.total_loss, 0);
    // The last label arrived after the last training observation (100), but
    // before any validation case (200). All 25 observed sources count once.
    assert_eq!(report.prior_as_of_unix_ms, 134);
    assert_eq!(
        report.prior_training_evidence.status,
        PriorTrainingEvidenceStatus::SuppliedTrainingBindings
    );
    assert_eq!(report.prior_training_evidence.judgments_supplied, 25);
    assert_eq!(report.prior_training_evidence.judgments_used, 25);
    assert_eq!(report.prior_training_evidence.bound_cases, 25);
    assert_eq!(report.prior_training_evidence.bound_families, 25);
    let snapshot = report.prior_snapshot.unwrap();
    assert_eq!(snapshot.as_of_unix_ms, 134);
    assert_eq!(snapshot.pooled.len(), 1);
    assert_eq!(snapshot.pooled[0].useful, 22);
    assert_eq!(snapshot.pooled[0].judged, 25);
}

#[test]
fn source_bindings_reject_unknown_validation_holdout_and_wrong_family() {
    for id in ["missing-source", "validation-positive", "holdout-positive"] {
        let mut value = artifact();
        value["training_case_bindings"][0]["case_id"] = json!(id);
        value["training_case_bindings"][0]["family_id"] = json!(format!("family-{id}"));
        let error = run(&value).unwrap_err();
        assert!(matches!(error, LearningError::SplitContamination(_)));
    }
    let mut value = artifact();
    value["training_case_bindings"][0]["family_id"] = json!("unrelated-family");
    rejects(&value, "source family does not match");

    let mut value = artifact();
    value["cases"][3]["family_id"] = json!("family-prior-source-0");
    rejects(&value, "appears in both");
}

#[test]
fn every_event_has_exactly_one_used_binding() {
    let mut missing = artifact();
    missing["training_case_bindings"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    rejects(&missing, "has no training case binding");

    let mut duplicate = artifact();
    let binding = duplicate["training_case_bindings"][0].clone();
    duplicate["training_case_bindings"]
        .as_array_mut()
        .unwrap()
        .push(binding);
    rejects(&duplicate, "duplicate training case binding");

    let mut unused = artifact();
    let mut binding = unused["training_case_bindings"][0].clone();
    binding["event_id"] = json!("unused-event");
    unused["training_case_bindings"]
        .as_array_mut()
        .unwrap()
        .push(binding);
    rejects(&unused, "unused training case binding");

    let mut unknown_field = artifact();
    unknown_field["training_case_bindings"][0]["source_split"] = json!("training");
    rejects(&unknown_field, "unknown field");
}

#[test]
fn different_events_cannot_multiply_one_source_case_skill_revision() {
    for hash in [TARGET_HASH.to_owned(), format!("blake3:{TARGET_HASH}")] {
        let mut value = artifact();
        let mut judgment = value["training_judgments"][0].clone();
        judgment["event_id"] = json!("another-assessor-or-revision");
        judgment["content_hash"] = json!(hash);
        value["training_judgments"]
            .as_array_mut()
            .unwrap()
            .push(judgment);
        let mut binding = value["training_case_bindings"][0].clone();
        binding["event_id"] = json!("another-assessor-or-revision");
        value["training_case_bindings"]
            .as_array_mut()
            .unwrap()
            .push(binding);
        rejects(&value, "duplicate prior judgment for source case");
    }
}

#[test]
fn distinct_skills_from_one_source_case_can_each_contribute_once() {
    for separate_event in [false, true] {
        let mut value = artifact();
        let mut judgment = value["training_judgments"][0].clone();
        judgment["skill_id"] = json!("decoy");
        judgment["content_hash"] = json!(DECOY_HASH);
        judgment["useful"] = json!(false);
        // An omitted phase is valid pooled evidence even when the source has a phase.
        judgment.as_object_mut().unwrap().remove("phase");
        if separate_event {
            judgment["event_id"] = json!("decoy-judgment");
            let mut binding = value["training_case_bindings"][0].clone();
            binding["event_id"] = json!("decoy-judgment");
            value["training_case_bindings"]
                .as_array_mut()
                .unwrap()
                .push(binding);
        }
        value["training_judgments"]
            .as_array_mut()
            .unwrap()
            .push(judgment);
        let report = run(&value).unwrap();
        assert_eq!(report.prior_training_evidence.judgments_used, 26);
        assert_eq!(report.prior_training_evidence.bound_cases, 25);
        let snapshot = report.prior_snapshot.unwrap();
        let decoy = snapshot
            .pooled
            .iter()
            .find(|cell| cell.skill_id == "decoy")
            .unwrap();
        assert_eq!((decoy.useful, decoy.judged), (0, 1));
    }
}

#[test]
fn bindings_require_matching_revision_policy_usefulness_and_optional_phase() {
    for (field, invalid, reason) in [
        (
            "skill_id",
            json!("uncaptured"),
            "skill revision is not captured",
        ),
        (
            "content_hash",
            json!(DECOY_HASH),
            "skill revision is not captured",
        ),
        (
            "policy_version",
            json!("another-policy"),
            "policy_version does not match",
        ),
        ("useful", json!(false), "usefulness disagrees"),
        ("phase", json!("planning"), "phase does not match"),
        ("phase", json!(""), "phase does not match"),
        (
            "label_source",
            json!("skill_loaded"),
            "independent_judgment provenance",
        ),
    ] {
        let mut value = artifact();
        value["training_judgments"][0][field] = invalid;
        rejects(&value, reason);
    }
    let mut value = artifact();
    value["cases"][9].as_object_mut().unwrap().remove("phase");
    rejects(&value, "phase does not match");
}

#[test]
fn real_blake3_revision_spellings_join_without_loosening_opaque_hashes() {
    let mut value = artifact();
    for judgment in value["training_judgments"].as_array_mut().unwrap() {
        judgment["content_hash"] = json!(format!("blake3:{TARGET_HASH}"));
    }
    let report = run(&value).unwrap();
    let snapshot = report.prior_snapshot.unwrap();
    assert_eq!(snapshot.pooled[0].content_hash, TARGET_HASH);
    assert_eq!(snapshot.pooled[0].judged, 25);

    let mut value = artifact();
    value["cases"][9]["candidates"][0]["content_hash"] = json!("opaque-revision");
    value["training_judgments"][0]["content_hash"] = json!("blake3:opaque-revision");
    rejects(&value, "skill revision is not captured");
}

#[test]
fn judgments_cannot_predate_their_source_or_reach_any_evaluation_period() {
    let mut before_source = artifact();
    before_source["training_judgments"][0]["judged_at_unix_ms"] = json!(49);
    rejects(&before_source, "judgment predates source case");

    for timestamp in [200, 300, u64::MAX] {
        let mut value = artifact();
        value["training_judgments"][0]["judged_at_unix_ms"] = json!(timestamp);
        rejects(&value, "judgment must strictly predate validation/holdout");
    }
    for (timestamp, cutoff) in [(50, 134), (199, 199)] {
        let mut value = artifact();
        value["training_judgments"][0]["judged_at_unix_ms"] = json!(timestamp);
        let report = run(&value).unwrap();
        assert_eq!(report.prior_as_of_unix_ms, cutoff);
        assert_eq!(report.prior_snapshot.unwrap().pooled[0].judged, 25);
    }
    // Final holdout must follow validation. An earlier holdout is rejected
    // before any training-judgment cutoff can authorize it.
    let mut value = artifact();
    for index in 6..9 {
        value["cases"][index]["timestamp_unix_ms"] = json!(130);
    }
    rejects(
        &value,
        "validation timestamp cutoff (200) must strictly predate the final holdout (130)",
    );
}

#[test]
fn legacy_threshold_calibration_discloses_ignored_detached_labels() {
    let mut value = artifact();
    value["schema_version"] = json!(1);
    value
        .as_object_mut()
        .unwrap()
        .remove("training_case_bindings");
    for input in value["cases"].as_array_mut().unwrap() {
        if input["acceptable_skills"].as_array().unwrap().is_empty() {
            input["needs_skill_gate"] = json!(0.32);
        }
    }
    let report = run(&value).unwrap();
    assert!(report.promotable);
    assert_eq!(report.selected_policy.w_prior, 0.0);
    assert_eq!(report.selected_holdout.total_loss, 2);
    assert!(report.prior_snapshot.is_none());
    assert_eq!(
        report.prior_training_evidence.status,
        PriorTrainingEvidenceStatus::LegacyUnboundIgnored
    );
    assert_eq!(report.prior_training_evidence.judgments_supplied, 25);
    assert_eq!(report.prior_training_evidence.judgments_used, 0);
    assert_eq!(report.prior_training_evidence.bound_cases, 0);
    assert_eq!(report.prior_training_evidence.bound_families, 0);

    value["candidate_policies"] = json!([ManagedRankingPolicy {
        w_prior: 0.5,
        ..ManagedRankingPolicy::BASELINE
    }]);
    rejects(&value, "requires calibration schema_version 2");
}

#[test]
fn legacy_labels_still_require_valid_structure_and_cannot_smuggle_bindings() {
    let mut value = artifact();
    value["schema_version"] = json!(1);
    rejects(
        &value,
        "training_case_bindings requires calibration schema_version 2",
    );
    value
        .as_object_mut()
        .unwrap()
        .remove("training_case_bindings");
    value["training_judgments"][0]["label_source"] = json!("skill_loaded");
    rejects(&value, "independent_judgment provenance");
}

#[test]
fn absent_training_judgments_support_thresholds_but_not_prior_candidates() {
    for version in [1, 2] {
        let mut value = artifact();
        value["schema_version"] = json!(version);
        value["training_judgments"] = json!([]);
        value["training_case_bindings"] = json!([]);
        let report = run(&value).unwrap();
        assert_eq!(
            report.prior_training_evidence.status,
            PriorTrainingEvidenceStatus::NoJudgments
        );
        assert_eq!(report.selected_policy.w_prior, 0.0);
        assert!(report.prior_snapshot.is_none());
        value["candidate_policies"] = json!([ManagedRankingPolicy {
            w_prior: 0.5,
            ..ManagedRankingPolicy::BASELINE
        }]);
        rejects(&value, "independent training judgments");
    }
}

#[test]
fn cli_rejects_leaked_training_labels_before_writing_policy_or_state() {
    let root = support::private_store_dir("calibration-training-leak");
    for dir in ["config/sr", "home", "state", "workspace"] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join(dir))
            .unwrap();
    }
    let config_path = root.join("config/sr/config.toml");
    let original = "[network]\nenabled = false\n";
    std::fs::write(&config_path, original).unwrap();
    std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let eval_path = root.join("workspace/evaluation.json");
    let mut value = artifact();
    value["training_case_bindings"][0]["case_id"] = json!("holdout-positive");
    value["training_case_bindings"][0]["family_id"] = json!("family-holdout-positive");
    std::fs::write(&eval_path, serde_json::to_vec(&value).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sr"))
        .env_clear()
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("state"))
        .current_dir(root.join("workspace"))
        .args(["calibrate", "--evaluation"])
        .arg(&eval_path)
        .args(["--apply", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["decision"], "unavailable");
    assert_eq!(report["error"]["kind"], "invalid-configuration");
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
    assert_eq!(std::fs::read_dir(root.join("state")).unwrap().count(), 0);
}
