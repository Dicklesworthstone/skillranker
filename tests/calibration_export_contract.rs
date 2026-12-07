#![cfg(unix)]
//! Independently judged frozen frames become consumable calibration artifacts
//! without scoring holdout outcomes or overwriting a previous private export.

#[path = "support/calibration_fixture.rs"]
mod calibration_fixture;

use calibration_fixture::{fixture, reseal, unavailable};
use serde::Serialize;
use serde_json::{Value, json};
use skillranker::evaluation::batch::LiveEvaluationCase;
use skillranker::evaluation::calibration::{PreparedCalibrationExport, prepare_calibration_export};
use skillranker::evaluation::replay_archive::{ReplayArchive, live_frame_digest};
use skillranker::evaluation::{
    EvaluationCaseRecord, EvaluationError, EvaluationSplit, JudgedLabel,
};
use skillranker::learning::{CalibrationArtifact, run_calibration_from_bytes};
use skillranker::limits::DurationMillis;
use skillranker::pipeline::EvaluationReplayCapture;
use skillranker::replay::ReplayCase;
use skillranker::runtime::EntryClock;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
struct Cohort {
    frame: Vec<Value>,
    labels: Vec<JudgedLabel>,
    replays: Vec<ReplayCase>,
}

fn cohort() -> Cohort {
    cohort_with_shortlist(None, 3)
}

fn cohort_with_shortlist(shortlist_m: Option<usize>, wide_count: usize) -> Cohort {
    let mut cohort = Cohort {
        frame: Vec::new(),
        labels: Vec::new(),
        replays: Vec::new(),
    };
    for (split, start) in [
        (EvaluationSplit::Train, 1000_u64),
        (EvaluationSplit::Validation, 2000),
        (EvaluationSplit::Holdout, 3000),
    ] {
        for index in 0..3 {
            let offered: Vec<_> = (0..shortlist_m.unwrap_or(8).min(wide_count)).collect();
            let (mut record, mut label, mut replay) = fixture(wide_count, &offered);
            replay.local_evidence.scoring_profile.shortlist_m = shortlist_m;
            let sequence = cohort.frame.len();
            let case_id = format!("case-{sequence}");
            let timestamp = start + index * 10;
            record.key.case_id = case_id.clone();
            record.key.family_id = format!("family-{sequence}");
            record.split = split;
            label.case_id = case_id.clone();
            label.created_at_unix_ms = timestamp + 1;
            if index == 1 {
                label.acceptable_skills.clear();
                label.no_skill_needed = true;
            } else if index == 2 {
                label.acceptable_skills = BTreeSet::from(["s_01".into()]);
            }
            replay.case_id = case_id;
            replay.local_evidence.as_of_unix_ms = timestamp;
            replay.created_at_unix_ms = timestamp + 100;
            replay.historical_decision["event_id"] = json!(format!("observed-event-{sequence}"));
            reseal(&mut replay);
            let mut frame = serde_json::to_value(record).unwrap();
            frame["near_miss"] = json!(index == 2);
            cohort.frame.push(frame);
            cohort.labels.push(label);
            cohort.replays.push(replay);
        }
    }
    cohort
}

