use super::*;
use crate::learning::{
    CalibrationReport, apply_calibrated_policy_with_context, preview_calibration_configuration,
    read_managed_policy_from_toml, read_policy_revision, rollback_managed_policy_with_context,
    run_calibration_from_bytes,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn context() -> CalibrationApplyContext {
    CalibrationApplyContext {
        project: Vec::new(),
        environment: Vec::new(),
        project_file: None,
    }
}

fn workspace() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "sr-calibration-activation-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    for dir in [".sr", "user", "state"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(dir))
            .unwrap();
    }
    private_write(
        &root.join("user/config.toml"),
        "[network]\nenabled = false\n",
    );
    fs::canonicalize(root).unwrap()
}

fn private_write(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn report(top: u32) -> CalibrationReport {
    let baseline = ManagedRankingPolicy {
        top_k: top,
        ..ManagedRankingPolicy::BASELINE
    };
    let selected = ManagedRankingPolicy {
        gate_threshold: 0.35,
        ..baseline.clone()
    };
    let mut cases = Vec::new();
    for (split, timestamp) in [("training", 100), ("validation", 200), ("holdout", 300)] {
        for (name, gate, acceptable, near_miss) in [
            ("positive", 0.8, vec!["target"], false),
            ("negative", 0.32, vec![], false),
            ("near", 0.33, vec![], true),
        ] {
            cases.push(json!({
                "case_id":format!("{split}-{name}"), "family_id":format!("{split}-{name}"),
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
    let artifact = json!({
        "schema_version":3, "policy_version":"v1", "min_split_cases":3,
        "inference_identity":{
            "provider":"typesafe", "requested_model":"jev-latest",
            "returned_models":{"wide":"fixture-wide", "rerank":"fixture-rerank"}
        },
        "baseline_policy":baseline, "candidate_policies":[selected], "cases":cases
    });
    let report = run_calibration_from_bytes(&serde_json::to_vec(&artifact).unwrap()).unwrap();
    assert!(report.promotable, "{}", report.promotion_reason);
    report
}

#[test]
fn equal_project_values_can_mask_every_selected_managed_field() {
    let baseline = ManagedRankingPolicy::BASELINE;
    for (key, value, selected) in [
        (
            "ranking.gate",
            RawValue::Float(0.3),
            ManagedRankingPolicy {
                gate_threshold: 0.35,
                ..baseline.clone()
            },
        ),
        (
            "ranking.fits",
            RawValue::Float(0.3),
            ManagedRankingPolicy {
                fit_threshold: 0.4,
                ..baseline.clone()
            },
        ),
        (
            "ranking.w_fit",
            RawValue::Float(1.0),
            ManagedRankingPolicy {
                w_fit: 1.2,
                ..baseline.clone()
            },
        ),
        (
            "ranking.w_prior",
            RawValue::Float(0.0),
            ManagedRankingPolicy {
                w_prior: 0.2,
                ..baseline.clone()
            },
        ),
        (
            "ranking.w_phase",
            RawValue::Float(0.0),
            ManagedRankingPolicy {
                w_phase: 0.2,
                ..baseline.clone()
            },
        ),
        (
            "ranking.top",
            RawValue::Integer(5),
            ManagedRankingPolicy {
                top_k: 3,
                ..baseline.clone()
            },
        ),
        (
            "ranking.shortlist",
            RawValue::Integer(8),
            ManagedRankingPolicy {
                shortlist_m: 9,
                ..baseline.clone()
            },
        ),
    ] {
        let mut scope = context();
        scope.project.push((key.into(), value));
        scope.require_baseline(&baseline, &baseline).unwrap();
        let error = scope.require_selected(&selected).unwrap_err().to_string();
        assert!(error.contains(key) && error.contains("project"), "{error}");
    }
}

#[test]
fn environment_precedence_masks_changes_and_retains_supplied_snapshot() {
    let baseline = ManagedRankingPolicy::BASELINE;
    for (name, value, selected, key) in [
        (
            "SR_GATE",
            "0.30",
            ManagedRankingPolicy {
                gate_threshold: 0.35,
                ..baseline.clone()
            },
            "ranking.gate",
        ),
        (
            "SR_FITS",
            "0.30",
            ManagedRankingPolicy {
                fit_threshold: 0.4,
                ..baseline.clone()
            },
            "ranking.fits",
        ),
        (
            "SR_TOP",
            "5",
            ManagedRankingPolicy {
                top_k: 3,
                ..baseline.clone()
            },
            "ranking.top",
        ),
        (
            "SR_SHORTLIST",
            "8",
            ManagedRankingPolicy {
                shortlist_m: 9,
                ..baseline.clone()
            },
            "ranking.shortlist",
        ),
    ] {
        let mut scope = context();
        scope.environment.push((name.into(), value.into()));
        let error = scope.require_selected(&selected).unwrap_err().to_string();
        assert!(
            error.contains(key) && error.contains("environment"),
            "{error}"
        );
    }
    let mut scope = context();
    scope
        .project
        .push(("ranking.gate".into(), RawValue::Float(0.3)));
    scope.environment.push(("SR_GATE".into(), "0.35".into()));
    let selected = ManagedRankingPolicy {
        gate_threshold: 0.35,
        ..baseline.clone()
    };
    scope.require_selected(&selected).unwrap();
    assert!(scope.require_baseline(&baseline, &baseline).is_err());
}

#[test]
fn scoped_apply_uses_effective_baseline_and_rollback_preserves_user_values() {
    let root = workspace();
    let project = "[ranking]\ntop = 3\n";
    private_write(&root.join(".sr/config.toml"), project);
    let scope = context().with_project(
        root.clone(),
        vec![("ranking.top".into(), RawValue::Integer(3))],
        Some(ContentHash::from_bytes(project.as_bytes())),
    );
    let config = root.join("user/config.toml");
    let state = root.join("state");
    let evaluated = report(3);
    preview_calibration_configuration(&evaluated, &config, &state, &scope).unwrap();
    let applied = apply_calibrated_policy_with_context(evaluated, &config, &state, &scope).unwrap();
    assert_eq!(
        read_managed_policy_from_toml(&config).unwrap().1,
        applied.selected_policy
    );
    let receipt = read_policy_revision(&applied.revision_id, &state)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.previous_policy.top_k, 5);
    assert_eq!(receipt.applied_policy.top_k, 3);
    let retried =
        apply_calibrated_policy_with_context(applied.clone(), &config, &state, &scope).unwrap();
    assert!(retried.applied);
    let rolled_back =
        rollback_managed_policy_with_context(&applied.revision_id, true, &config, &state, &scope)
            .unwrap();
    assert_eq!(rolled_back.managed_scope, "trusted_user");
    assert_eq!(rolled_back.restored_policy.top_k, 5);
    assert_eq!(rolled_back.restored_effective_policy.unwrap().top_k, 3);
    assert_eq!(read_managed_policy_from_toml(&config).unwrap().1.top_k, 5);
    assert_eq!(
        fs::read_to_string(root.join(".sr/config.toml")).unwrap(),
        project
    );
}

#[test]
fn masking_refuses_apply_and_preview_before_any_receipt_or_prior_is_written() {
    let root = workspace();
    let config = root.join("user/config.toml");
    let state = root.join("state");
    let original = fs::read(&config).unwrap();
    let mut scope = context();
    scope
        .project
        .push(("ranking.gate".into(), RawValue::Float(0.3)));
    let evaluated = report(5);
    assert!(preview_calibration_configuration(&evaluated, &config, &state, &scope).is_err());
    assert!(!config.with_extension("toml.sr-policy-lock").exists());
    let error =
        apply_calibrated_policy_with_context(evaluated, &config, &state, &scope).unwrap_err();
    assert!(error.to_string().contains("ranking.gate (project)"));
    assert_eq!(fs::read(&config).unwrap(), original);
    assert!(!state.join("policy-revisions").exists());
    assert!(!state.join("prior_snapshot.json").exists());
}

#[test]
fn changed_or_new_project_file_refuses_publication_before_receipts() {
    for previously_present in [false, true] {
        let root = workspace();
        let project_path = root.join(".sr/config.toml");
        let old = "[ranking]\ntop = 5\n";
        if previously_present {
            private_write(&project_path, old);
        }
        let scope = context().with_project(
            root.clone(),
            Vec::new(),
            previously_present.then(|| ContentHash::from_bytes(old.as_bytes())),
        );
        private_write(&project_path, "[ranking]\ntop = 3\n");
        let config = root.join("user/config.toml");
        let original = fs::read(&config).unwrap();
        let state = root.join("state");
        let error =
            apply_calibrated_policy_with_context(report(5), &config, &state, &scope).unwrap_err();
        assert!(error.to_string().contains("project configuration changed"));
        assert_eq!(fs::read(&config).unwrap(), original);
        assert!(!state.join("policy-revisions").exists());
        assert!(!state.join("prior_snapshot.json").exists());
    }
}

#[test]
fn retry_rechecks_masks_and_rollback_reports_effective_overrides() {
    let root = workspace();
    let config = root.join("user/config.toml");
    let state = root.join("state");
    let applied =
        apply_calibrated_policy_with_context(report(5), &config, &state, &context()).unwrap();
    let original = fs::read(&config).unwrap();
    let receipt_path = state
        .join("policy-revisions")
        .join(format!("{}.json", applied.revision_id));
    let receipt = fs::read(&receipt_path).unwrap();
    let prior = fs::read(state.join("prior_snapshot.json")).ok();
    let mut masked = context();
    masked.environment.push(("SR_GATE".into(), "0.8".into()));
    assert!(
        apply_calibrated_policy_with_context(applied.clone(), &config, &state, &masked).is_err()
    );
    assert_eq!(fs::read(&config).unwrap(), original);
    assert_eq!(fs::read(&receipt_path).unwrap(), receipt);
    assert_eq!(fs::read(state.join("prior_snapshot.json")).ok(), prior);
    let rollback =
        rollback_managed_policy_with_context(&applied.revision_id, false, &config, &state, &masked)
            .unwrap();
    assert_eq!(rollback.restored_policy.gate_threshold, 0.3);
    assert_eq!(
        rollback.restored_effective_policy.unwrap().gate_threshold,
        0.8
    );
    masked.environment = vec![("SR_GATE".into(), "invalid".into())];
    let rollback =
        rollback_managed_policy_with_context(&applied.revision_id, true, &config, &state, &masked)
            .unwrap();
    assert!(rollback.applied);
    assert!(rollback.restored_effective_policy.is_none());
    assert!(rollback.effective_configuration_error.is_some());
    assert_eq!(
        read_managed_policy_from_toml(&config).unwrap().1,
        ManagedRankingPolicy::BASELINE
    );
}
