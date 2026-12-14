#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Recalibration compares the exact frozen active policy and priors, including
//! a second promotion and a prior-only update, before touching configuration.

mod support;

use serde_json::{Value, json};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, CalibrationReport, ManagedRankingPolicy, PriorSnapshot,
    SerializedPriorSnapshot, apply_calibrated_policy, load_active_prior_snapshot,
    read_managed_policy_from_toml, rollback_managed_policy, run_calibration_from_bytes,
    save_active_prior_snapshot,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn policy(gate: f64) -> ManagedRankingPolicy {
    ManagedRankingPolicy {
        gate_threshold: gate,
        ..ManagedRankingPolicy::BASELINE
    }
}

fn artifact(
    baseline: ManagedRankingPolicy,
    candidate: ManagedRankingPolicy,
    negative: f64,
) -> Value {
    let mut cases = Vec::new();
    for (split, timestamp) in [("training", 100), ("validation", 200), ("holdout", 300)] {
        for (name, gate, acceptable, near_miss) in [
            ("positive", 0.8, vec!["target"], false),
            ("negative", negative, vec![], false),
            ("near", negative, vec![], true),
        ] {
            cases.push(json!({
                "case_id":format!("{split}-{name}"),
                "family_id":format!("{split}-{name}"),
                "split":split, "timestamp_unix_ms":timestamp, "near_miss":near_miss,
                "acceptable_skills":acceptable, "needs_skill_gate":gate,
                "stage2_present":true, "none_probability":0.1,
                "candidates":[
                    {"skill_id":"target", "content_hash":"revision-a", "eligible":true,
                     "rerank_probability":0.6, "fit":0.6, "phase_match":0.0},
                    {"skill_id":"decoy", "content_hash":"revision-b", "eligible":true,
                     "rerank_probability":0.3, "fit":0.5, "phase_match":0.0}
                ]
            }));
        }
    }
    json!({
        "schema_version":3, "policy_version":CURRENT_PRIOR_POLICY_VERSION,
        "inference_identity":support::calibration_inference_identity(),
        "baseline_policy":baseline, "candidate_policies":[candidate], "cases":cases
    })
}

fn evaluate(artifact: &Value) -> CalibrationReport {
    run_calibration_from_bytes(&serde_json::to_vec(artifact).unwrap()).unwrap()
}

