#![cfg(unix)]
//! Live replay retention binds original primary identities, preserves partial
//! evidence, and uses the same private atomic no-clobber export boundary.

#[path = "support/calibration_fixture.rs"]
mod calibration_fixture;

use calibration_fixture::{fixture, unavailable};
use serde_json::json;
use skillranker::evaluation::batch::LiveEvaluationCase;
use skillranker::evaluation::replay_archive::{ReplayArchive, live_frame_digest};
use skillranker::evaluation::{CaseKey, EvaluationSplit};
use skillranker::pipeline::EvaluationReplayCapture;
use skillranker::replay::ReplayCase;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn root() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = fs::canonicalize("/tmp").unwrap().join(format!(
        "sr-replay-archive-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    root
}

fn live(id: &str) -> LiveEvaluationCase {
    LiveEvaluationCase {
        schema_version: 1,
        key: CaseKey::new("frame", format!("family-{id}"), id, 0, "baseline"),
        split: EvaluationSplit::Holdout,
        context: json!({"current_request":{"text":"Diagnose the parser."}}),
        near_miss: Some(false),
    }
}

#[test]
fn archive_binds_ids_excludes_ablations_and_publishes_replayable_private_jsonl() {
    let root = root();
    let path = root.join("replays.jsonl");
    let first = live("declared-a");
    let second = live("declared-b");
    let mut replicate = first.clone();
    replicate.key.replicate = 1;
    let mut archive =
        ReplayArchive::new(&path, &[first.clone(), second.clone(), replicate.clone()]).unwrap();
    assert!(!path.exists(), "preflight creates no output file");
    assert!(archive.wants_case(&first));
    assert!(!archive.wants_case(&replicate));
    let mut ablation = first.clone();
    ablation.context["current_request"]["text"] = json!("A different context arm");
    assert!(!archive.wants_case(&ablation));

    let (_, _, replay) = fixture(3, &[0, 1, 2]);
    archive
        .record(
            &first.key,
            EvaluationReplayCapture {
                replay: Some(replay),
                error: None,
            },
        )
        .unwrap();
    assert!(!archive.wants_case(&first), "each primary is captured once");
    let (mut record, _, mut failure) = fixture(3, &[0, 1, 2]);
    unavailable(&mut record, &mut failure, true);
    let usage = failure.historical_decision["usage"].clone();
    archive
        .record(
            &second.key,
            EvaluationReplayCapture {
                replay: Some(failure),
                error: None,
            },
        )
        .unwrap();
    let receipt = archive.receipt();
    assert_eq!(receipt.declared_primary_cases, 2);
    assert_eq!(receipt.nonprimary_cases_excluded, 1);
    assert_eq!(receipt.captured_cases, 2);
    assert_eq!(receipt.missing_cases, 0);
    assert!(receipt.complete);
    archive.publish().unwrap();

    let bytes = fs::read(&path).unwrap();
    assert_eq!(receipt.bytes, bytes.len());
    assert_eq!(
        receipt.artifact_digest,
        blake3::hash(&bytes).to_hex().to_string()
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let cases: Vec<_> = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| ReplayCase::from_json_bytes(line).unwrap())
        .collect();
    assert_eq!(
        cases
            .iter()
            .map(|case| case.case_id.as_str())
            .collect::<Vec<_>>(),
        ["declared-a", "declared-b"]
    );
    assert_eq!(
        cases[0]
            .frozen_inputs
            .as_ref()
            .unwrap()
            .evaluation_frame_digest
            .as_deref(),
        Some(live_frame_digest(&first).unwrap().as_str())
    );
    assert_eq!(cases[1].historical_decision["decision"], "unavailable");
    assert_eq!(cases[1].historical_decision["usage"], usage);
}

#[test]
fn partial_and_empty_archives_never_claim_missing_primary_evidence() {
    let root = root();
    let cases = [live("failed-capture"), live("never-started")];
    let path = root.join("partial.jsonl");
    let mut archive = ReplayArchive::new(&path, &cases).unwrap();
    archive
        .record(
            &cases[0].key,
            EvaluationReplayCapture {
                replay: None,
                error: Some((6, "timeout", "capture timed out".into())),
            },
        )
        .unwrap();
    let receipt = archive.receipt();
    assert!(!receipt.complete);
    assert_eq!(receipt.captured_cases, 0);
    assert_eq!(receipt.missing_cases, 2);
    assert_eq!(receipt.capture_failures["timeout"], 1);
    archive.publish().unwrap();
    assert!(fs::read(path).unwrap().is_empty());

    let empty = ReplayArchive::new(&root.join("empty.jsonl"), &[]).unwrap();
    assert!(empty.receipt().complete);
    assert_eq!(empty.receipt().declared_primary_cases, 0);
    empty.publish().unwrap();
    assert_eq!(fs::metadata(root.join("empty.jsonl")).unwrap().len(), 0);
}

#[test]
fn archive_preflight_and_publication_both_refuse_existing_or_redirected_paths() {
    let root = root();
    let path = root.join("existing.jsonl");
    fs::write(&path, "keep me").unwrap();
    assert!(ReplayArchive::new(&path, &[]).is_err());
    let link = root.join("link.jsonl");
    symlink(&path, &link).unwrap();
    assert!(ReplayArchive::new(&link, &[]).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "keep me");

    let raced = root.join("raced.jsonl");
    let archive = ReplayArchive::new(&raced, &[]).unwrap();
    fs::write(&raced, "later writer").unwrap();
    assert!(archive.publish().is_err());
    assert_eq!(fs::read_to_string(&raced).unwrap(), "later writer");
    assert!(fs::read_dir(root).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".sr-partial")
    }));
}

#[test]
fn archive_rejects_ambiguous_or_foreign_primary_identities_before_publishing() {
    let root = root();
    let case = live("same-id");
    let mut collision = case.clone();
    collision.key.family_id = "another-family".into();
    let path = root.join("invalid.jsonl");
    assert!(ReplayArchive::new(&path, &[case.clone(), collision.clone()]).is_err());
    assert!(!path.exists());
    let mut archive = ReplayArchive::new(&path, &[case.clone()]).unwrap();
    assert!(
        archive
            .record(&collision.key, EvaluationReplayCapture::default())
            .is_err()
    );
    archive
        .record(&case.key, EvaluationReplayCapture::default())
        .unwrap();
    assert!(
        archive
            .record(&case.key, EvaluationReplayCapture::default())
            .is_err()
    );
    assert_eq!(archive.receipt().missing_cases, 1);
}
