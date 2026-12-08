#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Persistent sequential monitoring must retain its evidence and allowance
//! across independent CLI invocations, corrections, restarts and writer races.

mod support;

use serde_json::{Value, json};
use skillranker::learning::{
    CalibrationInferenceIdentity, CalibrationReport, FinalizedMonitorUnit, LearningError,
    MONITOR_ENDPOINT, MONITOR_UNIT_DEFINITION, ManagedRankingPolicy, MonitorBatchInput,
    MonitorCohort, MonitorLedgerState, MonitorRestartStep, apply_calibrated_policy,
    load_monitor_state, run_calibration_from_bytes, run_monitor_from_bytes, save_monitor_state,
};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Barrier};

const ORIGINAL_CONFIG: &str = "[network]\nenabled = false\n[hook]\nmode = \"shadow\"\n";

fn unit(id: &str, revision: u64, harm: bool, unresolved: bool) -> FinalizedMonitorUnit {
    FinalizedMonitorUnit {
        unit_id: id.into(),
        label_revision: revision,
        judged_harm: harm,
        unresolved,
    }
}

fn inference_identity() -> CalibrationInferenceIdentity {
    CalibrationInferenceIdentity {
        provider: "typesafe".into(),
        requested_model: "jev-latest".into(),
        returned_models: std::collections::BTreeMap::from([
            ("wide".into(), "jev-wide-fixture-1".into()),
            ("rerank".into(), "jev-rerank-fixture-1".into()),
        ]),
    }
}

fn cohort() -> MonitorCohort {
    MonitorCohort {
        endpoint: MONITOR_ENDPOINT.into(),
        unit_definition: MONITOR_UNIT_DEFINITION.into(),
        rubric_id: "harm-rubric-1".into(),
        baseline_id: "frozen-control-1".into(),
        baseline_policy: ManagedRankingPolicy::BASELINE,
        policy: ManagedRankingPolicy {
            gate_threshold: 0.35,
            ..ManagedRankingPolicy::BASELINE
        },
        baseline_prior_digest: None,
        policy_prior_digest: None,
        policy_version: "ranking-v1".into(),
        model_id: "fixture-model-revision-1".into(),
        inference_identity: Some(inference_identity()),
        population_id: "prospective-task-population-1".into(),
        schedule_id: "frozen-family-schedule-1".into(),
        adjudication_policy_id: "frozen-deadline-and-adjudication-1".into(),
    }
}

fn batch(order: &[&str]) -> MonitorBatchInput {
    MonitorBatchInput {
        schema_version: 2,
        alpha_total: 0.05,
        first_epoch_alpha: 0.03,
        prespecified_order: order.iter().map(|id| (*id).to_owned()).collect(),
        cohort: Some(cohort()),
        units: Vec::new(),
        restarts: Vec::new(),
        ville_horizon: None,
    }
}

fn encoded(batch: &MonitorBatchInput) -> Vec<u8> {
    serde_json::to_vec(batch).unwrap()
}

fn private_write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Home {
    root: PathBuf,
    state: PathBuf,
    config: PathBuf,
}

