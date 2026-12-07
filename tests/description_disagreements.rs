#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Real doctor/ledger coverage for local, revision-bound description review.

mod support;

use rusqlite::{Connection, params};
use serde_json::Value;
use skillranker::experiments::DESCRIPTION_HISTORY_EVENT_LIMIT;
use skillranker::identity::ContentHash;
use skillranker::runtime::ProcessInvocation;
use skillranker::storage::ledger::{
    DEFAULT_RETENTION_MS, DecisionKind, ExposureState, LEDGER_FILE, LedgerAccess, LedgerLocation,
    LedgerOpen, NewRankingEvent, open_ledger,
};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const ALPHA: &str = "---\ndescription: Review Rust code for correctness and maintainability\ntags: [rust, review]\n---\nPRIVATE-ALPHA-BODY\n";
const BETA: &str = "---\ndescription: Diagnose Rust test failures and repair test coverage\ntags: [rust, testing]\n---\nPRIVATE-BETA-BODY\n";

#[derive(Clone)]
struct Skill {
    id: String,
    hash: String,
}

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    ledger: PathBuf,
    alpha: Skill,
    beta: Skill,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("description-disagreements");
        for name in ["workspace", "home", "config", "data", "cache", "state"] {
            DirBuilder::new()
                .mode(0o700)
                .create(root.join(name))
                .unwrap();
        }
        let workspace = fs::canonicalize(root.join("workspace")).unwrap();
        for (name, content) in [("alpha", ALPHA), ("beta", BETA)] {
            let dir = workspace.join(".claude/skills").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }
        let mut fixture = Self {
            ledger: root.join("ledger"),
            root,
            workspace,
            alpha: Skill {
                id: String::new(),
                hash: ContentHash::from_bytes(ALPHA.as_bytes()).as_str().into(),
            },
            beta: Skill {
                id: String::new(),
                hash: ContentHash::from_bytes(BETA.as_bytes()).as_str().into(),
            },
        };
        let roster = fixture.json(&["roster", "--json"]);
        for record in roster["records"].as_array().unwrap() {
            let id = record["skill_id"].as_str().unwrap().to_owned();
            match record["invocation_name"].as_str().unwrap() {
                "alpha" => fixture.alpha.id = id,
                "beta" => fixture.beta.id = id,
                _ => panic!("unexpected fixture skill"),
            }
        }
        assert!(!fixture.alpha.id.is_empty() && !fixture.beta.id.is_empty());
        fixture
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .current_dir(&self.workspace)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "args={args:?}; {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn report(&self) -> Value {
        self.json(&[
            "doctor",
            "--descriptions",
            "--dir",
            self.ledger.to_str().unwrap(),
            "--json",
        ])
    }

    fn initialize(&self) -> Connection {
        let invocation = ProcessInvocation::enter().unwrap();
        let cx = invocation.request_cx().unwrap();
        let LedgerOpen::Ready(store) = open_ledger(
            &invocation,
            &cx,
            LedgerAccess::Initialize,
            LedgerLocation::Directory(self.ledger.clone()),
        )
        .unwrap() else {
            panic!("initialized ledger is not writable")
        };
        let path = store.database_path().to_owned();
        drop(store);
        assert!(invocation.shutdown());
        Connection::open(path).unwrap()
    }

    fn event(&self, conn: &Connection, id: &str, time: i64, context: Option<bool>) {
        conn.execute(
            "INSERT INTO ranking_events (event_id, workspace_root, session_id, agent_branch,
             mode_channel, policy_version, schema_version, decision, reason, exposure_state,
             elapsed_ms, created_at_unix_ms)
             VALUES (?1, ?2, 'private-session', 'private-branch', 'cli', 'v1', 1,
                     'ranked', 'PRIVATE-REASON-CANARY', 'generated', 1, ?3)",
            params![id, self.workspace.to_str().unwrap(), time],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ranking_evidence (event_id, context_complete) VALUES (?1, ?2)",
            params![id, context],
        )
        .unwrap();
    }
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        - 1_000
}

fn pair(
    conn: &Connection,
    event: &str,
    skill: &Skill,
    wide: f64,
    rerank: f64,
    exclusion: Option<&str>,
) {
    for (stage, probability, fit, reason) in [
        ("wide", wide, None, None),
        (
            "rerank",
            rerank,
            Some(if exclusion == Some("low-fit") {
                0.1
            } else {
                0.9
            }),
            exclusion,
        ),
    ] {
        conn.execute(
            "INSERT INTO ranking_candidates (event_id, stage, skill_id, skill_version,
             raw_probability, normalized_probability, fit_score, excluded, exclusion_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8)",
            params![
                event,
                stage,
                skill.id,
                skill.hash,
                probability,
                fit,
                reason.is_some(),
                reason
            ],
        )
        .unwrap();
    }
}

