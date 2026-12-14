#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Direct calibration imports must use the exporter's independent family unit.

mod support;

use serde_json::{Value, json};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, CalibrationArtifact, CalibrationReport, LearningError,
    ManagedRankingPolicy, read_managed_policy_from_toml, run_calibration_from_bytes,
    validate_calibration_artifact,
};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::process::{Command, Stdio};

fn artifact(schema: u32) -> Value {
    let mut cases = Vec::new();
    for (split, timestamp) in [("training", 100), ("validation", 200), ("holdout", 300)] {
        for (name, gate, acceptable, near_miss) in [
            ("positive", 0.8, vec!["target"], false),
            ("negative", 0.32, vec![], false),
            ("near", 0.33, vec![], true),
        ] {
            let mut case = json!({
                "case_id":format!("{split}-{name}"),
                "family_id":format!("family-{split}-{name}"),
                "split":split, "timestamp_unix_ms":timestamp,
                "acceptable_skills":acceptable, "near_miss":near_miss,
                "needs_skill_gate":gate, "none_probability":0.1,
                "stage2_present":true,
                "candidates":[{"skill_id":"target", "content_hash":"revision-a",
                    "eligible":true, "rerank_probability":0.9, "fit":0.9, "phase_match":0.0}]
            });
            if schema == 4 {
                case["shortlist_m"] = json!(8);
            }
            cases.push(case);
        }
    }
    let mut value = json!({
        "schema_version":schema, "policy_version":CURRENT_PRIOR_POLICY_VERSION,
        "inference_identity":support::calibration_inference_identity(),
        "min_split_cases":3,
        "candidate_policies":[ManagedRankingPolicy {
            gate_threshold:0.35, ..ManagedRankingPolicy::BASELINE
        }],
        "cases":cases
    });
    if schema >= 3 {
        value["baseline_policy"] = json!(ManagedRankingPolicy::BASELINE);
    }
    value
}

fn calibrate(value: &Value) -> Result<CalibrationReport, LearningError> {
    run_calibration_from_bytes(&serde_json::to_vec(value).unwrap())
}

fn repeated_family_refused(value: &Value) {
    let input: CalibrationArtifact = serde_json::from_value(value.clone()).unwrap();
    for result in [
        validate_calibration_artifact(&input),
        calibrate(value).map(|_| ()),
    ] {
        let error = result.expect_err("correlated rows cannot be primary calibration units");
        assert!(matches!(error, LearningError::MalformedInput(_)), "{error}");
        assert!(error.to_string().contains("one prespecified primary case"));
        assert!(!error.to_string().contains("PRIVATE-FAMILY-CANARY"));
    }
}

#[test]
fn independent_primary_cohorts_remain_promotable_in_every_supported_schema() {
    for schema in 1..=4 {
        let value = artifact(schema);
        let input: CalibrationArtifact = serde_json::from_value(value.clone()).unwrap();
        validate_calibration_artifact(&input).unwrap();
        let report = calibrate(&value).unwrap();
        assert!(report.promotable, "schema={schema}: {report:?}");
        assert_eq!(report.selected_policy.gate_threshold, 0.35);
        assert_eq!(report.baseline_validation.total_cases, 3);
        assert_eq!(report.baseline_holdout.total_cases, 3);
        assert_eq!(report.baseline_holdout.total_loss, 4);
        assert_eq!(report.selected_holdout.total_loss, 0);
    }
}

#[test]
fn distinct_case_ids_do_not_make_repeated_families_independent_in_any_split() {
    for schema in 1..=4 {
        for first in [0, 3, 6] {
            let mut value = artifact(schema);
            value["cases"][first]["family_id"] = json!("PRIVATE-FAMILY-CANARY");
            value["cases"][first + 1]["family_id"] = json!("PRIVATE-FAMILY-CANARY");
            assert_ne!(
                value["cases"][first]["case_id"],
                value["cases"][first + 1]["case_id"]
            );
            repeated_family_refused(&value);
        }
    }
}

