#![cfg(any(target_os = "linux", target_os = "macos"))]
//! Saved rank captures feed local gap inspection through the actual CLI.
//! Responses below are synthetic fixtures; no test contacts a live provider.

#[path = "support/calibration_fixture.rs"]
mod replay_fixture;
mod support;

use serde_json::{Value, json};
use skillranker::jev::codec::Request;
use skillranker::replay::ReplayCase;
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
const DATABASE_A: &str = "PostgreSQL schema migration transaction deadlock";
const DATABASE_B: &str = "PostgreSQL schema migration transaction recovery";

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn captured_case(id: &str, text: &str, fits: [f64; 2]) -> ReplayCase {
    let (_, _, mut case) = replay_fixture::fixture(2, &[0, 1]);
    case.case_id = format!("case-{id}");
    case.created_at_unix_ms = now_ms();
    case.local_evidence.as_of_unix_ms = case.created_at_unix_ms - 60_000;
    case.captured_request.context_text = Some(text.into());
    let history = &mut case.historical_decision;
    history["event_id"] = json!(id);
    history["decision"] = json!("abstain");
    history["reason"] = json!("low-fit");
    history["skills"] = json!([]);
    history["omitted_rank_mass"] = Value::Null;
    history["quality"]["history_windowed"] = json!(false);
    // Valid but misleading presentation fields cannot replace the recorded
    // wide answers (need .75, phase debugging) during import.
    history["needs_skill"] = json!(0.01);
    history["phase"] = json!("releasing");
    for (recorded, fit) in case
        .recorded_responses
        .rerank
        .as_mut()
        .unwrap()
        .fits
        .iter_mut()
        .zip(fits)
    {
        recorded.fit = fit;
    }
    for stage in &mut case.frozen_inputs.as_mut().unwrap().stages {
        let mut request: Value = serde_json::from_str(&stage.request_json).unwrap();
        request["state"]["latest_user_request"] = json!(text);
        let request = Request::from_json(&serde_json::to_vec(&request).unwrap()).unwrap();
        stage.request_json = String::from_utf8(request.to_json().unwrap()).unwrap();
        stage.wire_request_json = stage.request_json.clone();
        if stage.stage == "rerank" {
            let mut response: Value =
                serde_json::from_str(stage.response_json.as_ref().unwrap()).unwrap();
            for (option, fit) in stage.options.iter().zip(fits) {
                response["answers"][format!(
                    "{}{}",
                    skillranker::jev::rerank::FIT_PREFIX,
                    option.option_id
                )]["noul"] = json!(fit);
            }
            stage.response_json = Some(serde_json::to_string(&response).unwrap());
        }
    }
    replay_fixture::reseal(&mut case);
    case
}

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("gap-replay-cases");
        for name in ["workspace", "home", "config", "data", "cache", "state"] {
            DirBuilder::new()
                .mode(0o700)
                .create(root.join(name))
                .unwrap();
        }
        let workspace = fs::canonicalize(root.join("workspace")).unwrap();
        fs::create_dir(workspace.join(".git")).unwrap();
        Self { root, workspace }
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .current_dir(&self.workspace)
            .stdin(Stdio::null());
        command
    }
    fn write_bytes(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }
    fn write_case(&self, name: &str, case: &ReplayCase) -> PathBuf {
        case.validate().unwrap();
        self.write_bytes(name, &serde_json::to_vec(case).unwrap())
    }
    fn gaps(&self, cases: &[&Path]) -> Command {
        let mut command = self.command();
        command.arg("gaps");
        for case in cases {
            command.arg("--replay-case").arg(case);
        }
        command
    }
    fn report(&self, cases: &[&Path]) -> Value {
        let output = self.gaps(cases).arg("--json").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn skill(&self, name: &str, description: &str) {
        let path = self.workspace.join(".claude/skills").join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: {}\n---\nPrivate procedure body.\n",
                serde_json::to_string(description).unwrap()
            ),
        )
        .unwrap();
    }
}

fn reject(output: Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["error"].is_object(), "{report}");
    assert!(report.get("example_analysis").is_none(), "{report}");
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, directory: &Path, output: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let key = path.strip_prefix(root).unwrap().to_path_buf();
            if entry.file_type().unwrap().is_dir() {
                output.insert(key, vec![]);
                visit(root, &path, output);
            } else {
                output.insert(key, fs::read(path).unwrap());
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}