impl Home {
    fn new(label: &str) -> Self {
        let root = support::private_store_dir(label);
        for directory in ["config/sr", "state", "workspace"] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(directory))
                .unwrap();
        }
        let config = root.join("config/sr/config.toml");
        private_write(&config, ORIGINAL_CONFIG.as_bytes());
        Self {
            state: root.join("state"),
            config,
            root,
        }
    }

    fn path(&self) -> PathBuf {
        self.state.join("monitor_state.json")
    }

    fn run(&self, input: &MonitorBatchInput, apply: bool) -> Output {
        let path = self.root.join("workspace/batch.json");
        private_write(&path, &encoded(input));
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .current_dir(self.root.join("workspace"))
            .arg("calibrate")
            .arg("--monitor")
            .arg(path)
            .arg("--dir")
            .arg(&self.state)
            .arg("--json");
        if apply {
            command.arg("--apply");
        }
        command.output().unwrap()
    }

    fn apply(&self, input: &MonitorBatchInput) -> Value {
        let output = self.run(input, true);
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

/// Independent held-out improvement supplies a real positive promotion control.
fn promotable_report() -> CalibrationReport {
    let mut cases = Vec::new();
    for (split, timestamp) in [("training", 100), ("validation", 200), ("holdout", 300)] {
        for (name, gate, acceptable, near_miss) in [
            ("positive", 0.8, vec!["target"], false),
            ("negative", 0.32, Vec::new(), false),
            ("near", 0.33, Vec::new(), true),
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
    let candidate = ManagedRankingPolicy {
        gate_threshold: 0.35,
        ..ManagedRankingPolicy::BASELINE
    };
    let artifact = json!({
        "schema_version":2, "policy_version":"v1", "min_split_cases":3,
        "inference_identity": inference_identity(),
        "candidate_policies":[candidate], "cases":cases,
    });
    let report = run_calibration_from_bytes(&serde_json::to_vec(&artifact).unwrap()).unwrap();
    assert!(report.promotable);
    report
}

#[test]
fn independent_cli_invocations_extend_history_and_exact_retries_are_idempotent() {
    let home = Home::new("monitor-cli-resume");
    let mut input = batch(&["a", "b", "c"]);
    input.units.push(unit("a", 1, false, false));
    home.apply(&input);
    let first = fs::read(home.path()).unwrap();
    home.apply(&input);
    assert_eq!(fs::read(home.path()).unwrap(), first);

    input.units.push(unit("b", 1, false, true));
    let second = home.apply(&input);
    assert_eq!(second["next_order_index"], 2);
    assert_eq!(second["alpha_spent"], 0.03);
    assert_eq!(second["unresolved_units"], 1);
    let state = load_monitor_state(&home.path()).unwrap();
    assert_eq!(state.finalized_units.len(), 2);
    assert_eq!(state.history.len(), 3);
    assert!(state.validate().is_ok());

    let retained = fs::read(home.path()).unwrap();
    input.units.pop();
    assert!(!home.run(&input, false).status.success());
    assert!(!home.run(&input, true).status.success());
    assert_eq!(fs::read(home.path()).unwrap(), retained);
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);
}

#[test]
fn batches_cannot_change_applied_budget_order_or_outcomes() {
    let home = Home::new("monitor-history-conflicts");
    let mut original = batch(&["a", "b"]);
    original.units.push(unit("a", 1, true, false));
    home.apply(&original);
    let retained = fs::read(home.path()).unwrap();
    let mut changes = Vec::new();
    let mut input = original.clone();
    input.alpha_total = 0.9;
    changes.push(input);
    let mut input = original.clone();
    input.first_epoch_alpha = 0.01;
    changes.push(input);
    let mut input = original.clone();
    input.prespecified_order.reverse();
    input.units.clear();
    changes.push(input);
    let mut input = original.clone();
    input.units[0].judged_harm = false;
    changes.push(input);
    for input in changes {
        assert!(run_monitor_from_bytes(&encoded(&input), true, &home.state).is_err());
        assert_eq!(fs::read(home.path()).unwrap(), retained);
    }
}

#[test]
fn restart_preserves_alarm_alpha_and_old_family_identity_across_processes() {
    let home = Home::new("monitor-alarm-restart");
    let mut input = batch(&["a", "b", "c", "reserved"]);
    input.units = vec![
        unit("a", 1, true, false),
        unit("b", 1, false, true),
        unit("c", 1, true, false),
    ];
    assert_eq!(home.apply(&input)["status"], "alarmed");
    input.restarts.push(MonitorRestartStep {
        new_alpha: 0.02,
        prespecified_order: vec!["fresh".into()],
        cohort: None,
        units: vec![unit("fresh", 1, false, false)],
    });
    let output = home.apply(&input);
    assert_eq!(output["status"], "active");
    assert_eq!(output["current_epoch"], 2);
    assert_eq!(output["remaining_alpha"], 0.0);
    assert_eq!(output["promotion_blocked"], true);
    let state = load_monitor_state(&home.path()).unwrap();
    assert!(state.historical_epochs[0].alarm_triggered);
    assert!(state.retired_unit_ids.contains("reserved"));
    assert_eq!(state.finalized_units.len(), 4);
    assert!(matches!(
        apply_calibrated_policy(promotable_report(), &home.config, &home.state),
        Err(LearningError::NotPromotable(_))
    ));
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);

    let before = state.clone();
    let mut state = state;
    assert!(state.start_new_epoch(1e-18, vec!["extra".into()]).is_err());
    assert_eq!(state, before);
}

#[test]
fn corrections_preserve_original_trace_and_invalidate_only_once() {
    let home = Home::new("monitor-corrections");
    let mut input = batch(&["a", "b"]);
    input.units.push(unit("a", 1, false, false));
    home.apply(&input);
    input.units.push(unit("a", 2, true, false));
    let correction = home.apply(&input);
    assert_eq!(correction["status"], "invalidated");
    let original_trace = load_monitor_state(&home.path()).unwrap().historical_epochs;
    assert_eq!(original_trace.len(), 1);
    assert_eq!(original_trace[0].unflagged_units, 1);

    input.units.push(unit("a", 3, true, false));
    home.apply(&input);
    let revised = load_monitor_state(&home.path()).unwrap();
    assert_eq!(revised.historical_epochs, original_trace);
    assert_eq!(revised.finalized_units["a"].label_revision, 3);
    assert_eq!(revised.alpha_spent, 0.03);

    input.restarts.push(MonitorRestartStep {
        new_alpha: 0.02,
        prespecified_order: vec!["new".into()],
        cohort: None,
        units: vec![unit("new", 1, false, false)],
    });
    home.apply(&input);
    input.restarts[0].units.push(unit("a", 4, false, false));
    assert_eq!(home.apply(&input)["status"], "invalidated");
    let state = load_monitor_state(&home.path()).unwrap();
    assert_eq!(state.historical_epochs.len(), 2);
    assert!(
        state
            .historical_epochs
            .iter()
            .all(|epoch| epoch.status == "invalidated")
    );
    assert_eq!(state.alpha_spent, 0.05);
    assert_eq!(state.finalized_units["a"].label_revision, 4);
    let bytes = fs::read(home.path()).unwrap();
    home.apply(&input);
    assert_eq!(fs::read(home.path()).unwrap(), bytes);
}

#[test]
fn equal_or_stale_revision_conflicts_and_reused_orders_leave_state_unchanged() {
    let mut state =
        MonitorLedgerState::initialize(0.05, 0.01, vec!["old".into(), "reserved".into()]).unwrap();
    state.record_unit(unit("old", 2, true, false)).unwrap();
    let before = state.clone();
    for conflicting in [unit("old", 2, false, false), unit("old", 1, true, false)] {
        assert!(state.record_unit(conflicting).is_err());
        assert_eq!(state, before);
    }
    state.record_unit(unit("old", 2, true, false)).unwrap();
    assert_eq!(state, before);
    for id in ["old", "reserved"] {
        assert!(state.start_new_epoch(0.01, vec![id.into()]).is_err());
        assert_eq!(state, before);
    }
    state.start_new_epoch(0.01, vec!["new".into()]).unwrap();
    let before = state.clone();
    assert!(state.start_new_epoch(0.01, vec!["old".into()]).is_err());
    assert_eq!(state, before);
    state.validate().unwrap();
}

#[test]
fn malformed_legacy_or_inconsistent_state_blocks_monitoring_and_promotion() {
    let home = Home::new("monitor-corruption");
    let mut input = batch(&["a", "b", "c"]);
    input.units = vec![
        unit("a", 1, true, false),
        unit("b", 1, false, true),
        unit("c", 1, true, false),
    ];
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    let original: Value = serde_json::from_slice(&fs::read(home.path()).unwrap()).unwrap();
    let mut corruptions = Vec::new();
    for (field, value) in [
        ("schema", json!("sr.monitor.unsupported")),
        ("alpha_spent", json!(0.0)),
        ("status", json!("active")),
        ("alarm_triggered", json!(false)),
        ("e_value", json!(1.0)),
        ("next_order_index", json!(0)),
        ("log_e", json!([0.0, 0.0, 0.0])),
        ("retired_unit_ids", json!(["invented"])),
    ] {
        let mut changed = original.clone();
        changed[field] = value;
        corruptions.push(serde_json::to_vec(&changed).unwrap());
    }
    let mut legacy = original.clone();
    legacy.as_object_mut().unwrap().remove("history");
    corruptions.push(serde_json::to_vec(&legacy).unwrap());
    corruptions.push(b"{broken".to_vec());
    corruptions.push(b"{\"schema\":\"one\",\"schema\":\"two\"}".to_vec());
    for bytes in corruptions {
        private_write(&home.path(), &bytes);
        assert!(load_monitor_state(&home.path()).is_err());
        assert!(run_monitor_from_bytes(&encoded(&input), false, &home.state).is_err());
        assert!(run_monitor_from_bytes(&encoded(&input), true, &home.state).is_err());
        assert!(apply_calibrated_policy(promotable_report(), &home.config, &home.state).is_err());
        assert_eq!(fs::read(home.path()).unwrap(), bytes);
        assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);
    }
}

