#![cfg(any(target_os = "linux", target_os = "macos"))]
//! A learned policy can produce the next calibration cohort without reconstructing
//! its active baseline from rounded score deltas or from the current mutable store.

#[path = "support/calibration_fixture.rs"]
mod calibration_fixture;
mod support;

use calibration_fixture::{fixture, reseal};
use serde::Serialize;
use serde_json::{Value, json};
use skillranker::evaluation::calibration::{PreparedCalibrationExport, prepare_calibration_export};
use skillranker::evaluation::{EvaluationError, EvaluationSplit, JudgedLabel};
use skillranker::learning::{
    CURRENT_PRIOR_POLICY_VERSION, PhasePriorCell, PooledPriorCell, PriorSnapshot,
    SerializedPriorSnapshot, apply_calibrated_policy, current_prior_delta,
    load_active_prior_snapshot, read_managed_policy_from_toml, rollback_managed_policy,
    run_calibration_from_bytes, save_active_prior_snapshot,
};
use skillranker::limits::DurationMillis;
use skillranker::replay::frozen::FrozenReplayInputs;
use skillranker::replay::{ReplayCase, execute_replay};
use skillranker::runtime::EntryClock;
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[derive(Clone)]
struct Cohort {
    frame: Vec<Value>,
    labels: Vec<JudgedLabel>,
    replays: Vec<ReplayCase>,
}

fn baseline_snapshot() -> SerializedPriorSnapshot {
    SerializedPriorSnapshot {
        schema_version: 1,
        as_of_unix_ms: 500,
        pooled: vec![
            PooledPriorCell {
                skill_id: "s_00".into(),
                content_hash: format!("{:064x}", 1),
                policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
                useful: 80,
                judged: 100,
            },
            // A baseline's identity includes cells beyond this frame's roster.
            PooledPriorCell {
                skill_id: "s_outside".into(),
                content_hash: format!("{:064x}", 2),
                policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
                useful: 1,
                judged: 8,
            },
        ],
        by_phase: vec![PhasePriorCell {
            skill_id: "s_00".into(),
            content_hash: format!("{:064x}", 1),
            policy_version: CURRENT_PRIOR_POLICY_VERSION.into(),
            phase: "debugging".into(),
            useful: 1,
            judged: 20,
        }],
    }
}

fn attach_snapshot(replay: &mut ReplayCase, raw: SerializedPriorSnapshot) {
    let snapshot = PriorSnapshot::from_serialized(raw.clone()).unwrap();
    let frozen = replay.frozen_inputs.as_mut().unwrap();
    for input in &mut frozen.numeric_inputs {
        let member = frozen
            .visible_roster
            .iter()
            .find(|member| member.skill_id == input.skill_id)
            .unwrap();
        input.prior_delta = current_prior_delta(&snapshot, &input.skill_id, &member.content_hash);
    }
    frozen.prior_snapshot = Some(raw);
    replay.local_evidence.scoring_profile.w_prior = 0.5;
    reseal(replay);
}

