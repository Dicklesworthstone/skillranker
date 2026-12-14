#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Policy retries preserve immutable rollback history and recover only exact
//! recorded states across the separate configuration/prior file replacements.

mod support;

use serde_json::{Value, json};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, CalibrationReport, LearningError, ManagedRankingPolicy,
    PolicyRevisionRecord, PooledPriorCell, PriorSnapshot, SerializedPriorSnapshot,
    apply_calibrated_policy, load_active_prior_snapshot, read_managed_policy_from_toml,
    rollback_managed_policy, run_calibration_from_bytes, save_active_prior_snapshot,
};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ORIGINAL: &str =
    "# Original user configuration\n[network]\nenabled = false\n[hook]\nmode = \"shadow\"\n";

fn artifact() -> Value {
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
    let judgments: Vec<_> = (0..25)
        .map(|index| {
            json!({
                "event_id":format!("judgment-{index}"), "skill_id":"target",
                "content_hash":"revision-a", "policy_version":CURRENT_PRIOR_POLICY_VERSION,
                "useful":true, "label_source":"independent_judgment", "judged_at_unix_ms":10
            })
        })
        .collect();
    let bindings: Vec<_> = (0..25)
        .map(|index| {
            let case_id = format!("prior-source-{index}");
            let family_id = format!("prior-family-{index}");
            let mut source = cases[0].clone();
            source["case_id"] = json!(case_id);
            source["family_id"] = json!(family_id);
            source["timestamp_unix_ms"] = json!(5);
            cases.push(source);
            json!({
                "event_id":format!("judgment-{index}"), "case_id":case_id,
                "family_id":family_id
            })
        })
        .collect();
    let selected = ManagedRankingPolicy {
        gate_threshold: 0.35,
        w_prior: 0.5,
        ..ManagedRankingPolicy::BASELINE
    };
    json!({
        "schema_version":2, "policy_version":CURRENT_PRIOR_POLICY_VERSION,
        "inference_identity": {
            "provider":"typesafe", "requested_model":"jev-latest",
            "returned_models":{"wide":"jev-wide-fixture", "rerank":"jev-rerank-fixture"}
        },
        "min_split_cases":3, "training_judgments":judgments,
        "training_case_bindings":bindings,
        "candidate_policies":[selected], "cases":cases
    })
}

fn report() -> CalibrationReport {
    let report = run_calibration_from_bytes(&serde_json::to_vec(&artifact()).unwrap()).unwrap();
    assert!(report.promotable);
    report
}

fn prior(name: &str) -> PriorSnapshot {
    PriorSnapshot::from_serialized(SerializedPriorSnapshot {
        schema_version: 1,
        as_of_unix_ms: 5,
        pooled: vec![PooledPriorCell {
            skill_id: name.into(),
            content_hash: "historical-revision".into(),
            policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
            useful: 3,
            judged: 10,
        }],
        by_phase: Vec::new(),
    })
    .unwrap()
}

struct Home {
    root: PathBuf,
    config: PathBuf,
    state: PathBuf,
}

impl Home {
    fn new(label: &str) -> Self {
        let root = support::private_store_dir(label);
        for directory in [
            root.join("config"),
            root.join("config/sr"),
            root.join("state"),
        ] {
            fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
        }
        let home = Self {
            config: root.join("config/sr/config.toml"),
            state: root.join("state"),
            root,
        };
        private_write(&home.config, ORIGINAL.as_bytes());
        home
    }

    fn revision(&self, report: &CalibrationReport) -> PathBuf {
        self.state
            .join("policy-revisions")
            .join(format!("{}.json", report.revision_id))
    }

    fn backup(&self, report: &CalibrationReport) -> PathBuf {
        self.state
            .join("policy-revisions")
            .join(format!("{}.bak.toml", report.revision_id))
    }

    fn active(&self) -> Option<SerializedPriorSnapshot> {
        load_active_prior_snapshot(&self.state)
            .unwrap()
            .map(|snapshot| snapshot.to_serialized())
    }

    fn calibrate(&self, artifact: &Value, environment: &[(&str, &str)], apply: bool) -> Output {
        let evaluation = self.root.join("calibration.json");
        private_write(&evaluation, &serde_json::to_vec(artifact).unwrap());
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .current_dir(&self.root)
            .args(["calibrate", "--evaluation"])
            .arg(&evaluation)
            .arg("--dir")
            .arg(&self.state)
            .arg("--json");
        for (key, value) in environment {
            command.env(key, value);
        }
        if apply {
            command.arg("--apply");
        }
        command.output().unwrap()
    }
}