#[test]
fn dangling_symlinks_and_shared_state_files_are_not_absent_monitors() {
    let home = Home::new("monitor-unsafe-state");
    symlink(home.root.join("missing"), home.path()).unwrap();
    let input = batch(&["a"]);
    assert!(run_monitor_from_bytes(&encoded(&input), false, &home.state).is_err());
    assert!(run_monitor_from_bytes(&encoded(&input), true, &home.state).is_err());
    assert!(apply_calibrated_policy(promotable_report(), &home.config, &home.state).is_err());
    assert!(
        fs::symlink_metadata(home.path())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);

    let home = Home::new("monitor-shared-state");
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_monitor_state(&home.path()).is_err());
    assert!(apply_calibrated_policy(promotable_report(), &home.config, &home.state).is_err());
}

#[test]
fn previews_are_stateless_and_healthy_monitor_allows_real_policy_improvement() {
    let home = Home::new("monitor-positive");
    let absent = home.root.join("not-created");
    let input = batch(&["a"]);
    let preview = run_monitor_from_bytes(&encoded(&input), false, &absent).unwrap();
    assert_eq!(preview["applied"], false);
    assert!(!absent.exists());
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    let bytes = fs::read(home.path()).unwrap();
    run_monitor_from_bytes(&encoded(&input), false, &home.state).unwrap();
    assert_eq!(fs::read(home.path()).unwrap(), bytes);

    let report = apply_calibrated_policy(promotable_report(), &home.config, &home.state).unwrap();
    assert!(report.applied);
    let config = fs::read_to_string(&home.config).unwrap();
    assert!(config.contains("gate = 0.35"));
    assert!(config.contains("enabled = false"));
    assert!(config.contains("mode = \"shadow\""));
}

