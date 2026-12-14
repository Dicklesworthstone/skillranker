#![cfg(any(target_os = "linux", target_os = "macos"))]

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use skillranker::experiments::{
    GapObservationInput, analyze_coverage_gaps, validate_gap_observations,
};
use skillranker::runtime::ProcessInvocation;
use skillranker::storage::ledger::{
    DEFAULT_RETENTION_MS, GAP_EVENT_LIMIT, LedgerAccess, LedgerLocation, LedgerOpen, open_ledger,
};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn observation(id: &str) -> GapObservationInput {
    GapObservationInput {
        event_id: id.into(),
        decision: "abstain".into(),
        reason: "low-fit".into(),
        needs_skill: Some(0.8),
        max_fit: Some(0.1),
        negative_feedback: false,
        context_complete: Some(true),
        phase: Some("testing".into()),
    }
}

// Retained under the repository's no-deletion rule.
fn private_tree() -> PathBuf {
    let dir = PathBuf::from("/tmp").join(format!(
        "sr-gaps-evidence-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    dir
}

fn run(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sr"))
        .args(args)
        .arg("--dir")
        .arg(dir)
        .arg("--json")
        .output()
        .unwrap()
}

fn initialized_ledger() -> (PathBuf, Connection) {
    let dir = private_tree();
    let invocation = ProcessInvocation::enter().unwrap();
    let cx = invocation.request_cx().unwrap();
    let LedgerOpen::Ready(store) = open_ledger(
        &invocation,
        &cx,
        LedgerAccess::Initialize,
        LedgerLocation::Directory(dir.clone()),
    )
    .unwrap() else {
        panic!("initialized ledger must be ready")
    };
    let path = store.database_path();
    let connection = Connection::open(path).unwrap();
    drop(store);
    assert!(invocation.shutdown());
    (dir, connection)
}

fn add_event(connection: &Connection, id: &str, decision: &str, reason: &str, timestamp: i64) {
    connection
        .execute(
            "INSERT INTO ranking_events (event_id, workspace_root, session_id, agent_branch,
         mode_channel, policy_version, schema_version, decision, reason, exposure_state,
         elapsed_ms, created_at_unix_ms)
         VALUES (?1, '/workspace', 'session', 'main', 'cli', 'v1', 1, ?2, ?3, 'generated', 1, ?4)",
            params![id, decision, reason, timestamp],
        )
        .unwrap();
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[test]
fn missing_fit_need_or_context_cannot_become_a_high_need_low_fit_claim() {
    let mut no_fit = observation("missing-fit");
    no_fit.max_fit = None;
    let mut no_need = observation("missing-need");
    no_need.needs_skill = None;
    let mut unknown_context = observation("unknown-context");
    unknown_context.context_complete = None;
    let mut degraded = observation("degraded");
    degraded.context_complete = Some(false);
    let report = analyze_coverage_gaps(&[
        no_fit,
        no_need,
        unknown_context,
        degraded,
        observation("measured-positive"),
    ]);
    assert_eq!(report.suspected_gap_events, 1);
    assert_eq!(report.missing_estimate_events, 2);
    assert_eq!(report.unknown_context_events, 1);
    assert_eq!(report.degraded_context_excluded, 1);
    assert_eq!(report.clusters[0].example_event_ids, ["measured-positive"]);

    let mut judged = observation("judged-with-unknown-context");
    judged.context_complete = None;
    judged.needs_skill = None;
    judged.max_fit = None;
    judged.negative_feedback = true;
    let report = analyze_coverage_gaps(&[judged]);
    assert_eq!(report.suspected_gap_events, 1);
    assert_eq!(report.clusters[0].unknown_context_events, 1);
    assert_eq!(
        report.clusters[0].category,
        "judged-not-useful-or-missing-alternative"
    );
}

#[test]
fn imported_observations_reject_duplicates_invalid_estimates_and_terminal_controls() {
    assert!(validate_gap_observations(&[observation("valid")]).is_ok());
    assert!(
        validate_gap_observations(&[observation("duplicate"), observation("duplicate")]).is_err()
    );
    for value in [f64::NAN, f64::INFINITY, -0.01, 1.01] {
        let mut invalid = observation("invalid-estimate");
        invalid.max_fit = Some(value);
        assert!(validate_gap_observations(&[invalid]).is_err());
    }
    let mut invalid = observation("escape\u{1b}[31m");
    assert!(validate_gap_observations(&[invalid.clone()]).is_err());
    invalid.event_id = "x".repeat(257);
    assert!(validate_gap_observations(&[invalid]).is_err());
}

#[test]
fn gaps_cli_uses_real_retained_evidence_and_keeps_proposals_separate() {
    let (dir, conn) = initialized_ledger();
    let now = now_ms() - 1_000;
    add_event(&conn, "unknown-need", "abstain", "low-fit", now);
    add_event(&conn, "retrieval", "unavailable", "retrieval-empty", now);
    add_event(&conn, "negative", "ranked", "eligible-candidates", now);
    add_event(&conn, "conflict", "ranked", "eligible-candidates", now);
    add_event(&conn, "unfinished", "unavailable", "in-flight", now);
    add_event(
        &conn,
        "expired",
        "unavailable",
        "retrieval-empty",
        now - DEFAULT_RETENTION_MS - 1,
    );
    add_event(
        &conn,
        "future",
        "unavailable",
        "retrieval-empty",
        now + 86_400_000,
    );
    conn.execute(
        "INSERT INTO ranking_candidates (event_id, stage, skill_id, skill_version,
          raw_probability, fit_score, excluded) VALUES ('unknown-need', 'wide', 'skill', 'v1', 0.9, NULL, 0)", [],
    ).unwrap();
    conn.execute(
        "INSERT INTO ranking_candidates (event_id, stage, skill_id, skill_version,
          raw_probability, fit_score, excluded) VALUES ('unknown-need', 'rerank', 'skill', 'v1', 0.8, 0.1, 1)", [],
    ).unwrap();
    for (id, event, label) in [
        ("negative-label", "negative", "harmful"),
        ("conflict-negative", "conflict", "harmful"),
        ("conflict-positive", "conflict", "useful"),
    ] {
        conn.execute(
            "INSERT INTO judgments (judgment_id, attributed_event_id, skill_id, label,
             label_version, provenance, created_at_unix_ms) VALUES (?1, ?2, 'skill', ?3, 1, 'user', ?4)",
            params![id, event, label, now],
        ).unwrap();
    }
    conn.execute(
        "INSERT INTO feedback_proposals (proposal_id, workspace_root, session_id,
         suggested_skill_reference, status, created_at_unix_ms)
         VALUES ('prospective', '/workspace', 'session', 'private-skill-reference', 'historically_absent', ?1)",
        [now],
    ).unwrap();
    drop(conn);
    let output = run(&["gaps"], &dir);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("private-skill-reference"));
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["total_events_inspected"], 4);
    assert_eq!(report["unknown_context_events"], 4);
    assert_eq!(report["missing_estimate_events"], 1);
    assert_eq!(report["suspected_gap_events"], 2);
    assert_eq!(
        report["prospective_proposals"],
        json!([{
            "proposal_id": "prospective", "status": "historically_absent"
        }])
    );
    assert_eq!(
        report["source"]["unrecorded_fields"],
        json!(["needs_skill", "context_complete", "phase"])
    );
    assert!(!text.contains("high-need-no-fitting-candidate"));
}