fn reversal(f: &Fixture, conn: &Connection, event: &str) {
    pair(conn, event, &f.alpha, 0.8, 0.1, None);
    pair(conn, event, &f.beta, 0.1, 0.8, None);
}

#[test]
fn doctor_reports_real_disagreements_and_honest_successes_without_writing_history() {
    let f = Fixture::new();
    let conn = f.initialize();
    let now = now_ms();
    for id in [
        "reversal",
        "fit",
        "none",
        "stable",
        "wide-tie",
        "rerank-tie",
    ] {
        f.event(&conn, id, now, Some(true));
    }
    reversal(&f, &conn, "reversal");
    pair(&conn, "fit", &f.alpha, 0.8, 0.7, Some("low-fit"));
    pair(&conn, "fit", &f.beta, 0.1, 0.2, None);
    pair(&conn, "none", &f.alpha, 0.8, 0.2, Some("not-above-none"));
    pair(&conn, "stable", &f.alpha, 0.7, 0.6, None);
    pair(&conn, "stable", &f.beta, 0.2, 0.3, None);
    pair(&conn, "wide-tie", &f.alpha, 0.45, 0.2, None);
    pair(&conn, "wide-tie", &f.beta, 0.45, 0.7, None);
    pair(&conn, "rerank-tie", &f.alpha, 0.7, 0.45, None);
    pair(&conn, "rerank-tie", &f.beta, 0.2, 0.45, None);
    // Blended scores/fit ordering are not Choice-order reversal evidence.
    conn.execute("UPDATE ranking_candidates SET rank_score = CASE WHEN skill_id = ?1 THEN 0.1 ELSE 0.9 END WHERE event_id = 'stable'", [&f.alpha.id]).unwrap();
    for (id, time) in [
        ("expired", now - DEFAULT_RETENTION_MS - 1),
        ("future", now + 86_400_000),
        ("foreign-workspace", now),
        ("explicit", now),
        ("in-flight", now),
    ] {
        f.event(&conn, id, time, Some(true));
        reversal(&f, &conn, id);
    }
    conn.execute("UPDATE ranking_events SET workspace_root = '/another-workspace' WHERE event_id = 'foreign-workspace'", []).unwrap();
    conn.execute(
        "UPDATE ranking_events SET decision = 'explicit' WHERE event_id = 'explicit'",
        [],
    )
    .unwrap();
    conn.execute("UPDATE ranking_events SET decision = 'unavailable', reason = 'in-flight' WHERE event_id = 'in-flight'", []).unwrap();
    let before = fs::read(f.ledger.join(LEDGER_FILE)).unwrap();
    let report = f.report();
    assert_eq!(fs::read(f.ledger.join(LEDGER_FILE)).unwrap(), before);
    assert_eq!(report["findings"], serde_json::json!([]));
    let history = &report["ranking_history"];
    assert_eq!(history["status"], "available");
    assert_eq!(history["events_inspected"], 6);
    assert_eq!(history["paired_events"], 6);
    assert_eq!(history["paired_candidate_observations"], 11);
    assert_eq!(history["correction_events"], 3);
    assert_eq!(history["rank_reversal_events"], 1);
    assert_eq!(history["fit_rejection_events"], 1);
    assert_eq!(history["none_rejection_events"], 1);
    let corrections = history["corrections"].as_array().unwrap();
    assert_eq!(corrections.len(), 1);
    assert_eq!(corrections[0]["skill_id"], f.alpha.id);
    assert_eq!(corrections[0]["content_hash"], f.alpha.hash);
    assert_eq!(corrections[0]["paired_observations"], 6);
    assert_eq!(corrections[0]["examples"].as_array().unwrap().len(), 3);
    let example = corrections[0]["examples"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["event_id"] == "reversal")
        .unwrap();
    assert_eq!(example["overtaken_by"]["invocation_name"], "beta");
    assert_eq!(example["wide_probability"], 0.8);
    assert_eq!(example["rerank_probability"], 0.1);
    let encoded = report.to_string();
    for private in [
        "PRIVATE-ALPHA-BODY",
        "PRIVATE-BETA-BODY",
        "PRIVATE-REASON-CANARY",
        "private-session",
        "private-branch",
    ] {
        assert!(!encoded.contains(private));
    }
    assert!(!encoded.contains(f.workspace.to_str().unwrap()));
    assert_eq!(
        fs::read_to_string(f.workspace.join(".claude/skills/alpha/SKILL.md")).unwrap(),
        ALPHA
    );
    let table = f.run(&[
        "doctor",
        "--descriptions",
        "--dir",
        f.ledger.to_str().unwrap(),
        "--table",
    ]);
    assert!(table.status.success());
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(table.contains("rerank-correction-candidate"));
    assert!(table.contains("3 / 6 paired observations"));
    assert!(table.contains("event=reversal"));
}