#[test]
fn monitor_lock_serializes_updates_with_policy_promotion() {
    let home = Home::new("monitor-lock");
    let input = batch(&["a"]);
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(home.path().with_extension("toml.sr-policy-lock"))
        .unwrap();
    let lock =
        nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusiveNonblock).unwrap();
    let bytes = fs::read(home.path()).unwrap();
    assert!(matches!(
        run_monitor_from_bytes(&encoded(&input), true, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert!(matches!(
        apply_calibrated_policy(promotable_report(), &home.config, &home.state),
        Err(LearningError::PolicyConflict(_))
    ));
    assert_eq!(fs::read(home.path()).unwrap(), bytes);
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);
    drop(lock);
    assert!(apply_calibrated_policy(promotable_report(), &home.config, &home.state).is_ok());
}

#[test]
fn concurrent_conflicting_extensions_cannot_replace_one_another() {
    let home = Home::new("monitor-race");
    let mut initial = batch(&["a", "b"]);
    initial.units.push(unit("a", 1, false, false));
    run_monitor_from_bytes(&encoded(&initial), true, &home.state).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [false, true]
        .into_iter()
        .map(|harm| {
            let mut input = initial.clone();
            input.units.push(unit("b", 1, harm, false));
            let bytes = encoded(&input);
            let directory = home.state.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                run_monitor_from_bytes(&bytes, true, &directory).is_ok()
            })
        })
        .collect();
    let succeeded = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .filter(|succeeded| *succeeded)
        .count();
    assert_eq!(succeeded, 1);
    let state = load_monitor_state(&home.path()).unwrap();
    assert_eq!(state.next_order_index, 2);
    assert_eq!(state.history.len(), 3);
    assert_eq!(state.alpha_spent, 0.03);
}

