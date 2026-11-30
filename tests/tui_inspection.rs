#![cfg(any(target_os = "linux", target_os = "macos"))]

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use skillranker::runtime::ProcessInvocation;
use skillranker::storage::ledger::{
    DEFAULT_RETENTION_MS, LedgerAccess, LedgerLocation, LedgerOpen, open_ledger,
};
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const SCOPE: [&str; 3] = ["/workspace", "session", "main"];

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

// Retained under the repository's no-deletion rule.
fn private_tree() -> PathBuf {
    let dir = PathBuf::from("/tmp").join(format!(
        "sr-tui-inspection-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    dir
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
    let connection = Connection::open(store.database_path()).unwrap();
    drop(store);
    assert!(invocation.shutdown());
    (dir, connection)
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sr"))
        .arg("tui")
        .args(args)
        .arg("--dir")
        .arg(dir)
        .arg("--json")
        .output()
        .unwrap()
}

fn inspect(dir: &Path, args: &[&str]) -> Value {
    let output = run(dir, args);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_null(value: &Value, field: &str) {
    assert_eq!(value.get(field), Some(&Value::Null), "{field}: {value}");
}

fn member(id: &str, name: &str, revision: &str, eligible: bool) -> Value {
    json!({
        "skill_id": id,
        "invocation_name": name,
        "content_hash": revision,
        "source": "claude_code.project",
        "eligible": eligible,
        "exclusion_reason": if eligible { None } else { Some("policy-excluded") },
    })
}

fn add_snapshot(connection: &Connection, id: &str, members: &[Value], timestamp: i64) {
    let eligible = members
        .iter()
        .filter(|member| member["eligible"] == true)
        .count() as i64;
    connection
        .execute(
            "INSERT INTO roster_snapshots (
                snapshot_id, workspace_root, adapter, total_candidates,
                eligible_candidates, membership_coverage, members_json, created_at_unix_ms
             ) VALUES (?1, '/workspace', 'claude_code', ?2, ?3, 'complete', ?4, ?5)",
            params![
                id,
                members.len() as i64,
                eligible,
                serde_json::to_string(members).unwrap(),
                timestamp,
            ],
        )
        .unwrap();
}

fn add_event(
    connection: &Connection,
    id: &str,
    decision: &str,
    snapshot: Option<&str>,
    scope: [&str; 3],
    timestamp: i64,
) {
    connection
        .execute(
            "INSERT INTO ranking_events (
                event_id, workspace_root, session_id, agent_branch, mode_channel,
                policy_version, schema_version, decision, reason, exposure_state,
                elapsed_ms, created_at_unix_ms, snapshot_id
             ) VALUES (?1, ?2, ?3, ?4, 'cli', 'v1', 1, ?5, 'recorded', 'emitted',
                       1, ?6, ?7)",
            params![
                id, scope[0], scope[1], scope[2], decision, timestamp, snapshot
            ],
        )
        .unwrap();
}

fn add_candidate(
    connection: &Connection,
    event: &str,
    stage: &str,
    skill: &str,
    revision: &str,
    rank: Option<i64>,
) {
    connection
        .execute(
            "INSERT INTO ranking_candidates (
                event_id, stage, skill_id, skill_version, rank_position, excluded
             ) VALUES (?1, ?2, ?3, ?4, ?5, 0)",
            params![event, stage, skill, revision, rank],
        )
        .unwrap();
}