#[test]
fn saved_responses_drive_gap_membership_and_phase_with_current_roster_neighbors() {
    let fixture = Fixture::new();
    let first_case = captured_case("database-a", DATABASE_A, [0.1, 0.2]);
    let captured_at = first_case.local_evidence.as_of_unix_ms;
    let first = fixture.write_case("first.json", &first_case);
    let second = fixture.write_case(
        "second.json",
        &captured_case("database-b", DATABASE_B, [0.1, 0.2]),
    );
    // Looking only at the first fit would incorrectly create a third gap.
    let high_fit = fixture.write_case(
        "high-fit.json",
        &captured_case("high-fit", DATABASE_A, [0.1, 0.9]),
    );
    let mut unknown = captured_case("unknown-need", DATABASE_A, [0.1, 0.2]);
    unknown.frozen_inputs = None;
    unknown.schema_version = 1;
    unknown.historical_decision["needs_skill"] = json!(0.99);
    unknown.recorded_responses.wide.as_mut().unwrap().gate_score = None;
    let unknown = fixture.write_case("unknown.json", &unknown);
    fixture.skill("postgres-migrations", DATABASE_A);
    let roster = fixture.write_bytes(
        "roster.json",
        &serde_json::to_vec(&json!({
            "schema": "sr.roster.v1", "harness": "claude_code", "mode": "authorized_files",
            "skills": [{"source": "claude_code.project", "path": "postgres-migrations/SKILL.md"}]
        }))
        .unwrap(),
    );
    let cases = [
        first.as_path(),
        second.as_path(),
        high_fit.as_path(),
        unknown.as_path(),
    ];
    let output = fixture
        .gaps(&cases)
        .arg("--roster")
        .arg(&roster)
        .arg("--json")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["source"]["kind"], "replay-cases");
    assert_eq!(report["source"]["import"]["supplied_cases"], 4);
    assert_eq!(report["source"]["import"]["imported_cases"], 4);
    assert_eq!(report["total_events_inspected"], 4);
    assert_eq!(report["suspected_gap_events"], 2);
    assert_eq!(
        report["example_analysis"]["evidence"]["analyzed_examples"],
        2
    );
    assert_eq!(
        report["example_analysis"]["clusters"][0]["event_ids"],
        json!(["database-a", "database-b"])
    );
    let example = &report["example_analysis"]["examples"][0];
    assert_eq!(example["phase"], "debugging");
    assert_eq!(example["captured_at_unix_ms"], captured_at);
    assert_eq!(example["expires_at_unix_ms"], captured_at + 7 * DAY_MS);
    assert_eq!(
        example["skill_neighbors"][0]["invocation_name"],
        "postgres-migrations"
    );
    assert_eq!(
        report["source"]["import"]["cases"][0]["identity_source"],
        "historical_event_id"
    );
    let table = fixture
        .gaps(&cases)
        .arg("--roster")
        .arg(&roster)
        .arg("--table")
        .output()
        .unwrap();
    assert!(table.status.success(), "{table:?}");
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(table.contains("Saved cases:"));
    assert!(table.contains("postgres-migrations"));
}