#[test]
fn sustained_alarm_remains_serializable_and_exhausted_alpha_cannot_restart() {
    let home = Home::new("monitor-finite-alarm");
    let order: Vec<_> = (0..400).map(|index| format!("family-{index}")).collect();
    let mut state = MonitorLedgerState::initialize(0.05, 0.05, order.clone()).unwrap();
    for id in order {
        state.record_unit(unit(&id, 1, true, false)).unwrap();
    }
    assert!(state.e_value.is_finite());
    assert!(state.alarm_triggered);
    state.validate().unwrap();
    save_monitor_state(&home.path(), &state).unwrap();
    assert_eq!(load_monitor_state(&home.path()).unwrap(), state);
    assert!(state.start_new_epoch(1e-18, vec!["fresh".into()]).is_err());
    assert!(MonitorLedgerState::initialize(0.05, f64::from_bits(1), vec!["a".into()]).is_err());
}

#[test]
fn missing_registered_history_cannot_reinitialize_or_enable_promotion() {
    let home = Home::new("monitor-lost-history");
    let mut input = batch(&["a", "b"]);
    input.units.push(unit("a", 1, true, false));
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    assert!(home.path().with_extension("monitor-required").is_file());
    let backup = home.state.join("retained-state.json");
    fs::rename(home.path(), &backup).unwrap();

    assert!(load_monitor_state(&home.path()).is_err());
    assert!(run_monitor_from_bytes(&encoded(&input), false, &home.state).is_err());
    assert!(run_monitor_from_bytes(&encoded(&input), true, &home.state).is_err());
    assert!(apply_calibrated_policy(promotable_report(), &home.config, &home.state).is_err());
    assert!(!home.path().exists());
    assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);

    // Restoring the exact retained history permits an ordinary idempotent retry.
    fs::rename(&backup, home.path()).unwrap();
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    assert_eq!(load_monitor_state(&home.path()).unwrap().alpha_spent, 0.03);
}

#[test]
fn bound_cohort_survives_roundtrip_and_implicit_restart() {
    let home = Home::new("monitor-cohort-inheritance");
    let mut input = batch(&["old", "reserved"]);
    input.units.push(unit("old", 1, false, false));
    let first = run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    assert_eq!(first["schema"], "sr.monitor.v2");
    assert_eq!(first["inference_status"], "active");
    assert_eq!(first["cohort_digest"], cohort().digest());

    input.restarts.push(MonitorRestartStep {
        new_alpha: 0.02,
        prespecified_order: vec!["fresh".into()],
        cohort: None,
        units: vec![unit("fresh", 1, false, false)],
    });
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    let state = load_monitor_state(&home.path()).unwrap();
    assert_eq!(state.cohort, Some(cohort()));
    assert_eq!(state.historical_epochs[0].cohort, Some(cohort()));
    assert_eq!(state.inference_status(), "active");
    assert_eq!(state.alpha_spent, 0.05);
    state.validate().unwrap();
    let bytes = fs::read(home.path()).unwrap();
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    assert_eq!(fs::read(home.path()).unwrap(), bytes);
}

#[test]
fn every_declared_cohort_dimension_is_frozen_until_an_explicit_restart() {
    let home = Home::new("monitor-cohort-conflicts");
    let mut original = batch(&["old", "reserved"]);
    original.units.push(unit("old", 1, false, false));
    run_monitor_from_bytes(&encoded(&original), true, &home.state).unwrap();
    let retained = fs::read(home.path()).unwrap();
    let original_json = serde_json::to_value(&original).unwrap();
    for field in [
        "rubric_id",
        "baseline_id",
        "policy_version",
        "model_id",
        "population_id",
        "schedule_id",
        "adjudication_policy_id",
    ] {
        let mut changed = original_json.clone();
        changed["cohort"][field] = json!(format!("changed-{field}"));
        let changed: MonitorBatchInput = serde_json::from_value(changed).unwrap();
        assert_ne!(changed.cohort.as_ref().unwrap().digest(), cohort().digest());
        assert!(run_monitor_from_bytes(&encoded(&changed), true, &home.state).is_err());
        assert_eq!(fs::read(home.path()).unwrap(), retained);
    }
    for policy in ["baseline_policy", "policy"] {
        let mut changed = original_json.clone();
        changed["cohort"][policy]["gate_threshold"] = json!(0.4);
        let changed: MonitorBatchInput = serde_json::from_value(changed).unwrap();
        assert_ne!(changed.cohort.as_ref().unwrap().digest(), cohort().digest());
        assert!(run_monitor_from_bytes(&encoded(&changed), true, &home.state).is_err());
        assert_eq!(fs::read(home.path()).unwrap(), retained);
    }

    let mut next = cohort();
    next.model_id = "model-revision-2".into();
    next.rubric_id = "harm-rubric-2".into();
    original.restarts.push(MonitorRestartStep {
        new_alpha: 0.02,
        prespecified_order: vec!["reserved".into()],
        cohort: Some(next.clone()),
        units: Vec::new(),
    });
    assert!(run_monitor_from_bytes(&encoded(&original), true, &home.state).is_err());
    assert_eq!(fs::read(home.path()).unwrap(), retained);
    original.restarts[0].prespecified_order = vec!["fresh".into()];
    let result = run_monitor_from_bytes(&encoded(&original), true, &home.state).unwrap();
    assert_eq!(result["cohort_digest"], next.digest());
    let state = load_monitor_state(&home.path()).unwrap();
    assert_eq!(state.cohort, Some(next));
    assert_eq!(state.historical_epochs[0].cohort, Some(cohort()));
    assert_eq!(state.alpha_spent, 0.05);
}

