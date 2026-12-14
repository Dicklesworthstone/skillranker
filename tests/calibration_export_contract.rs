#![cfg(unix)]
//! Independently judged frozen frames become consumable calibration artifacts
//! without scoring holdout outcomes or overwriting a previous private export.

#[path = "support/calibration_fixture.rs"]
mod calibration_fixture;

use calibration_fixture::{fixture, reseal, unavailable};
use serde::Serialize;
use serde_json::{Value, json};
use skillranker::evaluation::batch::LiveEvaluationCase;
use skillranker::evaluation::calibration::{
    CalibrationExportMode, PreparedCalibrationExport, prepare_calibration_export,
    prepare_calibration_export_with_options,
};
use skillranker::evaluation::replay_archive::{ReplayArchive, live_frame_digest};
use skillranker::evaluation::{
    EvaluationCaseRecord, EvaluationError, EvaluationSplit, JudgedLabel,
};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, CalibrationArtifact, PriorJudgmentRecord, PriorSnapshot,
    PriorTrainingEvidenceStatus, current_prior_delta, run_calibration_from_bytes,
};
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

fn prepare_thresholds_only(cohort: &Cohort) -> Result<PreparedCalibrationExport, EvaluationError> {
    prepare_calibration_export_with_options(
        jsonl(&cohort.frame).as_slice(),
        jsonl(&cohort.labels).as_slice(),
        jsonl(&cohort.replays).as_slice(),
        3,
        CalibrationExportMode::ThresholdsOnly,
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

/// A fixed benchmark is judged before fresh captures. Both stages were
/// measured, but the captured production policy correctly kept its low gate.
fn prejudged_low_gate_cohort() -> Cohort {
    use skillranker::jev::wide;

    let mut cohort = cohort();
    for (label, replay) in cohort.labels.iter_mut().zip(&mut cohort.replays) {
        label.created_at_unix_ms = 500;
        if !label.no_skill_needed {
            label.acceptable_skills = BTreeSet::from(["s_00".into()]);
        }
        let need = if label.no_skill_needed { 0.1 } else { 0.28 };
        let context_suffices = 1.0 - need;
        let gate = wide::needs_skill(need, need, context_suffices);
        let stage = &mut replay.frozen_inputs.as_mut().unwrap().stages[0];
        let mut response: Value =
            serde_json::from_str(stage.response_json.as_ref().unwrap()).unwrap();
        for (question, answer) in [
            (wide::GATE_SPECIALIZED_METHOD, need),
            (wide::GATE_MATERIAL_HELP, need),
            (wide::GATE_CONTEXT_SUFFICES, context_suffices),
        ] {
            response["answers"][question]["noul"] = json!(answer);
        }
        stage.response_json = Some(serde_json::to_string(&response).unwrap());
        replay.recorded_responses.wide.as_mut().unwrap().gate_score = Some(gate);
        let history = &mut replay.historical_decision;
        history["needs_skill"] = json!(gate);
        history["decision"] = json!("abstain");
        history["reason"] = json!("low-need");
        history["skills"] = json!([]);
        history["roster"]["shortlist"] = json!(0);
        history["omitted_rank_mass"] = Value::Null;
        reseal(replay);
    }
    bind_live_frame(&mut cohort);
    cohort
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
    assert!(!receipt.thresholds_only);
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
    let prepared = prepare(&routed).unwrap();
    let identity = prepared.artifact.inference_identity.as_ref().unwrap();
    assert_eq!(identity.provider, "typesafe");
    assert_eq!(identity.requested_model, "jev-latest");
    assert_eq!(identity.returned_models["wide"], "jev-latest");
    assert_eq!(identity.returned_models["rerank"], "rerank-001");
    assert!(identity.is_complete());
    let report = run_calibration_from_bytes(&prepared.encoded_artifact().unwrap()).unwrap();
    assert_eq!(report.inference_identity.as_ref(), Some(identity));
    assert_eq!(report.inference_digest, Some(identity.digest()));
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
fn calibration_inference_identity_preserves_missing_stage_observations() {
    for scenario in [
        "local",
        "pre-request-failure",
        "unanswered-wide",
        "wide-only-failure",
    ] {
        let mut cohort = prejudged_low_gate_cohort();
        for replay in &mut cohort.replays {
            if scenario == "local" {
                local_admission_abstention(replay);
                continue;
            }
            let mut wide_request = replay.frozen_inputs.as_ref().unwrap().stages[0].clone();
            let (mut observed, _, _) = fixture(3, &[0, 1, 2]);
            unavailable(&mut observed, replay, scenario == "wide-only-failure");
            if scenario == "unanswered-wide" {
                wide_request.response_json = None;
                replay
                    .frozen_inputs
                    .as_mut()
                    .unwrap()
                    .stages
                    .push(wide_request);
                reseal(replay);
            }
        }
        let prepared = prepare_thresholds_only(&cohort).unwrap();
        let bytes = prepared.encoded_artifact().unwrap();
        let report = run_calibration_from_bytes(&bytes).unwrap();
        assert!(!report.promotable);
        assert_eq!(
            report.inference_identity,
            prepared.artifact.inference_identity
        );
        if matches!(scenario, "local" | "pre-request-failure") {
            assert!(report.inference_identity.is_none(), "{scenario}");
            assert!(report.inference_digest.is_none());
        } else {
            let identity = report.inference_identity.unwrap();
            assert_eq!(identity.provider, "typesafe");
            assert_eq!(identity.requested_model, "jev-latest");
            assert!(!identity.is_complete());
            assert!(!identity.returned_models.contains_key("rerank"));
            if scenario == "unanswered-wide" {
                assert!(identity.returned_models.is_empty());
            } else {
                assert_eq!(identity.returned_models["wide"], "jev-latest");
            }
            assert_eq!(report.inference_digest, Some(identity.digest()));
        }
        assert_eq!(report.baseline_holdout.total_cases, 3);
        assert_eq!(
            report.baseline_holdout.operational_failures,
            if scenario == "local" { 0 } else { 3 }
        );
    }
}

#[test]
fn legacy_calibration_remains_replayable_without_inventing_model_provenance() {
    let prepared = prepare(&cohort()).unwrap();
    let bytes = prepared.encoded_artifact().unwrap();
    let complete = run_calibration_from_bytes(&bytes).unwrap();
    let mut artifact: Value = serde_json::from_slice(&bytes).unwrap();
    artifact
        .as_object_mut()
        .unwrap()
        .remove("inference_identity");
    let legacy = run_calibration_from_bytes(&serde_json::to_vec(&artifact).unwrap()).unwrap();
    assert!(legacy.inference_identity.is_none());
    assert!(legacy.inference_digest.is_none());
    assert_eq!(legacy.baseline_validation, complete.baseline_validation);
    assert_eq!(legacy.selected_validation, complete.selected_validation);
    assert_eq!(legacy.selected_holdout, complete.selected_holdout);
    assert_eq!(legacy.selected_policy, complete.selected_policy);

    for identity in [
        json!({"provider":"local", "requested_model":"jev-latest", "returned_models":{}}),
        json!({"provider":"typesafe", "requested_model":"", "returned_models":{}}),
        json!({"provider":"typesafe", "requested_model":"jev-latest", "returned_models":{"wide":"bad\nmodel"}}),
        json!({"provider":"typesafe", "requested_model":"jev-latest", "returned_models":{"invented-stage":"jev-latest"}}),
        json!({"provider":"typesafe", "requested_model":"x".repeat(513), "returned_models":{}}),
    ] {
        artifact["inference_identity"] = identity;
        assert!(run_calibration_from_bytes(&serde_json::to_vec(&artifact).unwrap()).is_err());
    }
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
    for prepared in [
        prepare(&cohort).unwrap(),
        prepare_thresholds_only(&cohort).unwrap(),
    ] {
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
        assert_eq!(report.selected_validation.total_cases, 3);
        assert_eq!(report.selected_validation.operational_failures, 1);
    }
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
fn calibration_never_turns_missing_judgments_into_negative_prior_examples() {
    let cohort = cohort();
    let mut labels = cohort
        .labels
        .iter()
        .map(|label| serde_json::to_value(label).unwrap())
        .collect::<Vec<_>>();
    assert!(!cohort.labels[0].no_skill_needed);
    let first = labels[0].as_object_mut().unwrap();
    first.remove("acceptable_skills");
    first.remove("no_skill_needed");
    let prepare = |labels: &[Value]| {
        prepare_calibration_export(
            jsonl(&cohort.frame).as_slice(),
            jsonl(labels).as_slice(),
            jsonl(&cohort.replays).as_slice(),
            &clock(),
        )
    };
    assert!(matches!(
        prepare(&labels),
        Err(EvaluationError::InvalidField(_))
    ));
    labels[0]["acceptable_skills"] = json!(["s_00", "s_00"]);
    assert!(matches!(
        prepare(&labels),
        Err(EvaluationError::InvalidField(_))
    ));
    labels[0] = serde_json::to_value(&cohort.labels[0]).unwrap();
    // A deliberately empty set remains valid without the optional flag.
    assert!(cohort.labels[1].no_skill_needed);
    labels[1].as_object_mut().unwrap().remove("no_skill_needed");
    assert!(prepare(&labels).is_ok());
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
fn thresholds_only_cli_exports_prejudged_live_cases_without_rewriting_labels() {
    let root = root();
    let cohort = prejudged_low_gate_cohort();
    write_inputs(&root, &cohort);
    let labels_path = root.join("workspace/labels.jsonl");
    let labels = fs::read(&labels_path).unwrap();

    // The default continues to refuse fitting priors from an earlier label.
    let output = run(export_command(&root, "default.json"));
    assert_ne!(output.status.code(), Some(0));
    assert!(!root.join("workspace/default.json").exists());

    let mut command = export_command(&root, "thresholds.json");
    command.arg("--calibration-thresholds-only");
    let output = run(command);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["calibration_export"]["thresholds_only"], true);
    assert_eq!(receipt["calibration_export"]["training_judgments"], 0);
    assert_eq!(receipt["calibration_export"]["training_sources"], 0);
    assert_eq!(receipt["calibration_export"]["holdout_evaluated"], false);
    let destination = root.join("workspace/thresholds.json");
    assert_eq!(
        fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let bytes = fs::read(&destination).unwrap();
    let report = run_calibration_from_bytes(&bytes).unwrap();
    assert!(report.promotable);
    assert_eq!(report.selected_policy.gate_threshold, 0.25);
    assert!(report.prior_snapshot.is_none());
    assert_eq!(fs::read(&labels_path).unwrap(), labels);

    // The independent cohort minimum composes with the new scope.
    let mut command = export_command(&root, "too-small.json");
    command.args(["--calibration-thresholds-only", "--min-split-cases", "4"]);
    let output = run(command);
    assert_ne!(output.status.code(), Some(0));
    assert!(!root.join("workspace/too-small.json").exists());

    // The exact exported binding survives the public monitor/apply workflow.
    // The model_id is an experiment label, deliberately unlike the observed
    // model aliases; it cannot be mistaken for provider evidence.
    let config_dir = root.join("config/sr");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&config_dir)
        .unwrap();
    private_write(&config_dir.join("config.toml"), b"[ranking]\ntop = 1\n");
    let state = root.join("state");
    let monitor = json!({
        "schema_version":2, "alpha_total":0.05, "first_epoch_alpha":0.03,
        "prespecified_order":["fresh-controlled-family"],
        "cohort":{
            "endpoint":skillranker::learning::MONITOR_ENDPOINT,
            "unit_definition":skillranker::learning::MONITOR_UNIT_DEFINITION,
            "rubric_id":"independent-rubric", "baseline_id":"frozen-control",
            "baseline_policy":report.baseline_policy, "policy":report.selected_policy,
            "policy_version":"ranking-v1", "model_id":"experiment-label-only",
            "inference_identity":report.inference_identity,
            "population_id":"prospective-population", "schedule_id":"fresh-order",
            "adjudication_policy_id":"frozen-deadlines"
        },
        "units":[], "restarts":[]
    });
    private_write(
        &root.join("workspace/monitor.json"),
        &serde_json::to_vec(&monitor).unwrap(),
    );
    let mut monitor_command = self::command(&root);
    monitor_command
        .args([
            "calibrate",
            "--monitor",
            "monitor.json",
            "--apply",
            "--json",
            "--dir",
        ])
        .arg(&state);
    let output = run(monitor_command);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let monitored: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(monitored["inference_status"], "active");

    let mut apply_command = self::command(&root);
    apply_command
        .args([
            "calibrate",
            "--evaluation",
            "thresholds.json",
            "--apply",
            "--json",
            "--dir",
        ])
        .arg(&state);
    let output = run(apply_command);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let applied: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(
        applied["inference_identity"],
        monitor["cohort"]["inference_identity"]
    );
    assert_eq!(
        applied["inference_digest"],
        serde_json::to_value(report.inference_digest).unwrap()
    );
}

#[test]
fn thresholds_only_cli_requires_an_explicit_calibration_destination() {
    let root = root();
    let mut command = command(&root);
    command.args([
        "eval",
        "--dataset",
        "missing-frame.jsonl",
        "--labels",
        "missing-labels.jsonl",
        "--calibration-thresholds-only",
        "--json",
    ]);
    let output = run(command);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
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
fn thresholds_only_exports_prejudged_complete_stages_and_can_lower_the_gate() {
    let cohort = prejudged_low_gate_cohort();
    let original_labels = jsonl(&cohort.labels);
    let error = match prepare(&cohort) {
        Ok(_) => panic!("default prior fitting accepted judgments predating their source"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("predates source case"),
        "{error}"
    );

    let prepared = prepare_thresholds_only(&cohort).unwrap();
    let bytes = prepared.encoded_artifact().unwrap();
    let receipt = prepared.receipt(&bytes);
    assert_eq!(receipt.artifact_schema_version, 4);
    assert!(receipt.thresholds_only);
    assert_eq!(receipt.cases, 9);
    assert_eq!(receipt.training_judgments, 0);
    assert_eq!(receipt.training_sources, 0);
    assert!(!receipt.holdout_evaluated);
    assert!(prepared.artifact.training_judgments.is_empty());
    assert!(prepared.artifact.training_case_bindings.is_empty());
    assert_eq!(prepared.artifact.candidate_policies.len(), 16);
    let baseline = prepared.artifact.baseline_policy.as_ref().unwrap();
    for policy in &prepared.artifact.candidate_policies {
        let mut frozen_non_thresholds = policy.clone();
        frozen_non_thresholds.gate_threshold = baseline.gate_threshold;
        frozen_non_thresholds.fit_threshold = baseline.fit_threshold;
        assert_eq!(&frozen_non_thresholds, baseline);
    }
    assert!(
        prepared
            .artifact
            .cases
            .iter()
            .all(|case| case.stage2_present)
    );
    let document = prepared.preparation_report(&bytes).unwrap();
    assert_eq!(
        document.as_value()["calibration_export"]["thresholds_only"],
        true
    );
    assert!(document.as_value().get("selected_holdout").is_none());

    let report = run_calibration_from_bytes(&bytes).unwrap();
    assert_eq!(report.baseline_validation.total_loss, 2);
    assert_eq!(report.selected_validation.total_loss, 0);
    assert_eq!(report.baseline_holdout.total_loss, 2);
    assert_eq!(report.selected_holdout.total_loss, 0);
    assert_eq!(report.selected_policy.gate_threshold, 0.25);
    assert_eq!(report.selected_policy.w_prior, 0.0);
    assert_eq!(
        report.prior_training_evidence.status,
        PriorTrainingEvidenceStatus::NoJudgments
    );
    assert_eq!(report.prior_training_evidence.judgments_used, 0);
    assert!(report.prior_snapshot.is_none());
    assert!(report.promotable);
    assert!(!report.applied);
    assert_eq!(jsonl(&cohort.labels), original_labels);
}

#[test]
fn thresholds_only_keeps_frozen_learned_priors_weights_and_shortlist() {
    let mut cohort = prejudged_low_gate_cohort();
    let snapshot = PriorSnapshot::from_judgments(
        &[PriorJudgmentRecord {
            event_id: "earlier-independent-case".into(),
            skill_id: "s_00".into(),
            content_hash: format!("{:064x}", 1),
            policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
            phase: Some("debugging".into()),
            useful: true,
            label_source: "independent_judgment".into(),
            judged_at_unix_ms: 100,
        }],
        600,
    )
    .unwrap();
    let serialized = snapshot.to_serialized();
    assert!(!snapshot.is_empty());
    for replay in &mut cohort.replays {
        let profile = &mut replay.local_evidence.scoring_profile;
        profile.w_fit = 0.8;
        profile.w_prior = 0.4;
        profile.w_phase = 0.1;
        profile.top_k = 2;
        profile.shortlist_m = Some(5);
        let frozen = replay.frozen_inputs.as_mut().unwrap();
        frozen.prior_snapshot = Some(serialized.clone());
        for input in &mut frozen.numeric_inputs {
            let member = frozen
                .visible_roster
                .iter()
                .find(|member| member.skill_id == input.skill_id)
                .unwrap();
            input.prior_delta =
                current_prior_delta(&snapshot, &input.skill_id, &member.content_hash);
        }
        reseal(replay);
    }
    let prepared = prepare_thresholds_only(&cohort).unwrap();
    assert_eq!(
        prepared.artifact.baseline_prior_snapshot.as_ref(),
        Some(&serialized)
    );
    let baseline = prepared.artifact.baseline_policy.as_ref().unwrap();
    assert_eq!(baseline.w_prior, 0.4);
    for policy in &prepared.artifact.candidate_policies {
        assert_eq!(policy.w_fit, baseline.w_fit);
        assert_eq!(policy.w_prior, baseline.w_prior);
        assert_eq!(policy.w_phase, baseline.w_phase);
        assert_eq!(policy.top_k, baseline.top_k);
        assert_eq!(policy.shortlist_m, baseline.shortlist_m);
    }
    let report = run_calibration_from_bytes(&prepared.encoded_artifact().unwrap()).unwrap();
    assert!(report.promotable);
    assert_eq!(report.selected_policy.gate_threshold, 0.25);
    assert_eq!(report.selected_policy.w_prior, 0.4);
    assert_eq!(report.selected_policy.shortlist_m, 5);
    assert_eq!(report.baseline_prior_snapshot.as_ref(), Some(&serialized));
    assert_eq!(report.prior_snapshot.as_ref(), Some(&serialized));
    assert_eq!(report.selected_prior_digest, report.baseline_prior_digest);
    assert_eq!(report.prior_training_evidence.judgments_used, 0);
}

#[test]
fn thresholds_only_does_not_impute_an_unanswered_supplemental_stage() {
    let mut cohort = prejudged_low_gate_cohort();
    let replay = &mut cohort.replays[3];
    replay.recorded_responses.rerank = None;
    replay.frozen_inputs.as_mut().unwrap().stages[1].response_json = None;
    replay.manifest.stages_recorded = vec!["wide".into()];
    replay.historical_decision["choice_confidence"] = Value::Null;
    replay.historical_decision["none_probability"] = Value::Null;
    replay.historical_decision["usage"] = json!({
        "requests":1, "http_attempts":2, "input_tokens":100,
        "output_tokens":10, "unknown_usage_attempts":1,
    });
    reseal(replay);
    let prepared = prepare_thresholds_only(&cohort).unwrap();
    assert_eq!(prepared.artifact.cases.len(), 9);
    let missing = &prepared.artifact.cases[3];
    assert!(!missing.operationally_unavailable);
    assert!(!missing.stage2_present);
    assert!(missing.candidates.is_empty());
    let report = run_calibration_from_bytes(&prepared.encoded_artifact().unwrap()).unwrap();
    assert!(report.non_estimable_candidates > 0);
    assert_eq!(report.selected_policy, report.baseline_policy);
    assert_eq!(report.selected_validation.total_cases, 3);
    assert!(!report.promotable);
}

#[test]
fn thresholds_only_still_requires_complete_bound_evidence_and_a_later_holdout() {
    use skillranker::jev::codec::{Request, RequestFormat};

    for mutation in [
        "missing-label",
        "mixed-provider",
        "mixed-requested-model",
        "mixed-returned-model",
        "changed-frame",
        "holdout-before-validation",
        "missing-priors",
    ] {
        let mut cohort = prejudged_low_gate_cohort();
        match mutation {
            "missing-label" => {
                cohort.labels.pop();
            }
            "changed-frame" => {
                cohort.frame[0]["context"]["current_request"]["text"] = json!("A different task.");
            }
            "mixed-provider" => {
                let replay = &mut cohort.replays[4];
                let frozen = replay.frozen_inputs.as_mut().unwrap();
                frozen.provider = "cloudflare".into();
                for stage in &mut frozen.stages {
                    stage.request_format = "cloudflare".into();
                    let request = Request::from_json(stage.request_json.as_bytes()).unwrap();
                    stage.wire_request_json =
                        String::from_utf8(request.to_wire_json(RequestFormat::Cloudflare).unwrap())
                            .unwrap();
                }
                reseal(replay);
            }
            "mixed-requested-model" => {
                let replay = &mut cohort.replays[4];
                replay.manifest.model = Some("another-model".into());
                for stage in &mut replay.frozen_inputs.as_mut().unwrap().stages {
                    stage.request_json = stage.request_json.replace("jev-latest", "another-model");
                    stage.wire_request_json = stage
                        .wire_request_json
                        .replace("jev-latest", "another-model");
                }
                reseal(replay);
            }
            "mixed-returned-model" => {
                let replay = &mut cohort.replays[4];
                let answer = replay.frozen_inputs.as_mut().unwrap().stages[1]
                    .response_json
                    .as_mut()
                    .unwrap();
                *answer = answer.replace("jev-latest", "rerank-002");
                reseal(replay);
            }
            "holdout-before-validation" => {
                cohort.replays[3].local_evidence.as_of_unix_ms = 3100;
                cohort.replays[3].created_at_unix_ms = 3200;
                reseal(&mut cohort.replays[3]);
            }
            "missing-priors" => {
                for replay in &mut cohort.replays {
                    replay.local_evidence.scoring_profile.w_prior = 0.5;
                    reseal(replay);
                }
            }
            _ => unreachable!(),
        }
        assert!(
            prepare_thresholds_only(&cohort).is_err(),
            "accepted {mutation}"
        );
    }
    let cohort = prejudged_low_gate_cohort();
    let error = prepare_calibration_export_with_options(
        jsonl(&cohort.frame).as_slice(),
        jsonl(&cohort.labels).as_slice(),
        jsonl(&cohort.replays).as_slice(),
        4,
        CalibrationExportMode::ThresholdsOnly,
        &clock(),
    )
    .err()
    .expect("threshold-only mode must retain the prespecified split minimum");
    assert!(
        error.to_string().contains("minimum required is 4"),
        "{error}"
    );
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

fn learned_prejudged_cohort() -> (Cohort, skillranker::learning::SerializedPriorSnapshot) {
    let mut cohort = prejudged_low_gate_cohort();
    let snapshot = PriorSnapshot::from_judgments(
        &[PriorJudgmentRecord {
            event_id: "earlier-independent-case".into(),
            skill_id: "s_00".into(),
            content_hash: format!("{:064x}", 1),
            policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
            phase: None,
            useful: true,
            label_source: "independent_judgment".into(),
            judged_at_unix_ms: 100,
        }],
        900,
    )
    .unwrap();
    let serialized = snapshot.to_serialized();
    for replay in &mut cohort.replays {
        replay.local_evidence.scoring_profile.w_prior = 0.4;
        let frozen = replay.frozen_inputs.as_mut().unwrap();
        frozen.prior_snapshot = Some(serialized.clone());
        for input in &mut frozen.numeric_inputs {
            let member = frozen
                .visible_roster
                .iter()
                .find(|member| member.skill_id == input.skill_id)
                .unwrap();
            input.prior_delta =
                current_prior_delta(&snapshot, &input.skill_id, &member.content_hash);
        }
        reseal(replay);
    }
    (cohort, serialized)
}

fn local_admission_abstention(replay: &mut ReplayCase) {
    let frozen = replay.frozen_inputs.as_mut().unwrap();
    frozen.provider = "local".into();
    frozen.stages.clear();
    frozen.numeric_inputs.clear();
    frozen.prior_snapshot = None;
    for member in &mut frozen.visible_roster {
        member.pre_fit_eligible = false;
    }
    replay.captured_request.candidate_options.clear();
    replay.recorded_responses.wide = None;
    replay.recorded_responses.rerank = None;
    replay.manifest.model = None;
    replay.manifest.stages_recorded.clear();
    let history = &mut replay.historical_decision;
    history["decision"] = json!("abstain");
    history["reason"] = json!("excluded");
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
    for field in ["eligible", "wide_candidates", "shortlist"] {
        history["roster"][field] = json!(0);
    }
    history["roster"]["partial"] = json!(false);
    history["roster"]["retrieval"] = json!("not-evaluated");
    history["roster"]["provenance"]["wide_set_id"] = Value::Null;
    history["roster"]["provenance"]["rerank_set_id"] = Value::Null;
    history["usage"] = json!({
        "requests":0, "http_attempts":0, "input_tokens":0,
        "output_tokens":0, "unknown_usage_attempts":0,
    });
    history["model"] = json!({
        "requested":null, "wide_returned":null,
        "rerank_returned":null, "immutable_revision":null,
    });
    history["cache"] = json!({
        "hit":false, "wide_hit":false, "rerank_hit":false,
        "age_ms":null, "stale":false,
    });
    reseal(replay);
}

#[test]
fn calibration_export_keeps_local_cases_in_a_mixed_learned_baseline() {
    let (mut cohort, snapshot) = learned_prejudged_cohort();
    for index in [0, 3, 6] {
        local_admission_abstention(&mut cohort.replays[index]);
    }
    let prepared = prepare_thresholds_only(&cohort).unwrap();
    let bytes = prepared.encoded_artifact().unwrap();
    assert_eq!(
        prepared.artifact.baseline_prior_snapshot.as_ref(),
        Some(&snapshot)
    );
    assert_eq!(prepared.receipt(&bytes).cases, 9);
    assert_eq!(prepared.receipt(&bytes).operational_failures, 0);
    for index in [0, 3, 6] {
        let local = &prepared.artifact.cases[index];
        assert!(local.local_advisory_abstention);
        assert!(!local.operationally_unavailable);
        assert!(!local.stage2_present);
        assert!(local.needs_skill_gate.is_none());
    }
    let report = run_calibration_from_bytes(&bytes).unwrap();
    assert_eq!(report.baseline_validation.total_cases, 3);
    assert_eq!(report.baseline_validation.total_loss, 2);
    assert_eq!(report.selected_validation.total_loss, 1);
    assert_eq!(report.selected_holdout.total_cases, 3);
    assert_eq!(report.selected_holdout.total_loss, 1);
    assert_eq!(report.prior_snapshot.as_ref(), Some(&snapshot));
    assert_eq!(report.selected_prior_digest, report.baseline_prior_digest);
    cohort.replays.reverse();
    assert_eq!(
        prepare_thresholds_only(&cohort)
            .unwrap()
            .encoded_artifact()
            .unwrap(),
        bytes
    );
}

#[test]
fn calibration_export_never_invents_or_ignores_learned_baseline_snapshots() {
    for mutation in [
        "all-local-without-snapshot",
        "missing-scored-snapshot",
        "mixed-local-snapshot",
    ] {
        let (mut cohort, snapshot) = learned_prejudged_cohort();
        local_admission_abstention(&mut cohort.replays[0]);
        match mutation {
            "all-local-without-snapshot" => {
                for replay in &mut cohort.replays {
                    local_admission_abstention(replay);
                }
            }
            "missing-scored-snapshot" => {
                cohort.replays[4]
                    .frozen_inputs
                    .as_mut()
                    .unwrap()
                    .prior_snapshot = None;
                reseal(&mut cohort.replays[4]);
            }
            "mixed-local-snapshot" => {
                let mut different = snapshot;
                different.as_of_unix_ms = 800;
                cohort.replays[0]
                    .frozen_inputs
                    .as_mut()
                    .unwrap()
                    .prior_snapshot = Some(different);
                reseal(&mut cohort.replays[0]);
            }
            _ => unreachable!(),
        }
        assert!(
            prepare_thresholds_only(&cohort).is_err(),
            "accepted {mutation}"
        );
    }
}