#[test]
fn replicas_cannot_supply_missing_cohort_size_or_turn_a_tied_holdout_into_a_benefit() {
    let mut inflated = artifact(4);
    inflated["min_split_cases"] = json!(6);
    assert!(matches!(
        calibrate(&inflated),
        Err(LearningError::InsufficientCohort(_))
    ));
    let copies = inflated["cases"].as_array().unwrap().clone();
    for (index, mut copy) in copies.into_iter().enumerate() {
        copy["case_id"] = json!(format!("renamed-replica-{index}"));
        inflated["cases"].as_array_mut().unwrap().push(copy);
    }
    repeated_family_refused(&inflated);

    // Validation chooses the stricter gate, but two independent positive misses
    // cancel its one corrected needless recommendation in this frozen holdout.
    let mut tied = artifact(4);
    tied["cases"][6]["needs_skill_gate"] = json!(0.32);
    tied["cases"][7]["needs_skill_gate"] = json!(0.8);
    let mut other_positive = tied["cases"][6].clone();
    other_positive["case_id"] = json!("holdout-independent-positive");
    other_positive["family_id"] = json!("family-holdout-independent-positive");
    tied["cases"].as_array_mut().unwrap().push(other_positive);
    let report = calibrate(&tied).unwrap();
    assert!(!report.promotable);
    assert_eq!(report.baseline_holdout.total_cases, 4);
    assert_eq!(report.baseline_holdout.total_loss, 4);
    assert_eq!(report.selected_holdout.total_loss, 4);
    let improved_case = tied["cases"][8].clone();
    for replica in 0..20 {
        let mut copy = improved_case.clone();
        copy["case_id"] = json!(format!("overweighted-holdout-{replica}"));
        tied["cases"].as_array_mut().unwrap().push(copy);
    }
    repeated_family_refused(&tied);
}

#[test]
fn the_existing_cross_split_contamination_contract_is_preserved() {
    for schema in 1..=4 {
        let mut value = artifact(schema);
        value["cases"][6]["family_id"] = value["cases"][0]["family_id"].clone();
        let input: CalibrationArtifact = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(
            validate_calibration_artifact(&input),
            Err(LearningError::SplitContamination(_))
        ));
        assert!(matches!(
            calibrate(&value),
            Err(LearningError::SplitContamination(_))
        ));
    }
}

#[test]
fn cli_refuses_correlated_apply_before_mutation_and_accepts_independent_evidence() {
    let root = support::private_store_dir("calibration-independent-families");
    let config_root = root.join("config");
    let config_dir = config_root.join("sr");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config_dir)
        .unwrap();
    let config_path = config_dir.join("config.toml");
    let original = "[network]\nenabled = false\n[hook]\nmode = \"shadow\"\n";
    fs::write(&config_path, original).unwrap();
    fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
    let state = root.join("policy-state");
    let path = root.join("calibration.json");
    let mut correlated = artifact(4);
    correlated["cases"][7]["family_id"] = correlated["cases"][6]["family_id"].clone();
    fs::write(&path, serde_json::to_vec(&correlated).unwrap()).unwrap();
    let invoke = |apply: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", &config_root)
            .current_dir(&root)
            .args(["calibrate", "--evaluation"])
            .arg(&path)
            .arg("--dir")
            .arg(&state)
            .arg("--json")
            .stdin(Stdio::null());
        if apply {
            command.arg("--apply");
        }
        command.output().unwrap()
    };
    for apply in [false, true] {
        let output = invoke(apply);
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(failure["error"]["kind"], "malformed-input");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), original);
        assert!(!state.exists());
    }
    fs::write(&path, serde_json::to_vec(&artifact(4)).unwrap()).unwrap();
    let output = invoke(true);
    assert!(output.status.success(), "{output:?}");
    let applied: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(
        read_managed_policy_from_toml(&config_path)
            .unwrap()
            .1
            .gate_threshold,
        0.35
    );
    let updated = fs::read_to_string(&config_path).unwrap();
    assert!(updated.contains("enabled = false"));
    assert!(updated.contains("mode = \"shadow\""));
}