#[test]
fn promotion_requires_both_the_monitored_baseline_and_candidate() {
    for mismatched_baseline in [true, false] {
        let home = Home::new("monitor-policy-binding");
        let mut input = batch(&["a"]);
        let declared = input.cohort.as_mut().unwrap();
        if mismatched_baseline {
            declared.baseline_policy.gate_threshold = 0.2;
        } else {
            declared.policy.gate_threshold = 0.4;
        }
        let result = run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
        assert_eq!(result["inference_status"], "active");
        let retained = fs::read(home.path()).unwrap();
        assert!(matches!(
            apply_calibrated_policy(promotable_report(), &home.config, &home.state),
            Err(LearningError::NotPromotable(_))
        ));
        assert_eq!(fs::read(home.path()).unwrap(), retained);
        assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);
    }
}

#[test]
fn promotion_binds_provider_requested_and_observed_stage_models() {
    for scenario in [
        "matching",
        "provider",
        "requested",
        "wide",
        "rerank",
        "missing-report",
        "partial-report",
        "display-digest-only",
    ] {
        let home = Home::new(&format!("monitor-inference-{scenario}"));
        let input = batch(&["future-family"]);
        run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
        let retained = fs::read(home.path()).unwrap();
        let mut report = promotable_report();
        let expected_digest = report.inference_digest.clone();
        match scenario {
            "matching" => {}
            "provider" => {
                report.inference_identity.as_mut().unwrap().provider = "cloudflare".into();
            }
            "requested" => {
                report.inference_identity.as_mut().unwrap().requested_model = "jev-next".into();
            }
            "wide" | "rerank" => {
                report
                    .inference_identity
                    .as_mut()
                    .unwrap()
                    .returned_models
                    .insert(scenario.into(), "different-observed-model".into());
            }
            "missing-report" => report.inference_identity = None,
            "partial-report" => {
                report
                    .inference_identity
                    .as_mut()
                    .unwrap()
                    .returned_models
                    .remove("rerank");
            }
            "display-digest-only" => report.inference_digest = Some("0".repeat(64)),
            _ => unreachable!(),
        }
        // Changing actual inference while leaving the formerly matching
        // report digest untouched cannot authorize a different model.
        let result = apply_calibrated_policy(report, &home.config, &home.state);
        if matches!(scenario, "matching" | "display-digest-only") {
            let applied = result.unwrap();
            assert!(applied.applied);
            assert_eq!(applied.inference_digest, expected_digest);
        } else {
            assert!(
                matches!(result, Err(LearningError::NotPromotable(_))),
                "{scenario}"
            );
            assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);
            assert!(!home.state.join("policy-revisions").exists());
        }
        assert_eq!(fs::read(home.path()).unwrap(), retained);
    }
}