#[test]
fn stale_missing_and_unknown_evidence_is_exposed_without_fabricating_corrections() {
    let f = Fixture::new();
    let conn = f.initialize();
    let now = now_ms();
    for (id, context) in [
        ("stale", Some(true)),
        ("missing-stage", Some(true)),
        ("partial", Some(true)),
        ("unknown-context", None),
        ("incomplete-context", Some(false)),
        ("unknown-probability", Some(true)),
        ("foreign-skill", Some(true)),
        ("local-exclusion", Some(true)),
    ] {
        f.event(&conn, id, now, context);
    }
    let mut stale = f.alpha.clone();
    stale.hash = "a".repeat(64);
    pair(&conn, "stale", &stale, 0.8, 0.1, Some("low-fit"));
    pair(&conn, "stale", &f.beta, 0.1, 0.8, None);
    pair(&conn, "missing-stage", &f.alpha, 0.8, 0.1, None);
    conn.execute(
        "DELETE FROM ranking_candidates WHERE event_id = 'missing-stage' AND stage = 'rerank'",
        [],
    )
    .unwrap();
    reversal(&f, &conn, "partial");
    conn.execute("DELETE FROM ranking_candidates WHERE event_id = 'partial' AND stage = 'wide' AND skill_id = ?1", [&f.alpha.id]).unwrap();
    reversal(&f, &conn, "unknown-context");
    reversal(&f, &conn, "incomplete-context");
    reversal(&f, &conn, "unknown-probability");
    conn.execute("UPDATE ranking_candidates SET raw_probability=NULL, normalized_probability=NULL WHERE event_id='unknown-probability' AND skill_id=?1", [&f.alpha.id]).unwrap();
    conn.execute("UPDATE ranking_candidates SET fit_score=NULL WHERE event_id='unknown-probability' AND skill_id=?1", [&f.beta.id]).unwrap();
    let foreign = Skill {
        id: "unmatched-old-skill".into(),
        hash: f.alpha.hash.clone(),
    };
    pair(&conn, "foreign-skill", &foreign, 0.8, 0.1, Some("low-fit"));
    pair(
        &conn,
        "local-exclusion",
        &f.alpha,
        0.8,
        0.8,
        Some("PRIVATE-LOCAL-REASON"),
    );
    let report = f.report();
    let history = &report["ranking_history"];
    assert_eq!(history["events_inspected"], 8);
    assert_eq!(history["missing_stage_events"], 1);
    assert_eq!(history["partial_stage_events"], 4);
    assert_eq!(history["stale_revision_candidates"], 1);
    assert_eq!(history["unmatched_candidates"], 1);
    assert_eq!(history["missing_fit_observations"], 1);
    assert_eq!(history["unknown_context_events"], 1);
    assert_eq!(history["incomplete_context_events"], 1);
    assert_eq!(history["rank_reversal_events"], 2);
    assert_eq!(history["fit_rejection_events"], 0);
    assert_eq!(history["none_rejection_events"], 0);
    assert_eq!(history["correction_events"], 2);
    assert_eq!(
        history["corrections"][0]["examples"][0]["context_complete"],
        false
    );
    assert!(history["notice"].as_str().unwrap().contains("not proof"));
    assert!(!report.to_string().contains("PRIVATE-LOCAL-REASON"));
}

