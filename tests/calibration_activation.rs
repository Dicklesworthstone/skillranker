#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Calibration must activate the policy it evaluated under actual CLI layers.

mod support;

use serde_json::{Value, json};
use skillranker::learning::ManagedRankingPolicy;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn artifact(top: u32) -> Value {
    let baseline = ManagedRankingPolicy {
        top_k: top,
        ..ManagedRankingPolicy::BASELINE
    };
    let candidate = ManagedRankingPolicy {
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
    json!({
        "schema_version":3, "policy_version":"v1", "min_split_cases":3,
        "inference_identity":support::calibration_inference_identity(),
        "baseline_policy":baseline, "candidate_policies":[candidate], "cases":cases
    })
}

fn private_write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    state: PathBuf,
    evaluation: PathBuf,
}

impl Fixture {
    fn new(label: &str, top: u32) -> Self {
        let root = support::private_store_dir(label);
        for directory in ["config", "config/sr", ".sr"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(root.join(directory))
                .unwrap();
        }
        let fixture = Self {
            config: root.join("config/sr/config.toml"),
            state: root.join("state"),
            evaluation: root.join("evaluation.json"),
            root,
        };
        private_write(&fixture.config, b"[network]\nenabled = false\n");
        private_write(
            &fixture.evaluation,
            &serde_json::to_vec(&artifact(top)).unwrap(),
        );
        fixture
    }

    fn command(&self, environment: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .current_dir(&self.root)
            .arg("calibrate")
            .arg("--dir")
            .arg(&self.state)
            .arg("--json");
        for (name, value) in environment {
            command.env(name, value);
        }
        command
    }

    fn evaluate(&self, environment: &[(&str, &str)], apply: bool) -> Output {
        let mut command = self.command(environment);
        command.arg("--evaluation").arg(&self.evaluation);
        if apply {
            command.arg("--apply");
        }
        command.output().unwrap()
    }
}

fn success(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_preview_discloses_project_and_environment_masks_and_apply_writes_no_policy() {
    for environment_mask in [false, true] {
        let fixture = Fixture::new("calibration-cli-masked", 5);
        let environment = if environment_mask {
            vec![("SR_GATE", "0.30")]
        } else {
            private_write(
                &fixture.root.join(".sr/config.toml"),
                b"[ranking]\ngate = 0.30\n",
            );
            Vec::new()
        };
        let original = fs::read(&fixture.config).unwrap();
        let preview = success(&fixture.evaluate(&environment, false));
        assert_eq!(preview["promotable"], true);
        assert_eq!(preview["configuration_compatibility"]["compatible"], false);
        let reason = preview["configuration_compatibility"]["reason"]
            .as_str()
            .unwrap();
        assert!(reason.contains("ranking.gate"), "{reason}");
        assert!(reason.contains(if environment_mask {
            "environment"
        } else {
            "project"
        }));
        assert!(!fixture.state.exists(), "preview must remain read-only");
        let output = fixture.evaluate(&environment, true);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("ranking.gate"));
        assert_eq!(fs::read(&fixture.config).unwrap(), original);
        assert!(!fixture.state.join("policy-revisions").exists());
        assert!(!fixture.state.join("prior_snapshot.json").exists());
    }
}

#[test]
fn cli_can_promote_effective_baseline_and_reports_user_scoped_rollback() {
    let fixture = Fixture::new("calibration-cli-project-baseline", 3);
    let project = b"[ranking]\ntop = 3\n";
    private_write(&fixture.root.join(".sr/config.toml"), project);
    let preview = success(&fixture.evaluate(&[], false));
    assert_eq!(preview["configuration_compatibility"]["compatible"], true);
    let applied = success(&fixture.evaluate(&[], true));
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["selected_policy"]["top_k"], 3);
    let revision = applied["revision_id"].as_str().unwrap();
    let rollback = fixture
        .command(&[])
        .args(["--rollback", revision, "--apply"])
        .output()
        .unwrap();
    let rollback = success(&rollback);
    assert_eq!(rollback["managed_scope"], "trusted_user");
    assert_eq!(rollback["restored_policy"]["top_k"], 5);
    assert_eq!(rollback["restored_effective_policy"]["top_k"], 3);
    assert_eq!(rollback["restored_effective_policy"]["gate_threshold"], 0.3);
    assert_eq!(
        fs::read(fixture.root.join(".sr/config.toml"))
            .unwrap()
            .as_slice(),
        project.as_slice()
    );
    let user: toml::Table = toml::from_str(&fs::read_to_string(&fixture.config).unwrap()).unwrap();
    assert_eq!(user["ranking"]["top"].as_integer(), Some(5));
    assert_eq!(user["network"]["enabled"].as_bool(), Some(false));
}

#[test]
fn cli_retry_refuses_new_mask_without_modifying_recorded_history() {
    let fixture = Fixture::new("calibration-cli-masked-retry", 5);
    let applied = success(&fixture.evaluate(&[], true));
    let revision = applied["revision_id"].as_str().unwrap();
    let receipt = fixture
        .state
        .join("policy-revisions")
        .join(format!("{revision}.json"));
    let receipt_before = fs::read(&receipt).unwrap();
    let config_before = fs::read(&fixture.config).unwrap();
    let prior_before = fs::read(fixture.state.join("prior_snapshot.json")).ok();
    private_write(
        &fixture.root.join(".sr/config.toml"),
        b"[ranking]\ngate = 0.30\n",
    );
    let retried = fixture.evaluate(&[], true);
    assert!(!retried.status.success());
    assert_eq!(fs::read(&fixture.config).unwrap(), config_before);
    assert_eq!(fs::read(&receipt).unwrap(), receipt_before);
    assert_eq!(
        fs::read(fixture.state.join("prior_snapshot.json")).ok(),
        prior_before
    );
}