#[test]
fn missing_or_partial_monitor_model_evidence_is_descriptive_and_cannot_promote() {
    for partial in [false, true] {
        let home = Home::new("monitor-inference-unknown");
        let mut input = batch(&["declared-family"]);
        let declared = input.cohort.as_mut().unwrap();
        if partial {
            declared
                .inference_identity
                .as_mut()
                .unwrap()
                .returned_models
                .remove("rerank");
        } else {
            declared.inference_identity = None;
        }
        // The opaque model_id never substitutes for missing stage evidence.
        declared.model_id = "jev-rerank-fixture-1".into();
        input.units.push(unit("declared-family", 1, false, false));
        let applied = run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
        assert_eq!(applied["status"], "active");
        assert_eq!(applied["inference_status"], "unmonitored");
        assert_eq!(applied["promotion_blocked"], true);
        let retained = fs::read(home.path()).unwrap();
        assert!(matches!(
            apply_calibrated_policy(promotable_report(), &home.config, &home.state),
            Err(LearningError::NotPromotable(_))
        ));
        run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
        assert_eq!(fs::read(home.path()).unwrap(), retained);
        assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);
    }
}

#[test]
fn inference_binding_requires_fresh_epoch_and_preserves_unbound_history() {
    let home = Home::new("monitor-inference-upgrade");
    let mut input = batch(&["old-family", "reserved-family"]);
    input.cohort.as_mut().unwrap().inference_identity = None;
    input.units.push(unit("old-family", 1, false, false));
    let initial = run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    assert_eq!(initial["inference_status"], "unmonitored");
    let old_state = load_monitor_state(&home.path()).unwrap();
    let retained = fs::read(home.path()).unwrap();

    let mut retrofit = input.clone();
    retrofit.cohort.as_mut().unwrap().inference_identity = Some(inference_identity());
    assert!(run_monitor_from_bytes(&encoded(&retrofit), true, &home.state).is_err());
    assert_eq!(fs::read(home.path()).unwrap(), retained);

    input.restarts.push(MonitorRestartStep {
        new_alpha: 0.02,
        prespecified_order: vec!["new-family".into()],
        cohort: Some(cohort()),
        units: vec![unit("new-family", 1, false, false)],
    });
    let upgraded = run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    assert_eq!(upgraded["inference_status"], "active");
    assert_eq!(upgraded["alpha_spent"], 0.05);
    let state = load_monitor_state(&home.path()).unwrap();
    assert!(state.history.starts_with(&old_state.history));
    assert_eq!(state.historical_epochs[0].cohort, old_state.cohort);
    assert!(state.retired_unit_ids.contains("reserved-family"));
    assert!(
        apply_calibrated_policy(promotable_report(), &home.config, &home.state)
            .unwrap()
            .applied
    );

    let retained = fs::read(home.path()).unwrap();
    input.restarts[0]
        .cohort
        .as_mut()
        .unwrap()
        .inference_identity
        .as_mut()
        .unwrap()
        .returned_models
        .insert("rerank".into(), "next-model".into());
    assert!(run_monitor_from_bytes(&encoded(&input), true, &home.state).is_err());
    assert_eq!(fs::read(home.path()).unwrap(), retained);
}

#[test]
fn legacy_history_only_upgrades_through_fresh_bound_alpha_and_keeps_alarms() {
    for alarmed in [false, true] {
        let home = Home::new("monitor-legacy-cohort-upgrade");
        let mut input = batch(&["a", "b", "c"]);
        input.schema_version = 1;
        input.cohort = None;
        input.units = ["a", "b", "c"]
            .into_iter()
            .map(|id| unit(id, 1, alarmed, false))
            .collect();
        let old = run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
        assert_eq!(old["schema"], "sr.monitor.v1");
        assert_eq!(old["inference_status"], "unmonitored");
        assert!(old["cohort_digest"].is_null());
        assert_eq!(old["promotion_blocked"], true);
        let old_state = load_monitor_state(&home.path()).unwrap();
        let retained = fs::read(home.path()).unwrap();
        assert!(matches!(
            apply_calibrated_policy(promotable_report(), &home.config, &home.state),
            Err(LearningError::NotPromotable(_))
        ));

        let mut retrofit = input.clone();
        retrofit.schema_version = 2;
        retrofit.cohort = Some(cohort());
        assert!(run_monitor_from_bytes(&encoded(&retrofit), true, &home.state).is_err());
        assert_eq!(fs::read(home.path()).unwrap(), retained);

        input.schema_version = 2;
        input.restarts.push(MonitorRestartStep {
            new_alpha: 0.02,
            prespecified_order: vec!["fresh".into()],
            cohort: Some(cohort()),
            units: vec![unit("fresh", 1, false, false)],
        });
        let upgraded = run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
        assert_eq!(upgraded["schema"], "sr.monitor.v2");
        assert_eq!(
            upgraded["inference_status"],
            if alarmed { "alarmed" } else { "active" }
        );
        assert_eq!(upgraded["promotion_blocked"], alarmed);
        let state = load_monitor_state(&home.path()).unwrap();
        assert!(state.history.starts_with(&old_state.history));
        assert_eq!(state.historical_epochs[0].cohort, None);
        assert_eq!(state.historical_epochs[0].alarm_triggered, alarmed);
        assert_eq!(state.cohort, Some(cohort()));
        assert_eq!(state.alpha_spent, 0.05);
        let retained = fs::read(home.path()).unwrap();
        run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
        assert_eq!(fs::read(home.path()).unwrap(), retained);
        if !alarmed {
            assert!(
                apply_calibrated_policy(promotable_report(), &home.config, &home.state).is_ok()
            );
        }
    }
}