fn jsonl<T: Serialize>(records: &[T]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn clock() -> EntryClock {
    EntryClock::capture_with(
        DurationMillis::new("calibration_test_total", 60_000, 60_000).unwrap(),
        DurationMillis::new("calibration_test_cleanup", 200, 60_000).unwrap(),
    )
    .unwrap()
}

fn prepare(cohort: &Cohort) -> Result<PreparedCalibrationExport, EvaluationError> {
    prepare_calibration_export(
        jsonl(&cohort.frame).as_slice(),
        jsonl(&cohort.labels).as_slice(),
        jsonl(&cohort.replays).as_slice(),
        &clock(),
    )
}

fn live_frame(cohort: &Cohort) -> Vec<LiveEvaluationCase> {
    cohort
        .frame
        .iter()
        .map(|row| {
            serde_json::from_value(json!({
                "schema_version":row["schema_version"], "key":row["key"],
                "split":row["split"], "near_miss":row["near_miss"],
                "context":{"current_request":{"text":"Diagnose the parser."}}
            }))
            .unwrap()
        })
        .collect()
}

/// Match the archive's sealed binding while retaining in-memory fixtures for
/// focused import failures. The archive publication path is tested separately.
fn bind_live_frame(cohort: &mut Cohort) {
    let live = live_frame(cohort);
    for (row, replay) in live.iter().zip(&mut cohort.replays) {
        replay
            .frozen_inputs
            .as_mut()
            .unwrap()
            .evaluation_frame_digest = Some(live_frame_digest(row).unwrap());
        reseal(replay);
    }
    cohort.frame = live
        .into_iter()
        .map(|row| serde_json::to_value(row).unwrap())
        .collect();
}

#[test]
fn calibration_export_is_bound_consumable_and_does_not_score_the_holdout() {
    let prepared = prepare(&cohort()).unwrap();
    let bytes = prepared.encoded_artifact().unwrap();
    let receipt = prepared.receipt(&bytes);
    assert_eq!(receipt.schema, "sr.calibration_export.v1");
    assert_eq!(receipt.artifact_schema_version, 4);
    assert_eq!(receipt.cases, 9);
    assert_eq!(receipt.training_judgments, 9);
    assert_eq!(receipt.training_sources, 3);
    assert_eq!(receipt.frame_id, "frame-1");
    assert_eq!(receipt.baseline_policy_id, "policy-1");
    assert_eq!(
        receipt.artifact_digest,
        blake3::hash(&bytes).to_hex().to_string()
    );
    assert!(!receipt.policy_applied);
    assert!(!receipt.holdout_evaluated);

    let document = prepared.preparation_report(&bytes).unwrap();
    let report = document.as_value();
    assert_eq!(report["mode"], "calibration-preparation");
    assert_eq!(report["actionable"], false);
    assert_eq!(report["calibration_export"]["holdout_evaluated"], false);
    for quality_field in ["metrics", "baseline_holdout", "selected_holdout"] {
        assert!(report.get(quality_field).is_none());
    }

    let artifact: CalibrationArtifact = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(artifact.cases.len(), 9);
    assert_eq!(artifact.unfinished_cases, 0);
    let events: BTreeSet<_> = artifact
        .training_case_bindings
        .iter()
        .map(|binding| binding.event_id.as_str())
        .collect();
    assert_eq!(
        events,
        BTreeSet::from(["observed-event-0", "observed-event-1", "observed-event-2"])
    );
    assert!(
        artifact
            .training_judgments
            .iter()
            .all(|judgment| events.contains(judgment.event_id.as_str()))
    );

    // Holdout evaluation happens in the separate calibrate consumer.
    let calibrated = run_calibration_from_bytes(&bytes).unwrap();
    assert_eq!(calibrated.baseline_validation.total_cases, 3);
    assert_eq!(calibrated.baseline_holdout.total_cases, 3);
    assert_eq!(calibrated.prior_training_evidence.judgments_used, 9);
    assert_eq!(calibrated.prior_training_evidence.bound_cases, 3);
    assert_eq!(calibrated.prior_as_of_unix_ms, 1021);
    assert!(!calibrated.applied);
}

#[test]
fn calibration_export_keeps_declared_order_when_evidence_streams_are_reordered() {
    let original = cohort();
    let bytes = prepare(&original).unwrap().encoded_artifact().unwrap();
    let mut reordered = original;
    reordered.labels.reverse();
    reordered.replays.reverse();
    assert_eq!(
        prepare(&reordered).unwrap().encoded_artifact().unwrap(),
        bytes
    );
}

#[test]
fn calibration_export_preserves_the_frozen_nondefault_baseline() {
    let mut cohort = cohort();
    for replay in &mut cohort.replays {
        replay.local_evidence.scoring_profile.gate_threshold = 0.35;
        reseal(replay);
    }
    let prepared = prepare(&cohort).unwrap();
    let baseline = prepared.artifact.baseline_policy.as_ref().unwrap();
    assert_eq!(baseline.gate_threshold, 0.35);
    let report = run_calibration_from_bytes(&prepared.encoded_artifact().unwrap()).unwrap();
    assert_eq!(&report.baseline_policy, baseline);
}

#[test]
fn calibration_export_round_trips_small_large_and_roster_clamped_shortlists() {
    for (shortlist_m, wide_count) in [(1, 3), (5, 10), (16, 20), (32, 40), (32, 3)] {
        let prepared = prepare(&cohort_with_shortlist(Some(shortlist_m), wide_count)).unwrap();
        let bytes = prepared.encoded_artifact().unwrap();
        let artifact: CalibrationArtifact = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(artifact.schema_version, 4);
        assert_eq!(
            artifact.baseline_policy.as_ref().unwrap().shortlist_m,
            shortlist_m as u32,
        );
        assert!(artifact.cases.iter().all(|case| {
            case.shortlist_m == Some(shortlist_m as u32)
                && case.candidates.len() == shortlist_m.min(wide_count)
        }));
        let calibrated = run_calibration_from_bytes(&bytes).unwrap();
        assert_eq!(calibrated.selected_policy.shortlist_m, shortlist_m as u32);
        assert_eq!(calibrated.baseline_holdout.total_cases, 3);
        assert_eq!(
            prepared.receipt(&bytes).training_judgments,
            3 * shortlist_m.min(wide_count),
        );
    }
}

#[test]
fn calibration_export_requires_compatible_inference_across_the_cohort() {
    use skillranker::jev::codec::{Request, RequestFormat};

    let mut mixed = cohort();
    let replay = &mut mixed.replays[4];
    replay.manifest.model = Some("another-model".into());
    for stage in &mut replay.frozen_inputs.as_mut().unwrap().stages {
        stage.request_json = stage.request_json.replace("jev-latest", "another-model");
        stage.wire_request_json = stage
            .wire_request_json
            .replace("jev-latest", "another-model");
    }
    reseal(replay);
    assert!(
        prepare(&mixed)
            .err()
            .unwrap()
            .to_string()
            .contains("requested models")
    );

    let mut mixed = cohort();
    let replay = &mut mixed.replays[4];
    let frozen = replay.frozen_inputs.as_mut().unwrap();
    frozen.provider = "cloudflare".into();
    for stage in &mut frozen.stages {
        stage.request_format = "cloudflare".into();
        let request = Request::from_json(stage.request_json.as_bytes()).unwrap();
        stage.wire_request_json =
            String::from_utf8(request.to_wire_json(RequestFormat::Cloudflare).unwrap()).unwrap();
    }
    reseal(replay);
    assert!(
        prepare(&mixed)
            .err()
            .unwrap()
            .to_string()
            .contains("mixes providers")
    );

    // Consistent stage-specific routing is compatible. A single provider alias
    // silently changing the rerank model between cases is a different policy.
    let mut routed = cohort();
    for replay in &mut routed.replays {
        let rerank = &mut replay.frozen_inputs.as_mut().unwrap().stages[1];
        let answer = rerank.response_json.as_mut().unwrap();
        *answer = answer.replace("jev-latest", "rerank-001");
        reseal(replay);
    }
    prepare(&routed).unwrap();
    let replay = &mut routed.replays[4];
    let answer = replay.frozen_inputs.as_mut().unwrap().stages[1]
        .response_json
        .as_mut()
        .unwrap();
    *answer = answer.replace("rerank-001", "rerank-002");
    reseal(replay);
    assert!(
        prepare(&routed)
            .err()
            .unwrap()
            .to_string()
            .contains("mixes returned models")
    );
}

#[test]
fn calibration_export_rejects_mixed_shortlist_policies_even_with_identical_options() {
    let mut mixed = cohort_with_shortlist(Some(32), 3);
    mixed.replays[4].local_evidence.scoring_profile.shortlist_m = Some(3);
    reseal(&mut mixed.replays[4]);
    let error = prepare(&mixed)
        .err()
        .expect("configured M must remain frozen");
    assert!(
        error
            .to_string()
            .contains("mixes different frozen baseline policies")
    );
}

#[test]
fn calibration_export_rejects_mixed_policies_and_unrecoverable_baseline_priors() {
    let mut mixed = cohort();
    mixed.replays[4]
        .local_evidence
        .scoring_profile
        .gate_threshold = 0.35;
    reseal(&mut mixed.replays[4]);
    let error = prepare(&mixed)
        .err()
        .expect("mixed frozen policies must fail");
    assert!(
        error
            .to_string()
            .contains("mixes different frozen baseline policies")
    );

    let mut learned = cohort();
    learned.replays[0].local_evidence.scoring_profile.w_prior = 0.5;
    reseal(&mut learned.replays[0]);
    let error = prepare(&learned)
        .err()
        .expect("missing full baseline priors must fail");
    assert!(
        error
            .to_string()
            .contains("cannot reconstruct a baseline prior snapshot")
    );
}

#[test]
fn calibration_export_retains_attempted_failures_with_unknown_measurements() {
    let mut cohort = cohort();
    let mut record: EvaluationCaseRecord = serde_json::from_value(cohort.frame[4].clone()).unwrap();
    unavailable(&mut record, &mut cohort.replays[4], false);
    cohort.frame[4] = serde_json::to_value(record).unwrap();
    cohort.frame[4]["near_miss"] = json!(false);
    let prepared = prepare(&cohort).unwrap();
    let bytes = prepared.encoded_artifact().unwrap();
    assert_eq!(prepared.receipt(&bytes).cases, 9);
    assert_eq!(prepared.receipt(&bytes).operational_failures, 1);
    assert!(prepared.artifact.cases[4].operationally_unavailable);
    assert_eq!(prepared.artifact.cases[4].needs_skill_gate, None);
    assert_eq!(prepared.artifact.cases[4].none_probability, None);
    let report = run_calibration_from_bytes(&bytes).unwrap();
    assert_eq!(report.baseline_validation.total_cases, 3);
    assert_eq!(report.baseline_validation.operational_failures, 1);
    assert!(report.baseline_validation.total_loss >= 2);
}

#[test]
fn calibration_export_refuses_missing_foreign_duplicate_and_leaking_evidence() {
    for mutation in 0..12 {
        let mut cohort = cohort();
        match mutation {
            0 => {
                cohort.replays.truncate(8);
            }
            1 => {
                cohort.replays[8] = cohort.replays[0].clone();
            }
            2 => {
                cohort.replays[8].case_id = "foreign-case".into();
                reseal(&mut cohort.replays[8]);
            }
            3 => {
                cohort.replays[1].historical_decision["event_id"] =
                    cohort.replays[0].historical_decision["event_id"].clone();
                reseal(&mut cohort.replays[1]);
            }
            4 => {
                cohort.labels.truncate(8);
            }
            5 => {
                cohort.labels[8].case_id = "foreign-label".into();
            }
            6 => {
                assert!(
                    cohort.frame[0]
                        .as_object_mut()
                        .unwrap()
                        .remove("near_miss")
                        .is_some()
                );
            }
            7 => {
                cohort.frame[1]["key"]["family_id"] = cohort.frame[0]["key"]["family_id"].clone();
            }
            8 => {
                cohort.frame[1]["key"]["policy_id"] = json!("different-policy");
            }
            9 => {
                cohort.frame[0]["key"]["replicate"] = json!(1);
            }
            10 => {
                cohort.labels[0].created_at_unix_ms = 2000;
            }
            _ => {
                cohort.frame[0]["split"] = json!("adversarial");
            }
        }
        assert!(
            prepare(&cohort).is_err(),
            "invalid cohort mutation {mutation}"
        );
    }
}

#[test]
fn calibration_export_resolves_independent_label_revisions_and_rejects_conflicts() {
    let mut cohort = cohort();
    let mut latest = cohort.labels[0].clone();
    latest.revision = 2;
    latest.created_at_unix_ms += 1;
    latest.acceptable_skills = BTreeSet::from(["s_02".into()]);
    cohort.labels.push(latest.clone());
    let prepared = prepare(&cohort).unwrap();
    assert_eq!(prepared.artifact.cases[0].acceptable_skills, ["s_02"]);
    let useful: Vec<_> = prepared
        .artifact
        .training_judgments
        .iter()
        .filter(|judgment| judgment.event_id == "observed-event-0" && judgment.useful)
        .map(|judgment| judgment.skill_id.as_str())
        .collect();
    assert_eq!(useful, ["s_02"]);
    latest.adjudicator = "conflicting-reviewer".into();
    cohort.labels.push(latest);
    assert!(prepare(&cohort).is_err());
}

static NEXT: AtomicU64 = AtomicU64::new(0);

fn root() -> PathBuf {
    let path = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!(
            "sr-calibration-export-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    for directory in ["home", "config", "workspace"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path.join(directory))
            .unwrap();
    }
    path
}

fn private_write(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_inputs(root: &Path, cohort: &Cohort) {
    for (name, bytes) in [
        ("frame.jsonl", jsonl(&cohort.frame)),
        ("labels.jsonl", jsonl(&cohort.labels)),
        ("replays.jsonl", jsonl(&cohort.replays)),
    ] {
        private_write(&root.join("workspace").join(name), &bytes);
    }
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
    command
        .env_clear()
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .current_dir(root.join("workspace"));
    command
}

fn export_command(root: &Path, destination: &str) -> Command {
    let mut command = command(root);
    command.args([
        "eval",
        "--dataset",
        "frame.jsonl",
        "--labels",
        "labels.jsonl",
        "--replay-evidence",
        "replays.jsonl",
        "--calibration-output",
        destination,
        "--json",
    ]);
    command
}

fn run(mut command: Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start calibration CLI");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "calibration CLI exceeded its bounded test time: {:?}",
                output.status
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn calibration_export_cli_writes_private_consumable_evidence_without_clobbering() {
    let root = root();
    write_inputs(&root, &cohort());
    let output = run(export_command(&root, "calibration.json"));
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["mode"], "calibration-preparation");
    assert_eq!(receipt["calibration_export"]["cases"], 9);
    assert_eq!(receipt["calibration_export"]["holdout_evaluated"], false);
    let destination = root.join("workspace/calibration.json");
    assert_eq!(
        fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let bytes = fs::read(&destination).unwrap();
    assert!(run_calibration_from_bytes(&bytes).is_ok());

    let output = run(export_command(&root, "calibration.json"));
    assert_ne!(output.status.code(), Some(0));
    assert_eq!(fs::read(&destination).unwrap(), bytes);

    let protected = root.join("workspace/protected.json");
    private_write(&protected, b"preserve original\n");
    symlink(&protected, root.join("workspace/linked.json")).unwrap();
    let output = run(export_command(&root, "linked.json"));
    assert_ne!(output.status.code(), Some(0));
    assert_eq!(fs::read(&protected).unwrap(), b"preserve original\n");
}

#[test]
fn calibration_export_cli_enforces_the_declared_minimum_for_each_split() {
    let root = root();
    write_inputs(&root, &cohort());
    let mut valid = export_command(&root, "enough.json");
    valid.args(["--min-split-cases", "2"]);
    let output = run(valid);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["calibration_export"]["min_split_cases"], 2);
    let artifact: CalibrationArtifact =
        serde_json::from_slice(&fs::read(root.join("workspace/enough.json")).unwrap()).unwrap();
    assert_eq!(artifact.min_split_cases, 2);

    for minimum in ["0", "4", "999999999"] {
        let mut refused = export_command(&root, "too-small.json");
        refused.args(["--min-split-cases", minimum]);
        assert!(!run(refused).status.success());
        assert!(!root.join("workspace/too-small.json").exists());
    }
    let mut outside_export = command(&root);
    outside_export.args(["eval", "--dataset", "frame.jsonl", "--min-split-cases", "3"]);
    assert_eq!(run(outside_export).status.code(), Some(2));
}

#[test]
fn calibration_export_cli_refuses_incomplete_frames_without_creating_an_artifact() {
    let root = root();
    let mut cohort = cohort();
    cohort.replays.truncate(8);
    write_inputs(&root, &cohort);
    let output = run(export_command(&root, "rejected.json"));
    assert_ne!(output.status.code(), Some(0));
    assert!(!root.join("workspace/rejected.json").exists());

    let cohort = self::cohort();
    write_inputs(&root, &cohort);
    let frame = String::from_utf8(jsonl(&cohort.frame)).unwrap();
    private_write(
        &root.join("workspace/frame.jsonl"),
        frame.replacen('{', "{\"near_miss\":false,", 1).as_bytes(),
    );
    let output = run(export_command(&root, "duplicate-key.json"));
    assert_ne!(output.status.code(), Some(0));
    assert!(!root.join("workspace/duplicate-key.json").exists());
}

#[test]
fn calibration_export_cli_rejects_partial_flags_and_other_evaluation_modes() {
    let root = root();
    write_inputs(&root, &cohort());
    for flags in [
        vec!["--online"],
        vec!["--allow-network"],
        vec!["--sample-size", "3"],
        vec!["--seed", "7"],
        vec!["--policy", "missing-policy.json"],
        vec!["--compare-policy", "missing-policy.json"],
        vec!["--timeout-ms", "1000"],
        vec!["--max-runtime-ms", "1000"],
        vec!["--explain"],
    ] {
        let mut command = export_command(&root, "conflict.json");
        command.args(&flags);
        let output = run(command);
        assert_eq!(output.status.code(), Some(2), "conflicting flags {flags:?}");
        assert!(!root.join("workspace/conflict.json").exists());
    }
    for missing in ["labels", "replay-evidence", "calibration-output"] {
        let mut command = command(&root);
        command.args(["eval", "--dataset", "frame.jsonl", "--json"]);
        if missing != "labels" {
            command.args(["--labels", "labels.jsonl"]);
        }
        if missing != "replay-evidence" {
            command.args(["--replay-evidence", "replays.jsonl"]);
        }
        if missing != "calibration-output" {
            command.args(["--calibration-output", "partial.json"]);
        }
        let output = run(command);
        assert_eq!(output.status.code(), Some(2), "missing {missing}");
        assert!(!root.join("workspace/partial.json").exists());
    }
}

#[test]
fn calibration_export_reuses_the_live_frame_and_archived_original_case_ids() {
    let original = cohort();
    let expected = prepare(&original).unwrap().encoded_artifact().unwrap();
    let live = live_frame(&original);
    let root = root();
    let archive_path = root.join("workspace/replays.jsonl");
    let mut archive = ReplayArchive::new(&archive_path, &live).unwrap();
    for (row, mut replay) in live.iter().zip(original.replays.iter().cloned()) {
        // A pipeline-generated event ID is not the case's prespecified frame
        // identity. The archive restores that identity before resealing.
        replay.case_id = "generated-event-case".into();
        reseal(&mut replay);
        archive
            .record(
                &row.key,
                EvaluationReplayCapture {
                    replay: Some(replay),
                    error: None,
                },
            )
            .unwrap();
    }
    assert!(archive.receipt().complete);
    archive.publish().unwrap();
    let prepared = prepare_calibration_export(
        jsonl(&live).as_slice(),
        jsonl(&original.labels).as_slice(),
        std::io::BufReader::new(fs::File::open(&archive_path).unwrap()),
        &clock(),
    )
    .unwrap();
    assert_eq!(prepared.encoded_artifact().unwrap(), expected);

    // The same original live frame also works through the offline CLI join;
    // no separately hand-authored observed frame or provider call is needed.
    private_write(&root.join("workspace/frame.jsonl"), &jsonl(&live));
    private_write(
        &root.join("workspace/labels.jsonl"),
        &jsonl(&original.labels),
    );
    let output = run(export_command(&root, "from-live.json"));
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["calibration_export"]["cases"], 9);
    assert_eq!(receipt["calibration_export"]["holdout_evaluated"], false);
    assert_eq!(
        fs::read(root.join("workspace/from-live.json")).unwrap(),
        expected
    );
}

#[test]
fn live_calibration_requires_the_sealed_original_row_and_complete_explicit_annotations() {
    let original = cohort();
    let mut bound = original.clone();
    bind_live_frame(&mut bound);
    prepare(&bound).unwrap();

    for mutation in ["context", "split", "family", "frame", "policy", "near-miss"] {
        let mut changed = bound.clone();
        match mutation {
            "context" => {
                changed.frame[0]["context"]["current_request"]["text"] =
                    json!("A different request with the same case ID");
            }
            "split" => changed.frame[0]["split"] = json!("validation"),
            "family" => changed.frame[0]["key"]["family_id"] = json!("different-family"),
            "frame" => {
                for row in &mut changed.frame {
                    row["key"]["frame_id"] = json!("different-frame");
                }
            }
            "policy" => {
                for row in &mut changed.frame {
                    row["key"]["policy_id"] = json!("different-policy");
                }
            }
            _ => changed.frame[0]["near_miss"] = json!(true),
        }
        let error = match prepare(&changed) {
            Ok(_) => panic!("changed {mutation} accepted as the original live frame"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("sealed original evaluation row"),
            "{mutation}: {error}"
        );
    }

    let mut unbound = bound.clone();
    unbound.replays = original.replays.clone();
    let error = match prepare(&unbound) {
        Ok(_) => panic!("unbound captures accepted for live calibration"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("lacks its binding"), "{error}");
    // Ordinary observed-frame imports remain compatible with older captures.
    prepare(&original).unwrap();

    for mutation in [
        "missing-near-miss",
        "null-near-miss",
        "mixed-observations",
        "replicate",
        "case",
    ] {
        let mut changed = bound.clone();
        match mutation {
            "missing-near-miss" => {
                changed.frame[0]
                    .as_object_mut()
                    .unwrap()
                    .remove("near_miss");
            }
            "null-near-miss" => changed.frame[0]["near_miss"] = Value::Null,
            "mixed-observations" => changed.frame[0]["decision"] = json!("ranked"),
            "replicate" => changed.frame[0]["key"]["replicate"] = json!(1),
            _ => changed.frame[0]["key"]["case_id"] = json!("renamed-case"),
        }
        assert!(prepare(&changed).is_err(), "invalid live row: {mutation}");
    }
}

#[test]
fn live_frame_calibration_preserves_independent_label_chronology() {
    let mut original = cohort();
    bind_live_frame(&mut original);
    // A valid sealed row does not relax independent training chronology.
    original.labels[0].created_at_unix_ms = original.replays[0].local_evidence.as_of_unix_ms - 1;
    let error = match prepare(&original) {
        Ok(_) => panic!("early training judgment accepted"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("predates source case"),
        "{error}"
    );

    original.labels[0].created_at_unix_ms = 2000;
    let error = match prepare(&original) {
        Ok(_) => panic!("training judgment leaking into validation accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("strictly predate"), "{error}");
}

#[test]
fn live_frame_calibration_keeps_paid_cleanup_failures_in_the_full_cohort() {
    use skillranker::output::{ErrorKind, OutputDocument};

    let mut original = cohort();
    bind_live_frame(&mut original);
    let replay = &mut original.replays[4];
    let history = &mut replay.historical_decision;
    let usage = history["usage"].clone();
    history["decision"] = json!("unavailable");
    history["reason"] = json!("timeout");
    history["skills"] = json!([]);
    for field in [
        "needs_skill",
        "choice_confidence",
        "none_probability",
        "phase",
        "omitted_rank_mass",
    ] {
        history[field] = Value::Null;
    }
    history["error"] = OutputDocument::failure_with_details(
        ErrorKind::Timeout,
        "Cleanup completed after the deadline.",
        "Retry within the deadline.",
        false,
    )
    .as_value()["error"]
        .clone();
    reseal(replay);
    assert_eq!(replay.historical_decision["usage"], usage);
    let prepared = prepare(&original).unwrap();
    let bytes = prepared.encoded_artifact().unwrap();
    assert_eq!(prepared.receipt(&bytes).cases, 9);
    assert_eq!(prepared.receipt(&bytes).operational_failures, 1);
    let failed = &prepared.artifact.cases[4];
    assert!(failed.operationally_unavailable);
    assert!(failed.stage2_present);
    assert_eq!(failed.needs_skill_gate, Some(0.75));
    assert!(failed.none_probability.is_some());
    assert_eq!(failed.candidates.len(), 3);
    let report = run_calibration_from_bytes(&bytes).unwrap();
    assert_eq!(report.baseline_validation.total_cases, 3);
    assert_eq!(report.baseline_validation.operational_failures, 1);
    assert!(report.baseline_validation.total_loss >= 2);
    assert_eq!(report.selected_validation.operational_failures, 1);
}