fn private_write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn set_policy(path: &Path, policy: &ManagedRankingPolicy) {
    let mut table: toml::Table = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let mut ranking = toml::Table::new();
    for (key, value) in [
        ("gate", policy.gate_threshold),
        ("fits", policy.fit_threshold),
        ("w_fit", policy.w_fit),
        ("w_prior", policy.w_prior),
        ("w_phase", policy.w_phase),
    ] {
        ranking.insert(key.into(), toml::Value::Float(value));
    }
    ranking.insert("top".into(), toml::Value::Integer(policy.top_k.into()));
    ranking.insert(
        "shortlist".into(),
        toml::Value::Integer(policy.shortlist_m.into()),
    );
    table.insert("ranking".into(), toml::Value::Table(ranking));
    private_write(path, toml::to_string(&table).unwrap().as_bytes());
}

fn legacy_digest(policy: &ManagedRankingPolicy) -> String {
    let text = format!(
        "v1|gate={:.6}|fit={:.6}|w_fit={:.6}|w_prior={:.6}|w_phase={:.6}|k={}|m={}",
        policy.gate_threshold,
        policy.fit_threshold,
        policy.w_fit,
        policy.w_prior,
        policy.w_phase,
        policy.top_k,
        policy.shortlist_m
    );
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

#[test]
fn missing_or_partial_inference_stays_descriptive_and_cannot_apply_without_a_monitor() {
    for scenario in ["missing", "no-replies", "wide-only", "rerank-only"] {
        let home = Home::new(&format!("learning-unbound-inference-{scenario}"));
        let mut value = artifact();
        match scenario {
            "missing" => {
                value.as_object_mut().unwrap().remove("inference_identity");
            }
            "no-replies" => value["inference_identity"]["returned_models"] = json!({}),
            "wide-only" => {
                value["inference_identity"]["returned_models"]
                    .as_object_mut()
                    .unwrap()
                    .remove("rerank");
            }
            "rerank-only" => {
                value["inference_identity"]["returned_models"]
                    .as_object_mut()
                    .unwrap()
                    .remove("wide");
            }
            _ => unreachable!(),
        }
        let mut evaluated =
            run_calibration_from_bytes(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(evaluated.selected_holdout.mean_loss < evaluated.baseline_holdout.mean_loss);
        assert!(!evaluated.promotable);
        assert_eq!(
            evaluated.promotion_reason,
            "inference_identity_not_established"
        );
        // The effectful API validates actual evidence, not a mutable display flag.
        evaluated.promotable = true;
        assert!(matches!(
            apply_calibrated_policy(evaluated.clone(), &home.config, &home.state),
            Err(LearningError::NotPromotable(_))
        ));
        let preview = home.calibrate(&value, &[], false);
        assert!(preview.status.success());
        let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
        assert_eq!(preview["promotable"], false);
        let attempted = home.calibrate(&value, &[], true);
        assert_eq!(attempted.status.code(), Some(2));
        assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL);
        assert!(!home.state.join("policy-revisions").exists());
        assert!(home.active().is_none());
    }
}

#[test]
fn promotion_resolves_provider_defaults_and_records_the_matching_inference_identity() {
    for (name, provider, model, configuration) in [
        ("built-in", "typesafe", "jev-latest", "".to_owned()),
        (
            "explicit-typesafe",
            "typesafe",
            "jev-latest",
            "[provider]\nkind = \"typesafe\"\nmodel = \"jev-latest\"\n".to_owned(),
        ),
        (
            "custom-model",
            "typesafe",
            "jev-evaluated-model",
            "[provider]\nmodel = \"jev-evaluated-model\"\n".to_owned(),
        ),
        (
            "cloudflare-default",
            "cloudflare",
            skillranker::config::DEFAULT_CLOUDFLARE_MODEL,
            "[provider]\nkind = \"cloudflare\"\n".to_owned(),
        ),
    ] {
        let home = Home::new(&format!("learning-route-matching-{name}"));
        private_write(
            &home.config,
            format!("{ORIGINAL}{configuration}").as_bytes(),
        );
        let mut value = artifact();
        value["inference_identity"]["provider"] = json!(provider);
        value["inference_identity"]["requested_model"] = json!(model);
        let evaluated = run_calibration_from_bytes(&serde_json::to_vec(&value).unwrap()).unwrap();
        let applied =
            apply_calibrated_policy(evaluated.clone(), &home.config, &home.state).unwrap();
        assert!(applied.applied);
        assert_eq!(applied.inference_identity, evaluated.inference_identity);
        assert_eq!(
            read_managed_policy_from_toml(&home.config).unwrap().1,
            evaluated.selected_policy
        );
        let receipt: PolicyRevisionRecord =
            serde_json::from_slice(&fs::read(home.revision(&evaluated)).unwrap()).unwrap();
        assert_eq!(receipt.inference_identity, evaluated.inference_identity);
        let retained = fs::read(home.revision(&evaluated)).unwrap();
        assert!(
            apply_calibrated_policy(evaluated.clone(), &home.config, &home.state)
                .unwrap()
                .applied
        );
        assert_eq!(fs::read(home.revision(&evaluated)).unwrap(), retained);
    }
}

#[test]
fn conflicting_or_invalid_active_inference_never_publishes_a_policy_or_prior() {
    for configuration in [
        "[provider]\nkind = \"cloudflare\"\n",
        "[provider]\nmodel = \"different-private-model\"\n",
        "[provider]\nkind = false\n",
        "[provider]\nkind = \"PRIVATE-INVALID-PROVIDER\"\n",
        "[provider]\nmodel = 3\n",
        "[provider]\nmode = \"PRIVATE-MISSPELLED-MODEL\"\n",
        "[provider]\nkind = \"cloudflare\"\nmodel = \"jev-latest\"\n",
    ] {
        let home = Home::new("learning-route-conflict");
        let evaluated = report();
        let original = format!("{ORIGINAL}{configuration}");
        private_write(&home.config, original.as_bytes());
        save_active_prior_snapshot(&home.state, &prior("retained-history")).unwrap();
        let prior_bytes = fs::read(home.state.join("prior_snapshot.json")).unwrap();
        let error =
            apply_calibrated_policy(evaluated.clone(), &home.config, &home.state).unwrap_err();
        assert!(matches!(error, LearningError::PolicyConflict(_)), "{error}");
        assert!(!error.to_string().contains("PRIVATE-"));
        assert!(!error.to_string().contains("different-private-model"));
        assert_eq!(fs::read_to_string(&home.config).unwrap(), original);
        assert_eq!(
            fs::read(home.state.join("prior_snapshot.json")).unwrap(),
            prior_bytes
        );
        assert!(!home.state.join("policy-revisions").exists());
    }
}

#[test]
fn apply_cli_honors_routing_environment_without_changing_provider_settings() {
    for scenario in [
        "provider-conflict",
        "model-conflict",
        "invalid-provider",
        "invalid-model",
        "matching-model",
        "matching-cloudflare-default",
        "environment-overrides-file",
    ] {
        let home = Home::new(&format!("learning-route-environment-{scenario}"));
        let mut value = artifact();
        let environment = match scenario {
            "provider-conflict" => vec![("SR_PROVIDER", "cloudflare")],
            "model-conflict" => vec![("SR_MODEL", "jev-private-other")],
            "invalid-provider" => vec![("SR_PROVIDER", "PRIVATE-INVALID-PROVIDER")],
            "invalid-model" => vec![("SR_MODEL", "PRIVATE-MODEL\nINVALID")],
            "matching-model" => {
                value["inference_identity"]["requested_model"] = json!("jev-bound-environment");
                vec![("SR_MODEL", "jev-bound-environment")]
            }
            "matching-cloudflare-default" => {
                value["inference_identity"]["provider"] = json!("cloudflare");
                value["inference_identity"]["requested_model"] =
                    json!(skillranker::config::DEFAULT_CLOUDFLARE_MODEL);
                vec![("SR_PROVIDER", "cloudflare")]
            }
            "environment-overrides-file" => {
                private_write(
                    &home.config,
                    format!("{ORIGINAL}[provider]\nkind = \"cloudflare\"\n").as_bytes(),
                );
                vec![("SR_PROVIDER", "typesafe")]
            }
            _ => unreachable!(),
        };
        let config = fs::read(&home.config).unwrap();
        let output = home.calibrate(&value, &environment, true);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let success = scenario.starts_with("matching-") || scenario == "environment-overrides-file";
        assert_eq!(
            output.status.code(),
            Some(if success { 0 } else { 2 }),
            "{scenario}: {stdout} {stderr}"
        );
        assert!(!stdout.contains("PRIVATE-"));
        assert!(!stderr.contains("PRIVATE-"));
        if success {
            let applied: CalibrationReport = serde_json::from_slice(&output.stdout).unwrap();
            assert!(applied.applied);
            let before: toml::Table =
                toml::from_str(std::str::from_utf8(&config).unwrap()).unwrap();
            let after: toml::Table =
                toml::from_str(&fs::read_to_string(&home.config).unwrap()).unwrap();
            assert_eq!(after.get("provider"), before.get("provider"));
            assert!(home.revision(&applied).exists());
        } else {
            assert_eq!(fs::read(&home.config).unwrap(), config);
            assert!(!home.state.join("policy-revisions").exists());
            assert!(home.active().is_none());
        }
    }
}

#[test]
fn retries_recheck_current_route_and_the_recorded_observed_model_evidence() {
    let home = Home::new("learning-route-retry");
    let evaluated = report();
    apply_calibrated_policy(evaluated.clone(), &home.config, &home.state).unwrap();
    let original = fs::read(&home.config).unwrap();
    let receipt = fs::read(home.revision(&evaluated)).unwrap();
    let prior_bytes = fs::read(home.state.join("prior_snapshot.json")).unwrap();
    let changed = format!(
        "{}\n[provider]\nmodel = \"jev-next-route\"\n",
        String::from_utf8_lossy(&original)
    );
    private_write(&home.config, changed.as_bytes());
    assert!(matches!(
        apply_calibrated_policy(evaluated.clone(), &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert_eq!(fs::read_to_string(&home.config).unwrap(), changed);
    private_write(&home.config, &original);
    let mut changed_evidence = evaluated.clone();
    changed_evidence
        .inference_identity
        .as_mut()
        .unwrap()
        .returned_models
        .insert("wide".into(), "another-observed-model".into());
    assert!(matches!(
        apply_calibrated_policy(changed_evidence, &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert_eq!(fs::read(&home.config).unwrap(), original);
    assert_eq!(fs::read(home.revision(&evaluated)).unwrap(), receipt);
    assert_eq!(
        fs::read(home.state.join("prior_snapshot.json")).unwrap(),
        prior_bytes
    );
    assert!(
        apply_calibrated_policy(evaluated.clone(), &home.config, &home.state)
            .unwrap()
            .applied
    );
}

#[test]
fn old_unbound_revision_remains_rollbackable_but_cannot_be_reapplied() {
    let home = Home::new("learning-unbound-revision");
    let evaluated = report();
    apply_calibrated_policy(evaluated.clone(), &home.config, &home.state).unwrap();
    let path = home.revision(&evaluated);
    let mut legacy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("inference_identity");
    let legacy = serde_json::to_vec(&legacy).unwrap();
    private_write(&path, &legacy);
    let config = fs::read(&home.config).unwrap();
    let prior_bytes = fs::read(home.state.join("prior_snapshot.json")).unwrap();
    assert!(matches!(
        apply_calibrated_policy(evaluated.clone(), &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert_eq!(fs::read(&home.config).unwrap(), config);
    assert_eq!(
        fs::read(home.state.join("prior_snapshot.json")).unwrap(),
        prior_bytes
    );
    assert_eq!(fs::read(&path).unwrap(), legacy);
    assert!(
        rollback_managed_policy(&evaluated.revision_id, true, &home.config, &home.state)
            .unwrap()
            .applied
    );
    assert_eq!(
        read_managed_policy_from_toml(&home.config).unwrap().1,
        ManagedRankingPolicy::BASELINE
    );
}

#[test]
fn a_bound_monitor_requires_the_actual_learned_prior_not_only_equal_policy_scalars() {
    use skillranker::learning::{
        MONITOR_ENDPOINT, MONITOR_UNIT_DEFINITION, MonitorCohort, MonitorLedgerState,
        save_monitor_state,
    };

    let evaluated = report();
    assert!(evaluated.selected_policy.w_prior > 0.0);
    assert!(evaluated.baseline_prior_digest.is_none());
    assert!(evaluated.selected_prior_digest.is_some());
    for scenario in ["matching", "missing", "forged", "changed-evidence"] {
        let home = Home::new(&format!("learning-monitor-prior-{scenario}"));
        let previous = prior("inactive-baseline-history");
        save_active_prior_snapshot(&home.state, &previous).unwrap();
        let mut cohort = MonitorCohort {
            endpoint: MONITOR_ENDPOINT.into(),
            unit_definition: MONITOR_UNIT_DEFINITION.into(),
            rubric_id: "prospective-harm-rubric".into(),
            baseline_id: "frozen-control".into(),
            baseline_policy: evaluated.baseline_policy.clone(),
            policy: evaluated.selected_policy.clone(),
            baseline_prior_digest: evaluated.baseline_prior_digest.clone(),
            policy_prior_digest: evaluated.selected_prior_digest.clone(),
            policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
            model_id: "frozen-fixture-model".into(),
            inference_identity: evaluated.inference_identity.clone(),
            population_id: "prospective-task-population".into(),
            schedule_id: "frozen-family-order".into(),
            adjudication_policy_id: "frozen-deadlines-and-rubric".into(),
        };
        let mut submitted = evaluated.clone();
        match scenario {
            "matching" => {
                // Compatibility: report metadata is informative. Apply must
                // recover the exported identity from the actual snapshot.
                submitted.selected_prior_digest = None;
            }
            "missing" => cohort.policy_prior_digest = None,
            "forged" => {
                let false_digest = "0".repeat(64);
                assert_ne!(
                    evaluated.selected_prior_digest.as_ref(),
                    Some(&false_digest)
                );
                cohort.policy_prior_digest = Some(false_digest.clone());
                submitted.selected_prior_digest = Some(false_digest);
            }
            "changed-evidence" => {
                // The scalar policy and even the supplied report digest stay
                // fixed while the learned evidence changes underneath them.
                let snapshot = submitted.prior_snapshot.as_mut().unwrap();
                assert!(snapshot.pooled[0].useful > 0);
                snapshot.pooled[0].useful -= 1;
                assert_eq!(submitted.selected_policy, evaluated.selected_policy);
                assert_eq!(
                    submitted.selected_prior_digest,
                    evaluated.selected_prior_digest
                );
            }
            _ => unreachable!(),
        }
        let monitor = MonitorLedgerState::initialize_for_cohort(
            0.05,
            0.03,
            vec!["future-task-family".into()],
            cohort,
        )
        .unwrap();
        let monitor_path = home.state.join("monitor_state.json");
        save_monitor_state(&monitor_path, &monitor).unwrap();
        let monitor_bytes = fs::read(&monitor_path).unwrap();
        let config_bytes = fs::read(&home.config).unwrap();
        let prior_bytes = fs::read(home.state.join("prior_snapshot.json")).unwrap();

        let outcome = apply_calibrated_policy(submitted, &home.config, &home.state);
        if scenario == "matching" {
            let applied = outcome.unwrap();
            assert!(applied.applied);
            assert_eq!(
                applied.selected_prior_digest,
                evaluated.selected_prior_digest
            );
            assert_eq!(home.active(), evaluated.prior_snapshot);
            assert!(home.revision(&evaluated).exists());
        } else {
            assert!(
                matches!(outcome, Err(LearningError::NotPromotable(reason)) if reason.contains("learned-prior")),
                "{scenario} must fail before policy publication"
            );
            assert_eq!(fs::read(&home.config).unwrap(), config_bytes);
            assert_eq!(
                fs::read(home.state.join("prior_snapshot.json")).unwrap(),
                prior_bytes
            );
            assert!(!home.revision(&evaluated).exists());
            assert!(!home.backup(&evaluated).exists());
        }
        assert_eq!(fs::read(monitor_path).unwrap(), monitor_bytes);
    }
}

#[test]
fn repeated_apply_preserves_original_history_and_restores_inactive_previous_priors() {
    let home = Home::new("learning-reapply");
    let report = report();
    let previous_prior = prior("previous");
    save_active_prior_snapshot(&home.state, &previous_prior).unwrap();
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    let receipt = fs::read(home.revision(&report)).unwrap();
    let backup = fs::read(home.backup(&report)).unwrap();
    assert_eq!(backup, ORIGINAL.as_bytes());
    let current = fs::read_to_string(&home.config)
        .unwrap()
        .replace("enabled = false", "enabled = true");
    private_write(&home.config, current.as_bytes());
    let prior_bytes = fs::read(home.state.join("prior_snapshot.json")).unwrap();

    let repeated = apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    assert!(repeated.applied);
    assert_eq!(fs::read(home.revision(&report)).unwrap(), receipt);
    assert_eq!(fs::read(home.backup(&report)).unwrap(), backup);
    assert_eq!(fs::read_to_string(&home.config).unwrap(), current);
    assert_eq!(
        fs::read(home.state.join("prior_snapshot.json")).unwrap(),
        prior_bytes
    );

    rollback_managed_policy(&report.revision_id, true, &home.config, &home.state).unwrap();
    let (table, policy) = read_managed_policy_from_toml(&home.config).unwrap();
    assert_eq!(policy, ManagedRankingPolicy::BASELINE);
    assert_eq!(table["network"]["enabled"].as_bool(), Some(true));
    assert_eq!(home.active(), Some(previous_prior.to_serialized()));
    assert_eq!(fs::read(home.revision(&report)).unwrap(), receipt);
}

#[test]
fn legacy_receipts_remain_rollbackable_but_cannot_hide_scalar_conflicts() {
    let home = Home::new("learning-legacy-digest");
    let report = report();
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    let path = home.revision(&report);
    let mut record: PolicyRevisionRecord =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record.expected_managed_digest = legacy_digest(&record.applied_policy);
    private_write(&path, &serde_json::to_vec(&record).unwrap());
    let mut edited = report.selected_policy.clone();
    edited.gate_threshold += 0.000_000_1;
    assert_eq!(
        legacy_digest(&edited),
        legacy_digest(&report.selected_policy)
    );
    assert_ne!(edited.digest(), report.selected_policy.digest());
    set_policy(&home.config, &edited);
    let config = fs::read(&home.config).unwrap();
    let prior = home.active();
    assert!(matches!(
        rollback_managed_policy(&report.revision_id, true, &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert!(matches!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert_eq!(fs::read(&home.config).unwrap(), config);
    assert_eq!(home.active(), prior);
    set_policy(&home.config, &report.selected_policy);
    rollback_managed_policy(&report.revision_id, true, &home.config, &home.state).unwrap();
    assert_eq!(
        read_managed_policy_from_toml(&home.config).unwrap().1,
        ManagedRankingPolicy::BASELINE
    );
}

#[test]
fn unrelated_prior_changes_refuse_apply_and_rollback_without_mutation() {
    let home = Home::new("learning-prior-conflict");
    let report = report();
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    save_active_prior_snapshot(&home.state, &prior("separate-update")).unwrap();
    let active = home.active();
    let config = fs::read(&home.config).unwrap();
    let receipt = fs::read(home.revision(&report)).unwrap();
    let backup = fs::read(home.backup(&report)).unwrap();
    assert!(matches!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert!(matches!(
        rollback_managed_policy(&report.revision_id, true, &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert_eq!(home.active(), active);
    assert_eq!(fs::read(&home.config).unwrap(), config);
    assert_eq!(fs::read(home.revision(&report)).unwrap(), receipt);
    assert_eq!(fs::read(home.backup(&report)).unwrap(), backup);
}

#[test]
fn interrupted_apply_and_rollback_recover_only_recorded_endpoints() {
    let home = Home::new("learning-endpoint-recovery");
    let report = report();
    let previous = prior("previous");
    save_active_prior_snapshot(&home.state, &previous).unwrap();
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    let receipt = fs::read(home.revision(&report)).unwrap();
    let applied_prior = home.active();
    // Configuration was replaced, then prior publication was interrupted.
    save_active_prior_snapshot(&home.state, &previous).unwrap();
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    assert_eq!(home.active(), applied_prior);
    save_active_prior_snapshot(&home.state, &previous).unwrap();
    rollback_managed_policy(&report.revision_id, true, &home.config, &home.state).unwrap();
    assert_eq!(home.active(), Some(previous.to_serialized()));
    // Reapply from the original endpoint reuses the original receipt.
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    // Rollback replaced configuration but did not yet restore the prior.
    set_policy(&home.config, &ManagedRankingPolicy::BASELINE);
    rollback_managed_policy(&report.revision_id, true, &home.config, &home.state).unwrap();
    assert_eq!(home.active(), Some(previous.to_serialized()));
    assert_eq!(fs::read(home.revision(&report)).unwrap(), receipt);
    assert!(matches!(
        rollback_managed_policy(&report.revision_id, true, &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
}

#[test]
fn failed_prior_publication_keeps_a_usable_rollback_receipt() {
    let home = Home::new("learning-prior-write-failure");
    let report = report();
    let obstruction = home.state.join(format!(
        ".prior_snapshot.json.sr-tmp-{}",
        std::process::id()
    ));
    fs::create_dir(&obstruction).unwrap();
    assert!(matches!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state),
        Err(LearningError::Storage(_))
    ));
    assert_eq!(
        read_managed_policy_from_toml(&home.config).unwrap().1,
        report.selected_policy
    );
    assert!(home.active().is_none());
    let receipt = fs::read(home.revision(&report)).unwrap();
    rollback_managed_policy(&report.revision_id, true, &home.config, &home.state).unwrap();
    assert_eq!(
        read_managed_policy_from_toml(&home.config).unwrap().1,
        ManagedRankingPolicy::BASELINE
    );
    fs::rename(obstruction, home.root.join("prior-write-obstruction")).unwrap();
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    assert!(home.active().is_some());
    assert_eq!(fs::read(home.revision(&report)).unwrap(), receipt);
}

#[test]
fn configuration_publication_failure_does_not_change_active_priors() {
    let home = Home::new("learning-config-write-failure");
    let report = report();
    let previous = prior("previous");
    save_active_prior_snapshot(&home.state, &previous).unwrap();
    let obstruction = home
        .config
        .parent()
        .unwrap()
        .join(format!(".config.toml.sr-tmp-{}", std::process::id()));
    fs::create_dir(&obstruction).unwrap();
    assert!(matches!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state),
        Err(LearningError::Storage(_))
    ));
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL);
    assert_eq!(home.active(), Some(previous.to_serialized()));
    let receipt = fs::read(home.revision(&report)).unwrap();
    fs::rename(obstruction, home.root.join("config-write-obstruction")).unwrap();
    apply_calibrated_policy(report.clone(), &home.config, &home.state).unwrap();
    assert_eq!(fs::read(home.revision(&report)).unwrap(), receipt);
}

#[test]
fn existing_backups_are_reused_only_when_identical_and_never_overwritten() {
    for identical in [false, true] {
        let home = Home::new("learning-backup-retry");
        let report = report();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(home.state.join("policy-revisions"))
            .unwrap();
        let bytes = if identical {
            ORIGINAL.as_bytes()
        } else {
            b"unrelated original configuration"
        };
        private_write(&home.backup(&report), bytes);
        let result = apply_calibrated_policy(report.clone(), &home.config, &home.state);
        if identical {
            assert!(result.unwrap().applied);
            assert!(home.revision(&report).exists());
        } else {
            assert!(matches!(result, Err(LearningError::PolicyConflict(_))));
            assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL);
            assert!(home.active().is_none());
            assert!(!home.revision(&report).exists());
        }
        assert_eq!(fs::read(home.backup(&report)).unwrap(), bytes);
    }
}

#[test]
fn rollback_preview_is_read_only_and_invalid_snapshot_never_changes_config() {
    let home = Home::new("learning-read-only-preview");
    let report = report();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(home.state.join("policy-revisions"))
        .unwrap();
    let mut record = PolicyRevisionRecord {
        schema_version: 1,
        revision_id: report.revision_id.clone(),
        evaluation_digest: report.evaluation_digest.clone(),
        inference_identity: None,
        previous_policy: ManagedRankingPolicy::BASELINE,
        applied_policy: report.selected_policy.clone(),
        expected_managed_digest: report.selected_policy.digest(),
        previous_prior_snapshot: None,
        applied_prior_snapshot: report.prior_snapshot.clone(),
    };
    private_write(
        &home.revision(&report),
        &serde_json::to_vec(&record).unwrap(),
    );
    set_policy(&home.config, &report.selected_policy);
    let active = PriorSnapshot::from_serialized(report.prior_snapshot.clone().unwrap()).unwrap();
    save_active_prior_snapshot(&home.state, &active).unwrap();
    let config = fs::read(&home.config).unwrap();
    let receipt = fs::read(home.revision(&report)).unwrap();
    let lock = home.config.with_extension("toml.sr-policy-lock");
    assert!(!lock.exists());
    assert!(
        !rollback_managed_policy(&report.revision_id, false, &home.config, &home.state)
            .unwrap()
            .applied
    );
    assert!(!lock.exists());
    assert_eq!(fs::read(&home.config).unwrap(), config);
    assert_eq!(fs::read(home.revision(&report)).unwrap(), receipt);
    assert_eq!(home.active(), Some(active.to_serialized()));
    let mut bad = prior("previous").to_serialized();
    bad.pooled[0].useful = bad.pooled[0].judged + 1;
    record.previous_prior_snapshot = Some(bad);
    private_write(
        &home.revision(&report),
        &serde_json::to_vec(&record).unwrap(),
    );
    assert!(rollback_managed_policy(&report.revision_id, true, &home.config, &home.state).is_err());
    assert_eq!(fs::read(&home.config).unwrap(), config);
    assert_eq!(home.active(), Some(active.to_serialized()));
}

#[test]
fn policy_lock_refuses_busy_or_symlink_targets_before_mutating_state() {
    let home = Home::new("learning-lock-busy");
    let report = report();
    let lock_path = home.config.with_extension("toml.sr-policy-lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
        .unwrap();
    let held = nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusiveNonblock).unwrap();
    assert!(matches!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert!(!home.revision(&report).exists());
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL);
    drop(held);
    assert!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state)
            .unwrap()
            .applied
    );

    let home = Home::new("learning-lock-symlink");
    let victim = home.root.join("untouched");
    private_write(&victim, b"untouched");
    std::os::unix::fs::symlink(&victim, home.config.with_extension("toml.sr-policy-lock")).unwrap();
    assert!(matches!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state),
        Err(LearningError::Storage(_))
    ));
    assert_eq!(fs::read(&victim).unwrap(), b"untouched");
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL);
    assert!(!home.revision(&report).exists());
}

#[test]
fn new_revision_cannot_replace_a_policy_missing_from_its_evaluation() {
    let home = Home::new("learning-unevaluated-active-policy");
    let active = ManagedRankingPolicy {
        gate_threshold: 0.35,
        ..ManagedRankingPolicy::BASELINE
    };
    let selected = ManagedRankingPolicy {
        gate_threshold: 0.45,
        ..ManagedRankingPolicy::BASELINE
    };
    let mut cases = Vec::new();
    for (split, timestamp) in [("training", 100), ("validation", 200), ("holdout", 300)] {
        for (name, gate, acceptable, near_miss) in [
            ("positive", 0.4, vec!["target"], false),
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
    let mut artifact = json!({
        "schema_version":2, "policy_version":CURRENT_PRIOR_POLICY_VERSION,
        "inference_identity":support::calibration_inference_identity(),
        "min_split_cases":3, "candidate_policies":[selected], "cases":cases
    });
    let report = run_calibration_from_bytes(&serde_json::to_vec(&artifact).unwrap()).unwrap();
    assert!(report.promotable);
    assert_eq!(report.baseline_validation.total_loss, 4);
    assert_eq!(report.selected_validation.total_loss, 1);
    // The already-active gate scores zero on exactly the same evidence.
    artifact["candidate_policies"] = json!([active]);
    let active_evaluation =
        run_calibration_from_bytes(&serde_json::to_vec(&artifact).unwrap()).unwrap();
    assert_eq!(active_evaluation.selected_validation.total_loss, 0);
    assert_eq!(active_evaluation.selected_policy, active);

    set_policy(&home.config, &active);
    save_active_prior_snapshot(&home.state, &prior("inactive-history")).unwrap();
    let config = fs::read(&home.config).unwrap();
    let prior_bytes = fs::read(home.state.join("prior_snapshot.json")).unwrap();
    assert!(matches!(
        apply_calibrated_policy(report.clone(), &home.config, &home.state),
        Err(LearningError::PolicyConflict(reason)) if reason.contains("evaluated baseline")
    ));
    assert_eq!(fs::read(&home.config).unwrap(), config);
    assert_eq!(
        fs::read(home.state.join("prior_snapshot.json")).unwrap(),
        prior_bytes
    );
    assert!(!home.revision(&report).exists());
    assert!(!home.backup(&report).exists());

    set_policy(&home.config, &report.baseline_policy);
    assert!(
        apply_calibrated_policy(report, &home.config, &home.state)
            .unwrap()
            .applied
    );
}