#[test]
fn missing_invalid_or_undeclared_cohorts_are_rejected_without_writes() {
    let home = Home::new("monitor-cohort-validation");
    let original = serde_json::to_value(batch(&["a"])).unwrap();
    let mut invalid = Vec::new();
    let mut changed = original.clone();
    changed["cohort"] = Value::Null;
    invalid.push(changed);
    let mut changed = original.clone();
    changed["schema_version"] = json!(1);
    invalid.push(changed);
    for (field, value) in [
        ("endpoint", json!("harm-only")),
        ("unit_definition", json!("individual-recommendation")),
        ("rubric_id", json!("")),
        ("model_id", json!(" trailing ")),
        ("population_id", json!("x".repeat(257))),
        ("schedule_id", json!("line\nbreak")),
        ("unknown_provenance_field", json!("unexpected")),
    ] {
        let mut changed = original.clone();
        changed["cohort"][field] = value;
        invalid.push(changed);
    }
    let mut changed = original.clone();
    changed["cohort"]["policy"]["gate_threshold"] = json!(2.0);
    invalid.push(changed);
    for changed in invalid {
        let bytes = serde_json::to_vec(&changed).unwrap();
        assert!(run_monitor_from_bytes(&bytes, false, &home.state).is_err());
        assert!(run_monitor_from_bytes(&bytes, true, &home.state).is_err());
        assert!(!home.path().exists());
        assert!(!home.path().with_extension("monitor-required").exists());
        assert_eq!(fs::read_to_string(&home.config).unwrap(), ORIGINAL_CONFIG);
    }
}

#[test]
fn cohort_tampering_in_current_state_archives_or_journal_fails_replay() {
    let home = Home::new("monitor-cohort-tampering");
    let mut input = batch(&["old"]);
    input.units.push(unit("old", 1, false, false));
    input.restarts.push(MonitorRestartStep {
        new_alpha: 0.02,
        prespecified_order: vec!["fresh".into()],
        cohort: None,
        units: Vec::new(),
    });
    run_monitor_from_bytes(&encoded(&input), true, &home.state).unwrap();
    let original: Value = serde_json::from_slice(&fs::read(home.path()).unwrap()).unwrap();
    let mut altered_current = original.clone();
    altered_current["cohort"]["model_id"] = json!("replacement-model");
    let mut altered_archive = original.clone();
    altered_archive["historical_epochs"][0]["cohort"]["rubric_id"] = json!("replacement-rubric");
    let mut altered_journal = original.clone();
    altered_journal["history"][0]["cohort"]["policy"]["gate_threshold"] = json!(0.4);
    for altered in [altered_current, altered_archive, altered_journal] {
        let bytes = serde_json::to_vec(&altered).unwrap();
        private_write(&home.path(), &bytes);
        assert!(load_monitor_state(&home.path()).is_err());
        assert!(run_monitor_from_bytes(&encoded(&input), false, &home.state).is_err());
        assert!(apply_calibrated_policy(promotable_report(), &home.config, &home.state).is_err());
        assert_eq!(fs::read(home.path()).unwrap(), bytes);
    }
}