fn set_policy(path: &Path, policy: &ManagedRankingPolicy) {
    fs::write(path, format!(
        "[network]\nenabled = false\n[hook]\nmode = \"shadow\"\n[ranking]\ngate = {}\nfits = {}\nw_fit = {}\nw_prior = {}\nw_phase = {}\ntop = {}\nshortlist = {}\n",
        policy.gate_threshold, policy.fit_threshold, policy.w_fit, policy.w_prior,
        policy.w_phase, policy.top_k, policy.shortlist_m
    )).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn a_second_calibration_promotes_from_the_active_baseline_and_rolls_back_in_order() {
    let home = support::private_store_dir("calibration-second-promotion");
    let config = home.join("config.toml");
    let state = home.join("state");
    set_policy(&config, &policy(0.3));

    let first = evaluate(&artifact(policy(0.3), policy(0.35), 0.32));
    assert!(first.promotable);
    let first = apply_calibrated_policy(first, &config, &state).unwrap();
    let second = evaluate(&artifact(policy(0.35), policy(0.45), 0.4));
    assert!(second.promotable);
    assert_eq!(second.baseline_policy, policy(0.35));
    assert_eq!(second.baseline_holdout.total_loss, 4);
    assert_eq!(second.selected_holdout.total_loss, 0);
    let second = apply_calibrated_policy(second, &config, &state).unwrap();
    assert_eq!(
        read_managed_policy_from_toml(&config).unwrap().1,
        policy(0.45)
    );
    assert!(
        fs::read_to_string(&config)
            .unwrap()
            .contains("enabled = false")
    );

    rollback_managed_policy(&second.revision_id, true, &config, &state).unwrap();
    assert_eq!(
        read_managed_policy_from_toml(&config).unwrap().1,
        policy(0.35)
    );
    rollback_managed_policy(&first.revision_id, true, &config, &state).unwrap();
    assert_eq!(
        read_managed_policy_from_toml(&config).unwrap().1,
        policy(0.3)
    );
}

#[test]
fn frozen_baseline_wins_ties_and_legacy_artifacts_keep_the_original_baseline() {
    let retained = evaluate(&artifact(policy(0.35), policy(0.45), 0.2));
    assert!(!retained.promotable);
    assert_eq!(retained.selected_policy, policy(0.35));
    assert_eq!(retained.promotion_reason, "baseline_retained_on_validation");

    for version in [1, 2] {
        let mut legacy = artifact(policy(0.35), policy(0.45), 0.32);
        legacy["schema_version"] = json!(version);
        assert!(run_calibration_from_bytes(&serde_json::to_vec(&legacy).unwrap()).is_err());
        legacy.as_object_mut().unwrap().remove("baseline_policy");
        assert_eq!(
            evaluate(&legacy).baseline_policy,
            ManagedRankingPolicy::BASELINE
        );
    }
    let mut missing = artifact(policy(0.35), policy(0.45), 0.4);
    missing.as_object_mut().unwrap().remove("baseline_policy");
    let error = run_calibration_from_bytes(&serde_json::to_vec(&missing).unwrap()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requires an explicit baseline_policy")
    );
}

fn prior_artifact() -> Value {
    let mut baseline = policy(0.3);
    baseline.w_prior = 0.5;
    let mut artifact = artifact(baseline.clone(), baseline, 0.1);
    for case in artifact["cases"].as_array_mut().unwrap() {
        case["candidates"][0]["rerank_probability"] = json!(0.45);
        case["candidates"][1]["rerank_probability"] = json!(0.45);
        case["candidates"][1]["fit"] = json!(0.6);
    }
    artifact["baseline_prior_snapshot"] = json!({
        "schema_version":1, "as_of_unix_ms":50,
        "pooled":[
            {"skill_id":"target", "content_hash":"revision-a",
             "policy_version":CURRENT_PRIOR_POLICY_VERSION, "useful":0, "judged":25},
            {"skill_id":"decoy", "content_hash":"revision-b",
             "policy_version":CURRENT_PRIOR_POLICY_VERSION, "useful":25, "judged":25}
        ], "by_phase":[]
    });
    let mut judgments = Vec::new();
    let mut bindings = Vec::new();
    let training = artifact["cases"][0].clone();
    for index in 0..25 {
        let case_id = format!("prior-training-{index}");
        let event_id = format!("prior-event-{index}");
        let mut source = training.clone();
        source["case_id"] = json!(case_id);
        source["family_id"] = json!(case_id);
        artifact["cases"].as_array_mut().unwrap().push(source);
        bindings.push(json!({"event_id":event_id, "case_id":case_id, "family_id":case_id}));
        for (skill, hash, useful) in [
            ("target", "revision-a", true),
            ("decoy", "revision-b", false),
        ] {
            judgments.push(json!({
                "event_id":event_id, "skill_id":skill, "content_hash":hash,
                "policy_version":CURRENT_PRIOR_POLICY_VERSION, "useful":useful,
                "label_source":"independent_judgment", "judged_at_unix_ms":110
            }));
        }
    }
    artifact["training_judgments"] = json!(judgments);
    artifact["training_case_bindings"] = json!(bindings);
    artifact
}

#[test]
fn prior_only_improvement_compares_separate_frozen_snapshots_and_checks_the_active_one() {
    let artifact = prior_artifact();
    let report = evaluate(&artifact);
    assert!(report.promotable);
    assert_eq!(report.selected_policy, report.baseline_policy);
    assert_ne!(report.selected_prior_digest, report.baseline_prior_digest);
    assert_eq!(report.baseline_validation.total_loss, 2);
    assert_eq!(report.selected_validation.total_loss, 0);
    assert_eq!(report.baseline_holdout.total_loss, 2);
    assert_eq!(report.selected_holdout.total_loss, 0);

    let home = support::private_store_dir("calibration-frozen-priors");
    let config = home.join("config.toml");
    let state = home.join("state");
    set_policy(&config, &report.baseline_policy);
    // Having the expected scalar settings does not prove the active learned
    // evidence is the baseline evaluated by this report.
    let before = fs::read(&config).unwrap();
    let error = apply_calibrated_policy(report.clone(), &config, &state).unwrap_err();
    assert!(error.to_string().contains("active learned priors differ"));
    assert_eq!(fs::read(&config).unwrap(), before);

    let frozen: SerializedPriorSnapshot =
        serde_json::from_value(artifact["baseline_prior_snapshot"].clone()).unwrap();
    let baseline = PriorSnapshot::from_serialized(frozen).unwrap();
    save_active_prior_snapshot(&state, &baseline).unwrap();
    let applied = apply_calibrated_policy(report, &config, &state).unwrap();
    assert_ne!(
        load_active_prior_snapshot(&state)
            .unwrap()
            .unwrap()
            .to_serialized(),
        baseline.to_serialized()
    );
    rollback_managed_policy(&applied.revision_id, true, &config, &state).unwrap();
    assert_eq!(
        load_active_prior_snapshot(&state)
            .unwrap()
            .unwrap()
            .to_serialized(),
        baseline.to_serialized()
    );
}

#[test]
fn retaining_the_learned_baseline_reports_its_own_prior_cutoff() {
    let mut artifact = prior_artifact();
    // The active snapshot already makes the same correct decisions as the
    // newly fitted evidence. Validation ties retain the exact frozen baseline.
    artifact["baseline_prior_snapshot"]["pooled"][0]["useful"] = json!(25);
    artifact["baseline_prior_snapshot"]["pooled"][1]["useful"] = json!(0);
    let report = evaluate(&artifact);
    assert!(!report.promotable);
    assert_eq!(report.selected_prior_digest, report.baseline_prior_digest);
    assert_eq!(report.prior_training_evidence.judgments_used, 50);
    assert_eq!(report.prior_as_of_unix_ms, 50);
    assert_eq!(report.prior_snapshot.unwrap().as_of_unix_ms, 50);
}

#[test]
fn threshold_only_recalibration_can_keep_the_frozen_active_priors() {
    let mut artifact = prior_artifact();
    artifact["training_judgments"] = json!([]);
    artifact["training_case_bindings"] = json!([]);
    artifact["baseline_prior_snapshot"]["pooled"][0]["useful"] = json!(25);
    artifact["baseline_prior_snapshot"]["pooled"][1]["useful"] = json!(0);
    artifact["candidate_policies"][0]["gate_threshold"] = json!(0.45);
    for case in artifact["cases"].as_array_mut().unwrap() {
        if case["acceptable_skills"].as_array().unwrap().is_empty() {
            case["needs_skill_gate"] = json!(0.4);
        }
    }
    let report = evaluate(&artifact);
    assert!(report.promotable);
    assert_eq!(report.selected_policy.gate_threshold, 0.45);
    assert_eq!(report.selected_policy.w_prior, 0.5);
    assert_eq!(report.selected_prior_digest, report.baseline_prior_digest);
    assert_eq!(report.prior_training_evidence.judgments_used, 0);
    assert_eq!(report.prior_as_of_unix_ms, 50);
    assert_eq!(report.selected_holdout.total_loss, 0);
}

#[test]
fn missing_future_foreign_and_inactive_baseline_priors_are_rejected() {
    for mutation in 0..4 {
        let mut artifact = prior_artifact();
        match mutation {
            0 => {
                artifact
                    .as_object_mut()
                    .unwrap()
                    .remove("baseline_prior_snapshot");
            }
            1 => {
                artifact["baseline_prior_snapshot"]["as_of_unix_ms"] = json!(200);
            }
            2 => {
                artifact["baseline_prior_snapshot"]["pooled"][0]["policy_version"] =
                    json!("foreign");
            }
            3 => {
                artifact["baseline_policy"]["w_prior"] = json!(0.0);
            }
            _ => unreachable!(),
        }
        assert!(
            run_calibration_from_bytes(&serde_json::to_vec(&artifact).unwrap()).is_err(),
            "mutation {mutation}"
        );
    }
}