#[test]
fn gaps_cli_uses_captured_measurements_and_discloses_missing_history() {
    let (dir, conn) = initialized_ledger();
    let now = now_ms() - 1_000;
    for id in ["measured", "partial", "missing-fit", "historical"] {
        add_event(&conn, id, "abstain", "low-fit", now);
    }
    for (id, complete, phase) in [
        ("measured", true, "testing"),
        ("partial", false, "debugging"),
        ("missing-fit", true, "testing"),
    ] {
        conn.execute(
            "INSERT INTO ranking_evidence (event_id, needs_skill, context_complete, phase)
             VALUES (?1, 0.8, ?2, ?3)",
            params![id, complete, phase],
        )
        .unwrap();
    }
    for id in ["measured", "partial"] {
        conn.execute(
            "INSERT INTO ranking_candidates (event_id, stage, skill_id, skill_version,
             raw_probability, fit_score, excluded) VALUES (?1, 'rerank', 'skill', 'v1', 0.8, 0.1, 1)",
            [id],
        )
        .unwrap();
    }
    drop(conn);

    let output = run(&["gaps"], &dir);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total_events_inspected"], 4);
    assert_eq!(report["degraded_context_excluded"], 1);
    assert_eq!(report["unknown_context_events"], 1);
    assert_eq!(report["missing_estimate_events"], 2);
    assert_eq!(report["suspected_gap_events"], 1);
    assert_eq!(
        report["clusters"][0]["category"],
        "high-need-no-fitting-candidate"
    );
    assert_eq!(report["clusters"][0]["phase"], "testing");
    assert_eq!(
        report["clusters"][0]["example_event_ids"],
        json!(["measured"])
    );
    assert_eq!(
        report["source"]["schema_version"],
        skillranker::storage::ledger::LEDGER_TARGET_SCHEMA_VERSION
    );
    assert_eq!(report["source"]["upgrade_required_for_new_evidence"], false);
    assert_eq!(report["source"]["unrecorded_fields"], json!([]));
    assert_eq!(
        report["source"]["missing_evidence_events"],
        json!({"needs_skill": 1, "context_complete": 1, "phase": 1})
    );

    let table = Command::new(env!("CARGO_BIN_EXE_sr"))
        .args(["gaps", "--table", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(table.status.success());
    let text = String::from_utf8(table.stdout).unwrap();
    assert!(text.contains("need=1 context=1 phase=1"), "{text}");
    assert!(text.contains("phase=testing"), "{text}");
    assert!(!text.contains("metadata does not record"), "{text}");
}

#[test]
fn bounded_ledger_history_reports_truncation() {
    let (dir, mut conn) = initialized_ledger();
    let tx = conn.transaction().unwrap();
    let now = now_ms() - 1_000;
    for index in 0..=GAP_EVENT_LIMIT {
        add_event(
            &tx,
            &format!("event-{index:04}"),
            "abstain",
            "low-need",
            now,
        );
    }
    tx.commit().unwrap();
    drop(conn);
    let output = run(&["gaps"], &dir);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total_events_inspected"], GAP_EVENT_LIMIT);
    assert_eq!(report["source"]["events_truncated"], true);
    assert_eq!(report["source"]["proposals_truncated"], false);
}

#[test]
fn missing_or_corrupt_ledger_is_not_an_empty_success() {
    let parent = private_tree();
    let missing = parent.join("missing");
    let output = run(&["gaps"], &missing);
    assert_eq!(output.status.code(), Some(9));
    assert!(!missing.exists());
    let (dir, conn) = initialized_ledger();
    conn.execute("DROP TABLE judgments", []).unwrap();
    drop(conn);
    let output = run(&["gaps"], &dir);
    assert_eq!(output.status.code(), Some(9));
}

#[test]
fn supplied_gap_observations_are_validated_before_reporting() {
    let dir = private_tree();
    let path = dir.join("input.json");
    let invoke = || {
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .args(["gaps", "--input"])
            .arg(&path)
            .arg("--json")
            .output()
            .unwrap()
    };
    fs::write(
        &path,
        serde_json::to_vec(&vec![observation("valid")]).unwrap(),
    )
    .unwrap();
    let output = invoke();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["suspected_gap_events"], 1);
    assert_eq!(report["source"]["kind"], "supplied");
    fs::write(
        &path,
        serde_json::to_vec(&vec![observation("same"), observation("same")]).unwrap(),
    )
    .unwrap();
    assert_eq!(invoke().status.code(), Some(7));
    fs::write(&path, b"[{\"event_id\":\"first\",\"event_id\":\"second\"}]").unwrap();
    assert_eq!(invoke().status.code(), Some(7));
}