#[test]
fn final_rerank_positions_select_exact_recorded_bindings_and_preserve_unknown_metrics() {
    let (dir, connection) = initialized_ledger();
    let timestamp = now_ms() - 2_000;
    let revision = "a".repeat(64);
    add_snapshot(
        &connection,
        "snapshot",
        &[
            member("alpha", "alpha-command", &revision, true),
            member("beta", "beta-command", &revision, true),
        ],
        timestamp,
    );
    add_event(
        &connection,
        "ranked",
        "ranked",
        Some("snapshot"),
        SCOPE,
        timestamp,
    );
    for (stage, skill, rank) in [
        ("wide", "fake-wide-result", Some(1)),
        ("rerank", "excluded", Some(1)),
        ("rerank", "alpha", Some(2)),
        ("rerank", "beta", Some(4)),
        ("rerank", "outside-top-five", Some(6)),
        ("rerank", "without-final-rank", None),
    ] {
        add_candidate(&connection, "ranked", stage, skill, &revision, rank);
    }
    connection
        .execute(
            "UPDATE ranking_candidates SET excluded = 1
             WHERE event_id = 'ranked' AND skill_id = 'excluded'",
            [],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE ranking_candidates SET rank_score = 0.75, fit_score = 0.8
             WHERE event_id = 'ranked' AND skill_id = 'alpha'",
            [],
        )
        .unwrap();
    drop(connection);

    let output = inspect(&dir, &["--keys", "1q"]);
    assert_eq!(output["schema"], "sr.tui.v1");
    assert_eq!(output["mode"], "headless");
    assert_eq!(output["event_id"], "ranked");
    assert_eq!(output["decision"], "ranked");
    assert_eq!(output["recorded_at_unix_ms"], timestamp);
    assert_eq!(output["historical"], true);
    assert_eq!(output["actionable"], false);
    assert_eq!(output["terminal_state_changed"], false);
    assert_eq!(output["loader_executed"], false);
    for field in [
        "selected_skill",
        "phase",
        "needs_skill",
        "context_complete",
        "choice_confidence",
        "terminal_state_restored",
    ] {
        assert_null(&output, field);
    }
    let rows = output["candidates"].as_array().unwrap();
    let identities: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["rank"].as_u64().unwrap(),
                row["skill_id"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(identities, [(2, "alpha"), (4, "beta")]);
    assert_null(&rows[1], "rank_score");
    assert_null(&rows[1], "fit");

    let selected = inspect(&dir, &["--keys", "e2"]);
    assert_eq!(selected["show_evidence"], true);
    assert_eq!(selected["selected_skill"]["rank"], 2);
    assert_eq!(selected["selected_skill"]["skill_id"], "alpha");
    assert_eq!(
        selected["selected_skill"]["invocation_name"],
        "alpha-command"
    );
    assert_eq!(selected["selected_skill"]["content_hash"], revision);
    assert_eq!(selected["selected_skill"]["rank_score"], 0.75);
    assert_eq!(selected["selected_skill"]["fit"], 0.8);
    assert_eq!(selected["selected_skill"]["source"], "claude_code.project");
}

#[test]
fn missing_mismatched_ineligible_or_ambiguous_snapshot_members_never_become_selections() {
    let (dir, connection) = initialized_ledger();
    let timestamp = now_ms() - 2_000;
    let original = "a".repeat(64);
    let changed = "b".repeat(64);
    add_snapshot(
        &connection,
        "bindings",
        &[
            member("changed", "current-name", &changed, true),
            member("blocked", "blocked-name", &original, false),
            member("duplicate-one", "shared-name", &original, true),
            member("duplicate-two", "shared-name", &original, true),
        ],
        timestamp,
    );
    add_event(
        &connection,
        "bindings",
        "ranked",
        Some("bindings"),
        SCOPE,
        timestamp,
    );
    for (skill, rank) in [
        ("changed", 1),
        ("blocked", 2),
        ("duplicate-one", 3),
        ("not-in-snapshot", 4),
    ] {
        add_candidate(
            &connection,
            "bindings",
            "rerank",
            skill,
            &original,
            Some(rank),
        );
    }
    let output = inspect(&dir, &["--event", "bindings", "--keys", "1234q"]);
    assert_null(&output, "selected_skill");
    let rows = output["candidates"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        for field in ["invocation_name", "content_hash", "rank_score", "fit"] {
            assert_null(row, field);
        }
    }

    add_event(
        &connection,
        "without-snapshot",
        "ranked",
        None,
        SCOPE,
        timestamp + 1,
    );
    add_candidate(
        &connection,
        "without-snapshot",
        "rerank",
        "unresolved",
        &original,
        Some(1),
    );
    let output = inspect(&dir, &["--event", "without-snapshot", "--keys", "1q"]);
    assert_eq!(output["event_id"], "without-snapshot");
    assert_eq!(output["candidates"].as_array().unwrap().len(), 1);
    assert_null(&output, "selected_skill");
    assert_null(&output["candidates"][0], "invocation_name");
    assert_null(&output["candidates"][0], "content_hash");

    add_snapshot(
        &connection,
        "incomplete",
        &[member("known", "known-command", &original, true)],
        timestamp,
    );
    add_event(
        &connection,
        "incomplete",
        "ranked",
        Some("incomplete"),
        SCOPE,
        timestamp + 2,
    );
    add_candidate(
        &connection,
        "incomplete",
        "rerank",
        "known",
        &original,
        Some(1),
    );
    // Omitted eligible members could share this invocation name.
    for coverage in ["partial", "unknown"] {
        connection
            .execute(
                "UPDATE roster_snapshots SET membership_coverage = ?1,
                 total_candidates = 2, eligible_candidates = 2
                 WHERE snapshot_id = 'incomplete'",
                [coverage],
            )
            .unwrap();
        let output = inspect(&dir, &["--event", "incomplete", "--keys", "1q"]);
        assert_eq!(output["candidates"].as_array().unwrap().len(), 1);
        assert_null(&output, "selected_skill");
        assert_null(&output["candidates"][0], "invocation_name");
        assert_null(&output["candidates"][0], "content_hash");
    }

    add_event(
        &connection,
        "duplicate-ranks",
        "ranked",
        None,
        SCOPE,
        timestamp + 2,
    );
    for skill in ["first", "second"] {
        add_candidate(
            &connection,
            "duplicate-ranks",
            "rerank",
            skill,
            &original,
            Some(1),
        );
    }
    drop(connection);
    assert_eq!(
        run(&dir, &["--event", "duplicate-ranks", "--keys", "1"])
            .status
            .code(),
        Some(9),
    );
}

#[test]
fn inspection_exposes_only_the_selected_events_retained_stage_measurements() {
    let (dir, connection) = initialized_ledger();
    let timestamp = now_ms() - 2_000;
    for (id, offset) in [("measured", 0), ("partial", 1), ("unknown", 2)] {
        add_event(&connection, id, "abstain", None, SCOPE, timestamp + offset);
    }
    connection
        .execute(
            "INSERT INTO ranking_evidence (event_id, needs_skill, context_complete, phase)
             VALUES ('measured', 0.8, 1, 'debugging'), ('partial', 0.4, 0, NULL)",
            [],
        )
        .unwrap();

    let measured = inspect(&dir, &["--event", "measured", "--keys", "eq"]);
    assert_eq!(measured["needs_skill"], 0.8);
    assert_eq!(measured["phase"], "debugging");
    assert_eq!(measured["context_complete"], true);
    // Neither a retained gate nor a final decision establishes confidence.
    assert_null(&measured, "choice_confidence");
    assert!(
        measured["rendered_lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| {
                line.as_str()
                    .unwrap()
                    .contains("Recorded gate=0.80 choice_confidence=unknown")
            })
    );
    assert!(
        measured["rendered_lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("context=complete"))
    );
    assert_eq!(measured["historical"], true);
    assert_eq!(measured["actionable"], false);
    assert!(measured["candidates"].as_array().unwrap().is_empty());

    let partial = inspect(&dir, &["--event", "partial", "--keys", "eq"]);
    assert_eq!(partial["needs_skill"], 0.4);
    assert_eq!(partial["context_complete"], false);
    assert_null(&partial, "phase");
    assert!(
        partial["rendered_lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("context=incomplete"))
    );

    let unknown = inspect(&dir, &["--keys", "eq"]);
    assert_eq!(unknown["event_id"], "unknown");
    for field in [
        "needs_skill",
        "phase",
        "context_complete",
        "choice_confidence",
    ] {
        assert_null(&unknown, field);
    }

    // Compatible older schemas must not require or infer newer measurements.
    connection.pragma_update(None, "user_version", 2).unwrap();
    let legacy = inspect(&dir, &["--event", "measured", "--keys", "eq"]);
    for field in [
        "needs_skill",
        "phase",
        "context_complete",
        "choice_confidence",
    ] {
        assert_null(&legacy, field);
    }
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2, "inspection must not migrate the ledger");
}

#[test]
fn inspection_rejects_invalid_retained_measurements() {
    let (dir, connection) = initialized_ledger();
    add_event(
        &connection,
        "invalid",
        "abstain",
        None,
        SCOPE,
        now_ms() - 2_000,
    );
    connection
        .execute(
            "INSERT INTO ranking_evidence (event_id, needs_skill, context_complete, phase)
             VALUES ('invalid', 0.8, 1, 'debugging')",
            [],
        )
        .unwrap();
    connection
        .pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    for invalid in [
        "needs_skill = 2.0",
        "context_complete = 2",
        "phase = 'invented'",
    ] {
        connection
            .execute(
                "UPDATE ranking_evidence SET needs_skill = 0.8, context_complete = 1,
                 phase = 'debugging' WHERE event_id = 'invalid'",
                [],
            )
            .unwrap();
        connection
            .execute(&format!("UPDATE ranking_evidence SET {invalid}"), [])
            .unwrap();
        let output = run(&dir, &["--event", "invalid", "--keys", "eq"]);
        assert_eq!(output.status.code(), Some(9), "{invalid}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["kind"], "storage-failure", "{value}");
    }
}

#[test]
fn explicit_uses_wide_rows_and_later_abstention_or_unavailability_clears_candidates() {
    let (dir, connection) = initialized_ledger();
    let timestamp = now_ms() - 2_000;
    let revision = "c".repeat(64);
    add_snapshot(
        &connection,
        "snapshot",
        &[member("real", "recorded-command", &revision, true)],
        timestamp,
    );
    add_event(
        &connection,
        "explicit",
        "explicit",
        Some("snapshot"),
        SCOPE,
        timestamp,
    );
    add_candidate(&connection, "explicit", "wide", "real", &revision, Some(1));
    add_candidate(
        &connection,
        "explicit",
        "rerank",
        "wrong-stage",
        &revision,
        Some(1),
    );
    let explicit = inspect(&dir, &["--keys", "1"]);
    assert_eq!(explicit["decision"], "explicit");
    assert_eq!(explicit["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(explicit["selected_skill"]["skill_id"], "real");

    add_event(
        &connection,
        "ranked",
        "ranked",
        Some("snapshot"),
        SCOPE,
        timestamp + 1,
    );
    add_candidate(&connection, "ranked", "rerank", "real", &revision, Some(1));
    let ranked = inspect(&dir, &["--keys", "1"]);
    assert_eq!(ranked["event_id"], "ranked");
    assert_eq!(ranked["selected_skill"]["skill_id"], "real");

    for (decision, offset) in [("abstain", 2), ("unavailable", 3)] {
        add_event(
            &connection,
            decision,
            decision,
            Some("snapshot"),
            SCOPE,
            timestamp + offset,
        );
        // Residual stage evidence is not a recommendation for these decisions.
        for stage in ["wide", "rerank"] {
            add_candidate(&connection, decision, stage, "real", &revision, Some(1));
        }
        let output = inspect(&dir, &["--keys", "1q"]);
        assert_eq!(output["event_id"], decision);
        assert_eq!(output["decision"], decision);
        assert_eq!(output["candidates"], json!([]));
        assert_null(&output, "selected_skill");
    }
}

#[test]
fn retained_history_requires_one_scope_or_an_explicit_retained_event() {
    let (dir, connection) = initialized_ledger();
    let empty = inspect(&dir, &["--keys", "1q"]);
    assert_eq!(empty["decision"], "unavailable");
    assert_eq!(empty["candidates"], json!([]));
    assert_null(&empty, "event_id");
    assert_null(&empty, "selected_skill");

    let timestamp = now_ms() - 2_000;
    let unrelated = ["/unrelated", "unrelated", "other"];
    add_event(
        &connection,
        "expired",
        "ranked",
        None,
        unrelated,
        timestamp - DEFAULT_RETENTION_MS - 86_400_000,
    );
    add_event(
        &connection,
        "future",
        "ranked",
        None,
        unrelated,
        timestamp + 86_400_000,
    );
    add_event(&connection, "retained", "abstain", None, SCOPE, timestamp);
    let output = inspect(&dir, &["--keys", "q"]);
    assert_eq!(output["event_id"], "retained");
    for id in ["expired", "future", "missing"] {
        assert_eq!(
            run(&dir, &["--event", id, "--keys", "q"]).status.code(),
            Some(3),
            "{id}",
        );
    }

    add_event(&connection, "other", "abstain", None, SCOPE, timestamp + 1);
    for scope in [
        ["/other-workspace", "session", "main"],
        ["/workspace", "other-session", "main"],
        ["/workspace", "session", "other-branch"],
    ] {
        connection
            .execute(
                "UPDATE ranking_events
                 SET workspace_root = ?1, session_id = ?2, agent_branch = ?3
                 WHERE event_id = 'other'",
                params![scope[0], scope[1], scope[2]],
            )
            .unwrap();
        assert_eq!(
            run(&dir, &["--keys", "q"]).status.code(),
            Some(3),
            "{scope:?}",
        );
        let selected = inspect(&dir, &["--event", "other", "--keys", "q"]);
        assert_eq!(selected["event_id"], "other");
        assert_eq!(selected["decision"], "abstain");
    }
}

#[test]
fn headless_validation_and_missing_paths_fail_without_initializing_a_ledger() {
    let parent = private_tree();
    let missing = parent.join("missing");
    // Piped stdio can still inherit a controlling terminal. Start a new session
    // so this checks the real non-terminal path with or without the tui feature.
    let without_terminal = Command::new("python3")
        .args([
            "-I",
            "-B",
            "-c",
            "import os, sys; os.setsid(); os.execv(sys.argv[1], sys.argv[1:])",
        ])
        .arg(env!("CARGO_BIN_EXE_sr"))
        .arg("tui")
        .arg("--dir")
        .arg(&missing)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        without_terminal.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&without_terminal.stderr),
    );
    assert!(!missing.exists());
    for args in [
        vec!["--keys", "r"],
        vec!["--keys", "w"],
        vec!["--keys", "qw"],
        vec!["--keys", "q", "--rows", "2"],
        vec!["--keys", "q", "--rows", "10"],
        vec!["--keys", "q", "--rows", "not-a-number"],
    ] {
        assert_eq!(run(&missing, &args).status.code(), Some(2), "{args:?}");
        assert!(!missing.exists());
    }
    assert_eq!(run(&missing, &["--keys", "q"]).status.code(), Some(9));
    assert!(!missing.exists());

    let (dir, connection) = initialized_ledger();
    drop(connection);
    for rows in ["3", "9"] {
        let output = inspect(&dir, &["--keys", "q", "--rows", rows]);
        let expected: u64 = rows.parse().unwrap();
        assert_eq!(output["row_count"], expected);
        assert_eq!(output["max_rows"], expected);
        assert_eq!(
            output["rendered_lines"].as_array().unwrap().len(),
            expected as usize,
        );
    }
}

#[test]
fn scoped_refresh_stays_with_the_recorded_session_and_never_falls_back_globally() {
    use skillranker::storage::ledger::inspection::{
        InspectionQuery, InspectionRead, InspectionScope, inspect_recorded_ranking,
    };

    fn read(dir: &Path, query: InspectionQuery) -> InspectionRead {
        let invocation = ProcessInvocation::enter().unwrap();
        let cx = invocation.request_cx().unwrap();
        let result = inspect_recorded_ranking(
            &invocation,
            &cx,
            LedgerLocation::Directory(dir.to_path_buf()),
            query,
        );
        assert!(invocation.shutdown());
        result.unwrap()
    }

    let (dir, connection) = initialized_ledger();
    let timestamp = now_ms() - 10_000;
    let revision = "d".repeat(64);
    add_snapshot(
        &connection,
        "scope-snapshot",
        &[member(
            "original-skill",
            "original-command",
            &revision,
            true,
        )],
        timestamp,
    );
    add_event(
        &connection,
        "scope-seed",
        "ranked",
        Some("scope-snapshot"),
        SCOPE,
        timestamp,
    );
    add_candidate(
        &connection,
        "scope-seed",
        "rerank",
        "original-skill",
        &revision,
        Some(1),
    );
    let InspectionRead::Found(initial) = read(&dir, InspectionQuery::Event("scope-seed".into()))
    else {
        panic!("the explicit event must establish a refresh scope")
    };
    assert_eq!(initial.event_id, "scope-seed");
    assert_eq!(initial.candidates.len(), 1);
    let scope = initial.scope;
    assert_eq!(
        scope,
        InspectionScope {
            workspace_root: SCOPE[0].into(),
            session_id: SCOPE[1].into(),
            agent_branch: SCOPE[2].into(),
        },
    );

    for (id, foreign_scope, offset) in [
        ("foreign-workspace", ["/other", "session", "main"], 100),
        ("foreign-session", ["/workspace", "other", "main"], 101),
        ("foreign-branch", ["/workspace", "session", "other"], 102),
    ] {
        add_event(
            &connection,
            id,
            "ranked",
            None,
            foreign_scope,
            timestamp + offset,
        );
        let InspectionRead::Found(refreshed) =
            read(&dir, InspectionQuery::LatestInScope(scope.clone()))
        else {
            panic!("a newer {id} must not invalidate the retained pinned event")
        };
        assert_eq!(refreshed.scope, scope);
        assert_eq!(refreshed.event_id, "scope-seed", "{id}");
        assert_eq!(refreshed.candidates.len(), 1);
        assert_eq!(refreshed.candidates[0].skill_id, "original-skill");
    }

    // The next event in this scope wins even though foreign events are newer.
    add_event(
        &connection,
        "scope-abstain",
        "abstain",
        Some("scope-snapshot"),
        SCOPE,
        timestamp + 1,
    );
    add_candidate(
        &connection,
        "scope-abstain",
        "rerank",
        "original-skill",
        &revision,
        Some(1),
    );
    let InspectionRead::Found(refreshed) =
        read(&dir, InspectionQuery::LatestInScope(scope.clone()))
    else {
        panic!("the newer abstention in the pinned scope must replace the old ranking")
    };
    assert_eq!(refreshed.scope, scope);
    assert_eq!(refreshed.event_id, "scope-abstain");
    assert_eq!(refreshed.decision, "abstain");
    assert!(refreshed.candidates.is_empty());

    // Retain foreign history while the original scope has no retained rows.
    connection
        .execute(
            "UPDATE ranking_events SET created_at_unix_ms = ?1
             WHERE workspace_root = ?2 AND session_id = ?3 AND agent_branch = ?4",
            params![
                timestamp - DEFAULT_RETENTION_MS - 86_400_000,
                scope.workspace_root,
                scope.session_id,
                scope.agent_branch,
            ],
        )
        .unwrap();
    assert_eq!(
        read(&dir, InspectionQuery::LatestInScope(scope)),
        InspectionRead::Empty,
    );
}