#[test]
fn missing_default_history_is_distinct_from_an_explicit_missing_or_invalid_store() {
    let f = Fixture::new();
    let report = f.json(&["doctor", "--descriptions", "--offline", "--json"]);
    assert_eq!(report["inspected_skills"], 2);
    assert_eq!(report["ranking_history"]["status"], "missing-ledger");
    assert!(report["ranking_history"]["schema_version"].is_null());
    assert!(!f.root.join("data/sr").exists());
    assert!(!f.root.join("cache/sr").exists());
    let output = f.run(&[
        "doctor",
        "--descriptions",
        "--dir",
        f.ledger.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(9));
    assert!(!f.ledger.exists());
    assert_eq!(
        f.run(&["doctor", "--dir", f.ledger.to_str().unwrap(), "--json"])
            .status
            .code(),
        Some(2)
    );
    let conn = f.initialize();
    conn.execute("PRAGMA application_id = 0", []).unwrap();
    let output = f.run(&[
        "doctor",
        "--descriptions",
        "--dir",
        f.ledger.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(9));
}

#[test]
fn legacy_history_keeps_context_unknown_and_the_read_only_access_cannot_record() {
    let f = Fixture::new();
    let conn = f.initialize();
    f.event(&conn, "old-comparison", now_ms(), Some(true));
    reversal(&f, &conn, "old-comparison");
    conn.execute("PRAGMA user_version = 2", []).unwrap();
    conn.execute("UPDATE store_meta SET schema_id = 'sr-ledger-v2'", [])
        .unwrap();
    let report = f.report();
    let history = &report["ranking_history"];
    assert_eq!(history["schema_version"], 2);
    assert_eq!(history["rank_reversal_events"], 1);
    assert_eq!(history["unknown_context_events"], 1);
    assert!(history["corrections"][0]["examples"][0]["context_complete"].is_null());
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let invocation = ProcessInvocation::enter().unwrap();
    let cx = invocation.request_cx().unwrap();
    let LedgerOpen::ReadOnly(mut store) = open_ledger(
        &invocation,
        &cx,
        LedgerAccess::ReadOnly,
        LedgerLocation::Directory(f.ledger.clone()),
    )
    .unwrap() else {
        panic!("inspection must retain a read-only handle")
    };
    let event = NewRankingEvent {
        event_id: "must-not-be-written".into(),
        verified_delivery_key: None,
        workspace_root: f.workspace.to_str().unwrap().into(),
        session_id: "session".into(),
        agent_branch: "main".into(),
        mode_channel: "cli".into(),
        policy_version: "v1".into(),
        schema_version: 1,
        decision: DecisionKind::Abstain,
        reason: "excluded".into(),
        exposure_state: ExposureState::Generated,
        elapsed_ms: 1,
        created_at_unix_ms: now_ms() as u64,
        input_tokens: None,
        output_tokens: None,
        snapshot_id: None,
    };
    let stamp = store.stamp();
    assert!(matches!(
        store.record_ranking_event(invocation.clock(), &cx, &event, &[], None, stamp),
        Err(skillranker::storage::StoreError::Permissions)
    ));
    drop(store);
    assert!(invocation.shutdown());
    let rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM ranking_events WHERE event_id = 'must-not-be-written'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn history_is_capped_and_examples_stay_bounded() {
    let f = Fixture::new();
    let mut conn = f.initialize();
    let transaction = conn.transaction().unwrap();
    let now = now_ms();
    for index in 0..=DESCRIPTION_HISTORY_EVENT_LIMIT {
        let event = format!("case-{index:04}");
        f.event(&transaction, &event, now, Some(true));
        pair(&transaction, &event, &f.alpha, 0.8, 0.2, Some("low-fit"));
    }
    transaction.commit().unwrap();
    let report = f.report();
    let history = &report["ranking_history"];
    assert_eq!(history["events_inspected"], DESCRIPTION_HISTORY_EVENT_LIMIT);
    assert_eq!(history["events_truncated"], true);
    assert_eq!(
        history["fit_rejection_events"],
        DESCRIPTION_HISTORY_EVENT_LIMIT
    );
    assert_eq!(
        history["corrections"][0]["examples"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn descriptions_import_only_the_exported_native_inventory() {
    let f = Fixture::new();
    fs::create_dir_all(f.workspace.join(".sr")).unwrap();
    fs::write(
        f.workspace.join(".sr/config.toml"),
        "[roster]\nroots = ['skills']\n",
    )
    .unwrap();
    for name in ["selected", "omitted"] {
        let slot = f.workspace.join("skills").join(name);
        fs::create_dir_all(&slot).unwrap();
        fs::write(
            slot.join("SKILL.md"),
            "---\ndescription: Short\n---\nNative.\n",
        )
        .unwrap();
    }
    for harness in ["codex", "pi_agent_rust"] {
        let name = format!("{harness}-skills.json");
        let target = f.workspace.join(&name);
        f.json(&[
            "roster",
            "--export-manifest",
            target.to_str().unwrap(),
            "--harness",
            harness,
            "--include-skill",
            "selected",
        ]);
        // Use the selected file relative to this workspace without giving the
        // manifest authority to add the other configured or Claude skills.
        let args = [
            "doctor",
            "--descriptions",
            "--roster",
            name.as_str(),
            "--json",
        ];
        let report = f.json(&args);
        assert_eq!(report["inspected_skills"], 1, "{report}");
        let findings = report["findings"].as_array().unwrap();
        assert!(!findings.is_empty());
        assert!(
            findings
                .iter()
                .all(|item| item["invocation_name"] == "selected")
        );

        let mut foreign: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        foreign["skills"][0]["source"] = Value::from("claude_code.project");
        foreign["skills"][0]["path"] = Value::from("alpha/SKILL.md");
        fs::write(&target, serde_json::to_vec(&foreign).unwrap()).unwrap();
        let refused = f.run(&args);
        assert_eq!(refused.status.code(), Some(5), "{refused:?}");
        let doc: Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert_eq!(doc["error"]["kind"], "unusable-roster");
    }
}