#[test]
fn high_cardinality_gap_reports_obey_the_output_cap() {
    let dir = private_tree();
    let path = dir.join("many-clusters.json");
    let events: Vec<_> = (0..10_000)
        .map(|index| {
            let mut event = observation(&format!("{index:0256}"));
            event.phase = Some(format!("phase-{index:058}"));
            event
        })
        .collect();
    validate_gap_observations(&events).unwrap();
    let bytes = serde_json::to_vec(&events).unwrap();
    assert!(bytes.len() < skillranker::limits::GAP_OBSERVATION_BYTES.max());
    fs::write(&path, bytes).unwrap();
    for format in ["--json", "--table"] {
        let output = Command::new(env!("CARGO_BIN_EXE_sr"))
            .args(["gaps", "--input"])
            .arg(&path)
            .arg(format)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(7),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.len() <= skillranker::output::MAX_OUTPUT_BYTES);
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(diagnostics.contains("output-limit"), "{diagnostics}");
    }
}

#[test]
fn materialized_gap_input_has_its_own_byte_limit() {
    let dir = private_tree();
    let path = dir.join("oversized.json");
    fs::File::create(&path)
        .unwrap()
        .set_len(skillranker::limits::GAP_OBSERVATION_BYTES.max() as u64 + 1)
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sr"))
        .args(["gaps", "--input"])
        .arg(&path)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
}