fn cohort() -> Cohort {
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
            let (mut record, mut label, mut replay) = fixture(1, &[0]);
            let sequence = cohort.frame.len();
            let case_id = format!("learned-case-{sequence}");
            let timestamp = start + index * 10;
            record.key.case_id = case_id.clone();
            record.key.family_id = format!("learned-family-{sequence}");
            record.split = split;
            label.case_id = case_id.clone();
            label.created_at_unix_ms = timestamp + 1;
            if index != 0 {
                label.acceptable_skills.clear();
                label.no_skill_needed = true;
                replay.recorded_responses.rerank.as_mut().unwrap().fits[0].fit = 0.35;
                replay.historical_decision["skills"][0]["fits"] = json!(0.35);
                let stage = &mut replay.frozen_inputs.as_mut().unwrap().stages[1];
                let mut response: Value =
                    serde_json::from_str(stage.response_json.as_ref().unwrap()).unwrap();
                let fit_key = format!("{}o000", skillranker::jev::rerank::FIT_PREFIX);
                response["answers"][&fit_key]["noul"] = json!(0.35);
                stage.response_json = Some(serde_json::to_string(&response).unwrap());
            }
            replay.case_id = case_id;
            replay.local_evidence.as_of_unix_ms = timestamp;
            replay.created_at_unix_ms = timestamp + 100;
            replay.historical_decision["event_id"] = json!(format!("learned-event-{sequence}"));
            attach_snapshot(&mut replay, baseline_snapshot());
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

fn prepare(cohort: &Cohort) -> Result<PreparedCalibrationExport, EvaluationError> {
    let clock = EntryClock::capture_with(
        DurationMillis::new("learned_export_total", 60_000, 60_000).unwrap(),
        DurationMillis::new("learned_export_cleanup", 200, 60_000).unwrap(),
    )
    .unwrap();
    prepare_calibration_export(
        jsonl(&cohort.frame).as_slice(),
        jsonl(&cohort.labels).as_slice(),
        jsonl(&cohort.replays).as_slice(),
        &clock,
    )
}

#[test]
fn learned_capture_exports_calibrates_checks_active_priors_and_rolls_back() {
    let cohort = cohort();
    let prepared = prepare(&cohort).unwrap();
    let expected = PriorSnapshot::from_serialized(baseline_snapshot()).unwrap();
    assert_eq!(
        prepared.artifact.baseline_prior_snapshot,
        Some(expected.to_serialized())
    );
    let bytes = prepared.encoded_artifact().unwrap();
    let report = run_calibration_from_bytes(&bytes).unwrap();
    assert_eq!(report.baseline_policy.w_prior, 0.5);
    assert!(report.baseline_prior_digest.is_some());
    assert!(report.promotable, "{}", report.promotion_reason);
    assert_eq!(report.baseline_validation.total_loss, 4);
    assert_eq!(report.selected_validation.total_loss, 0);
    assert_eq!(report.baseline_holdout.total_loss, 4);
    assert_eq!(report.selected_holdout.total_loss, 0);

    let home = support::private_store_dir("learned-export-apply");
    let config = home.join("config.toml");
    let state = home.join("state");
    fs::write(&config,
        "[network]\nenabled = false\n[ranking]\ngate = 0.3\nfits = 0.3\nw_fit = 1.0\nw_prior = 0.5\nw_phase = 0.0\ntop = 1\nshortlist = 8\n"
    ).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let before = fs::read(&config).unwrap();

    // Identical scalar settings are insufficient: the complete active aggregate
    // must still be the one captured before this independent cohort.
    let mut changed = baseline_snapshot();
    changed.pooled[1].useful = 2;
    save_active_prior_snapshot(&state, &PriorSnapshot::from_serialized(changed).unwrap()).unwrap();
    let error = apply_calibrated_policy(report.clone(), &config, &state).unwrap_err();
    assert!(error.to_string().contains("active learned priors differ"));
    assert_eq!(fs::read(&config).unwrap(), before);

    save_active_prior_snapshot(&state, &expected).unwrap();
    let applied = apply_calibrated_policy(report, &config, &state).unwrap();
    assert!(applied.applied);
    assert_eq!(
        read_managed_policy_from_toml(&config).unwrap().1,
        applied.selected_policy
    );
    rollback_managed_policy(&applied.revision_id, true, &config, &state).unwrap();
    assert_eq!(
        read_managed_policy_from_toml(&config).unwrap().1,
        applied.baseline_policy
    );
    assert_eq!(
        load_active_prior_snapshot(&state)
            .unwrap()
            .unwrap()
            .to_serialized(),
        expected.to_serialized()
    );
    assert!(
        fs::read_to_string(&config)
            .unwrap()
            .contains("enabled = false")
    );
}

#[test]
fn equivalent_cell_order_and_hash_spelling_share_one_complete_baseline() {
    let mut cohort = cohort();
    let mut reordered = baseline_snapshot();
    reordered.pooled.reverse();
    for cell in &mut reordered.pooled {
        cell.content_hash = format!("blake3:{}", cell.content_hash);
    }
    for cell in &mut reordered.by_phase {
        cell.content_hash = format!("blake3:{}", cell.content_hash);
    }
    attach_snapshot(&mut cohort.replays[4], reordered);
    let prepared = prepare(&cohort).unwrap();
    assert_eq!(
        prepared.artifact.baseline_prior_snapshot,
        Some(
            PriorSnapshot::from_serialized(baseline_snapshot())
                .unwrap()
                .to_serialized()
        )
    );
    // Runtime and calibration use pooled v1 evidence, not an inferred phase cell.
    assert!(
        cohort.replays[4]
            .frozen_inputs
            .as_ref()
            .unwrap()
            .numeric_inputs[0]
            .prior_delta
            > 0.0
    );
}

#[test]
fn mixed_prior_snapshots_cannot_be_exported_as_one_baseline() {
    let mut cohort = cohort();
    let mut different = baseline_snapshot();
    different.as_of_unix_ms += 1;
    attach_snapshot(&mut cohort.replays[4], different);
    let error = prepare(&cohort).err().expect("mixed baseline must fail");
    assert!(
        error
            .to_string()
            .contains("different frozen baseline prior snapshots")
    );
}

#[test]
fn old_delta_only_captures_remain_readable_but_cannot_claim_a_learned_baseline() {
    let mut cohort = cohort();
    for replay in &mut cohort.replays {
        replay.frozen_inputs.as_mut().unwrap().prior_snapshot = None;
        reseal(replay);
        let encoded = serde_json::to_value(&replay).unwrap();
        assert!(encoded["frozen_inputs"].get("prior_snapshot").is_none());
        let parsed = ReplayCase::from_json_bytes(&serde_json::to_vec(&encoded).unwrap()).unwrap();
        let replayed = execute_replay(&parsed, None).unwrap();
        assert_eq!(
            replayed.document.as_value()["recomputed"]["decision"],
            "ranked"
        );
    }
    let error = prepare(&cohort).err().expect("missing baseline must fail");
    assert!(
        error
            .to_string()
            .contains("cannot reconstruct a baseline prior snapshot")
    );
}

#[test]
fn snapshot_validation_binds_version_time_policy_revision_and_scored_delta() {
    let original = cohort().replays.remove(0);
    let mut tampered = original.clone();
    tampered
        .frozen_inputs
        .as_mut()
        .unwrap()
        .prior_snapshot
        .as_mut()
        .unwrap()
        .pooled[1]
        .useful += 1;
    assert!(
        tampered
            .validate()
            .unwrap_err()
            .to_string()
            .contains("digest mismatch")
    );

    for mutation in 0..8 {
        let mut replay = original.clone();
        let as_of = replay.local_evidence.as_of_unix_ms;
        let frozen = replay.frozen_inputs.as_mut().unwrap();
        let raw = frozen.prior_snapshot.as_mut().unwrap();
        match mutation {
            0 => raw.schema_version = 2,
            1 => raw.as_of_unix_ms = as_of,
            2 => raw.pooled[0].policy_version = "foreign".into(),
            3 => raw.pooled[0].useful = raw.pooled[0].judged + 1,
            4 => raw.pooled.push(raw.pooled[0].clone()),
            5 => {
                raw.pooled[0].content_hash = format!("{:064x}", 3);
                raw.by_phase[0].content_hash = format!("{:064x}", 3);
            }
            6 => frozen.numeric_inputs[0].prior_delta = 0.0,
            7 => replay.local_evidence.scoring_profile.w_prior = 0.0,
            _ => unreachable!(),
        }
        // Even a newly sealed artifact cannot turn inconsistent evidence valid.
        FrozenReplayInputs::seal(&mut replay).unwrap();
        assert!(
            replay.validate().is_err(),
            "invalid prior mutation {mutation}"
        );
    }
}

#[test]
fn capture_bounds_and_secret_filter_cover_prior_aggregates() {
    let original = cohort().replays.remove(0);
    let mut oversized = original.clone();
    oversized
        .frozen_inputs
        .as_mut()
        .unwrap()
        .prior_snapshot
        .as_mut()
        .unwrap()
        .pooled[1]
        .content_hash = "a".repeat(skillranker::limits::CONFIG_FILE_BYTES.max());
    assert!(
        oversized
            .validate()
            .unwrap_err()
            .to_string()
            .contains("byte bound")
    );

    let mut secret = original;
    let token = format!("ghp_{}", "a".repeat(36));
    secret
        .frozen_inputs
        .as_mut()
        .unwrap()
        .prior_snapshot
        .as_mut()
        .unwrap()
        .pooled[1]
        .skill_id = token.clone();
    let error = secret.validate().unwrap_err().to_string();
    assert!(error.contains("sensitive values"));
    assert!(!error.contains(&token));
}

#[test]
fn foreign_computation_profiles_remain_readable_without_exporting_calibration() {
    let mut cohort = cohort();
    cohort.replays[0]
        .frozen_inputs
        .as_mut()
        .unwrap()
        .numeric_profile
        .probe_digest = "a".repeat(64);
    reseal(&mut cohort.replays[0]);
    let replayed = execute_replay(&cohort.replays[0], None).unwrap();
    assert_eq!(replayed.document.as_value()["run_status"], "partial");
    assert!(prepare(&cohort).is_err());
}