#[test]
fn recent_exports_cannot_renew_expired_evidence_and_synthetic_or_missing_text_is_explicit() {
    let fixture = Fixture::new();
    let mut expired = captured_case("old-decision", "EXPIRED-EXCERPT-CANARY", [0.1, 0.2]);
    expired.local_evidence.as_of_unix_ms = now_ms() - 8 * DAY_MS;
    replay_fixture::reseal(&mut expired);
    let expired = fixture.write_case("expired.json", &expired);
    let mut missing = captured_case("missing-text", "UNUSED-PROMPT-CANARY", [0.1, 0.2]);
    missing.captured_request.context_text = None;
    missing.manifest.prompt_summary = Some("UNUSED-PROMPT-CANARY".into());
    replay_fixture::reseal(&mut missing);
    let missing = fixture.write_case("missing.json", &missing);
    let mut synthetic = captured_case("synthetic", "SYNTHETIC-EXCERPT-CANARY", [0.1, 0.2]);
    synthetic.manifest.evidence_origin = "synthetic".into();
    replay_fixture::reseal(&mut synthetic);
    let synthetic = fixture.write_case("synthetic.json", &synthetic);
    let mut partial = captured_case("partial", "INCOMPLETE-EXCERPT-CANARY", [0.1, 0.2]);
    partial.historical_decision["quality"]["source_gaps"] = json!(true);
    replay_fixture::reseal(&mut partial);
    let partial = fixture.write_case("partial.json", &partial);
    let report = fixture.report(&[&expired, &missing, &synthetic, &partial]);
    let imported = &report["source"]["import"];
    assert_eq!(imported["supplied_cases"], 4);
    assert_eq!(imported["synthetic_cases_excluded"], 1);
    assert_eq!(imported["expired_cases"], 1);
    assert_eq!(imported["missing_text_cases"], 1);
    assert_eq!(
        report["example_analysis"]["evidence"]["analyzed_examples"],
        0
    );
    assert!(
        report["example_analysis"]["examples"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let text = report.to_string();
    for private in [
        "EXPIRED-EXCERPT-CANARY",
        "UNUSED-PROMPT-CANARY",
        "SYNTHETIC-EXCERPT-CANARY",
        "INCOMPLETE-EXCERPT-CANARY",
    ] {
        assert!(!text.contains(private), "{private} leaked: {text}");
    }
}

#[test]
fn private_file_integrity_duplicate_identity_and_timestamp_contracts_are_enforced() {
    let fixture = Fixture::new();
    let case = captured_case("valid", DATABASE_A, [0.1, 0.2]);
    let path = fixture.write_case("valid.json", &case);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    reject(fixture.gaps(&[&path]).arg("--json").output().unwrap(), 7);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(fixture.report(&[&path])["suspected_gap_events"], 1);
    let link = fixture.root.join("symlink.json");
    symlink(&path, &link).unwrap();
    reject(fixture.gaps(&[&link]).arg("--json").output().unwrap(), 7);
    reject(
        fixture
            .gaps(&[&path, &path])
            .arg("--json")
            .output()
            .unwrap(),
        7,
    );
    let mut tampered = serde_json::to_value(&case).unwrap();
    tampered["captured_request"]["context_text"] = json!("Changed after sealing");
    let tampered = fixture.write_bytes("tampered.json", &serde_json::to_vec(&tampered).unwrap());
    reject(
        fixture.gaps(&[&tampered]).arg("--json").output().unwrap(),
        7,
    );
    let encoded = serde_json::to_string(&case).unwrap();
    let duplicate = format!("{{\"schema_version\":2,{}", &encoded[1..]);
    let duplicate = fixture.write_bytes("duplicate-key.json", duplicate.as_bytes());
    reject(
        fixture.gaps(&[&duplicate]).arg("--json").output().unwrap(),
        7,
    );
    for (name, as_of, created) in [
        ("future", now_ms() + DAY_MS, now_ms() + DAY_MS),
        ("reversed", now_ms() - 1_000, now_ms() - 2_000),
        ("zero", 0, now_ms()),
    ] {
        let mut changed = case.clone();
        changed.local_evidence.as_of_unix_ms = as_of;
        changed.created_at_unix_ms = created;
        replay_fixture::reseal(&mut changed);
        let changed = fixture.write_case(&format!("{name}.json"), &changed);
        reject(fixture.gaps(&[&changed]).arg("--json").output().unwrap(), 7);
    }
}

#[test]
fn case_input_conflicts_and_aggregate_read_limits_fail_without_partial_reports() {
    let fixture = Fixture::new();
    let case = fixture.write_case("case.json", &captured_case("a", DATABASE_A, [0.1, 0.2]));
    for flag in ["--input", "--examples", "--dir"] {
        reject(
            fixture
                .gaps(&[&case])
                .arg(flag)
                .arg("unopened-conflict")
                .arg("--json")
                .output()
                .unwrap(),
            2,
        );
    }
    let paths: Vec<&Path> = (0..33).map(|_| case.as_path()).collect();
    reject(fixture.gaps(&paths).arg("--json").output().unwrap(), 7);
    let mut padded = Vec::new();
    for i in 0..3 {
        let mut bytes = serde_json::to_vec(&captured_case(
            &format!("padded-{i}"),
            DATABASE_A,
            [0.1, 0.2],
        ))
        .unwrap();
        bytes.resize(11 * 1024 * 1024, b' ');
        padded.push(fixture.write_bytes(&format!("padded-{i}.json"), &bytes));
    }
    let paths: Vec<&Path> = padded.iter().map(PathBuf::as_path).collect();
    reject(fixture.gaps(&paths).arg("--json").output().unwrap(), 7);
}

#[test]
fn replay_gap_import_ignores_ambient_config_and_never_contacts_provider_or_writes_state() {
    let fixture = Fixture::new();
    let mut captured = captured_case(
        "private",
        &format!("{DATABASE_A} password=PRIVATE-CREDENTIAL-CANARY"),
        [0.1, 0.2],
    );
    captured
        .captured_request
        .current_constraints
        .push("/private/path/must-not-be-opened".into());
    replay_fixture::reseal(&mut captured);
    let path = fixture.write_case("private.json", &captured);
    let user_config = fixture.root.join("config/sr");
    fs::create_dir(&user_config).unwrap();
    fs::write(
        user_config.join("config.toml"),
        "[malformed ambient configuration",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let before = files(&fixture.root);
    let output = fixture
        .gaps(&[&path])
        .arg("--json")
        .env("TYPESAFE_API_KEY", "unused-test-only-credential")
        .env(
            "TYPESAFE_ENDPOINT",
            format!("https://{}", listener.local_addr().unwrap()),
        )
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert_eq!(files(&fixture.root), before);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("PRIVATE-CREDENTIAL-CANARY"));
    assert!(!text.contains("unused-test-only-credential"));
    assert!(!text.contains("/private/path/must-not-be-opened"));
}

#[test]
fn actual_retrieval_empty_rank_capture_contains_redacted_text_for_gap_inspection() {
    let fixture = Fixture::new();
    for i in 0..255 {
        fixture.skill(
            &format!("housekeeping-{i:03}"),
            "General housekeeping routines",
        );
    }
    let request = "Astronomy nebula telescope constellations password=PRIVATE-CAPTURE-CANARY";
    let context = json!({
        "schema_version": 1, "harness": "claude_code", "producer_id": "gap-replay-test",
        "workspace_root": fixture.workspace, "session_id": "gap-session",
        "agent_id": null, "branch_id": null, "context_epoch": null,
        "current_request": {"event_id": "request-1", "text": request,
            "attachments_omitted": false, "essential_attachment_missing": false},
        "events": [
            {"event_id": "history-1", "parent_id": null, "turn_id": "old-turn",
                "agent_id": null, "branch_id": null, "role": "assistant", "kind": "message",
                "timestamp_unix_ms": null, "text": "Ready for the astronomy investigation", "tool": null},
            {"event_id": "request-1", "parent_id": "history-1", "turn_id": "current-turn",
                "agent_id": null, "branch_id": null, "role": "user", "kind": "message",
                "timestamp_unix_ms": null, "text": request, "tool": null}
        ],
        "explicit_skill_references": [], "supplied_loads": []
    });
    let context = fixture.write_bytes("context.json", &serde_json::to_vec(&context).unwrap());
    let destination = fixture.root.join("retrieval-empty.json");
    let output = fixture
        .command()
        .arg("rank")
        .arg("--context")
        .arg(context)
        .args([
            "--offline",
            "--no-cache",
            "--no-ledger",
            "--timeout-ms",
            "10000",
            "--save-case",
        ])
        .arg(&destination)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let decision: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(decision["error"]["kind"], "retrieval-empty");
    let captured = ReplayCase::load_from_file(&destination).unwrap();
    let text = captured
        .captured_request
        .context_text
        .as_deref()
        .expect("the explicit capture must retain diagnostic request text before Quill fails");
    assert!(text.contains("Astronomy nebula telescope"));
    assert!(!text.contains("PRIVATE-CAPTURE-CANARY"));
    assert!(captured.recorded_responses.wide.is_none());
    assert!(captured.recorded_responses.rerank.is_none());
    assert!(captured.local_evidence.as_of_unix_ms > 0);
    assert_eq!(captured.historical_decision["usage"]["http_attempts"], 0);
    let report = fixture.report(&[&destination]);
    assert_eq!(report["suspected_gap_events"], 1);
    assert_eq!(
        report["example_analysis"]["evidence"]["analyzed_examples"],
        1
    );
    assert_eq!(
        report["example_analysis"]["examples"][0]["category"],
        "lexical-overflow-miss"
    );
    assert!(!report.to_string().contains("PRIVATE-CAPTURE-CANARY"));
}
