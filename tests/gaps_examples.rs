#![cfg(any(target_os = "linux", target_os = "macos"))]
//! The real local CLI turns explicitly supplied gap examples into bounded
//! lexical evidence without inferring missing observations or calling Jev.

mod support;

use serde_json::{Value, json};
use skillranker::experiments::gaps::MAX_EVIDENCE_BYTES;
use skillranker::experiments::{GapObservationInput, analyze_coverage_gaps};
use skillranker::identity::ContentHash;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const DATABASE_A: &str = "PostgreSQL migration transaction schema lock database";
const DATABASE_B: &str = "PostgreSQL migration transaction schema lock recovery";
const CERTIFICATE_A: &str = "Certificate rotation renewal TLS expiry security";
const CERTIFICATE_B: &str = "Certificate rotation renewal TLS expiry automation";
const ASTRONOMY: &str = "Astronomy nebula telescope constellations sky observatory";
const SEVEN_DAYS_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn observation(id: &str) -> Value {
    json!({
        "event_id": id,
        "decision": "abstain",
        "reason": "low-fit",
        "needs_skill": 0.8,
        "max_fit": 0.1,
        "negative_feedback": false,
        "context_complete": true,
        "phase": "debugging"
    })
}

fn example(id: &str, text: &str) -> Value {
    let now = now_ms();
    json!({
        "event_id": id,
        "excerpt": text,
        "captured_at_unix_ms": now - 60_000,
        "expires_at_unix_ms": now + 3_600_000
    })
}

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    observations: PathBuf,
    examples: PathBuf,
    roster: PathBuf,
}

impl Fixture {
    fn new(observations: Vec<Value>, examples: Vec<Value>) -> Self {
        let root = support::private_store_dir("gap-examples");
        for name in ["workspace", "home", "config", "data", "cache", "state"] {
            DirBuilder::new()
                .mode(0o700)
                .create(root.join(name))
                .unwrap();
        }
        let fixture = Self {
            workspace: root.join("workspace"),
            observations: root.join("observations.json"),
            examples: root.join("examples.json"),
            roster: root.join("roster.json"),
            root,
        };
        // Bound discovery to this fixture even when its enclosing tree changes.
        fs::create_dir(fixture.workspace.join(".git")).unwrap();
        fixture.write_observations(observations);
        fixture.write_examples(examples);
        fixture
    }

    fn write_observations(&self, observations: Vec<Value>) {
        fs::write(
            &self.observations,
            serde_json::to_vec(&observations).unwrap(),
        )
        .unwrap();
    }

    fn write_examples(&self, examples: Vec<Value>) {
        self.write_evidence(json!({"schema_version": 1, "examples": examples}));
    }

    fn write_evidence(&self, evidence: Value) {
        fs::write(&self.examples, serde_json::to_vec(&evidence).unwrap()).unwrap();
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

    fn gaps_command(&self, examples: bool, roster: bool) -> Command {
        let mut command = self.command();
        command.arg("gaps").arg("--input").arg(&self.observations);
        if examples {
            command.arg("--examples").arg(&self.examples);
        }
        if roster {
            command.arg("--roster").arg(&self.roster);
        }
        command.arg("--json");
        command
    }

    fn run(&self, examples: bool, roster: bool) -> Output {
        self.gaps_command(examples, roster).output().unwrap()
    }

    fn report(&self, roster: bool) -> Value {
        let output = self.run(true, roster);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn skill(&self, name: &str, description: &str, manual_only: bool) -> Value {
        let directory = self.workspace.join(".claude/skills").join(name);
        fs::create_dir_all(&directory).unwrap();
        let contents = format!(
            "---\nname: {name}\ndescription: {}\ndisable-model-invocation: {manual_only}\n---\nPRIVATE-SKILL-BODY-CANARY\n",
            serde_json::to_string(description).unwrap(),
        );
        fs::write(directory.join("SKILL.md"), &contents).unwrap();
        json!({
            "source": "claude_code.project",
            "path": format!("{name}/SKILL.md"),
            "content_hash": ContentHash::from_bytes(contents.as_bytes()).as_str()
        })
    }

    fn write_roster(&self, skills: Vec<Value>) {
        fs::write(
            &self.roster,
            serde_json::to_vec(&json!({
                "schema": "sr.roster.v1",
                "harness": "claude_code",
                "mode": "authorized_files",
                "skills": skills
            }))
            .unwrap(),
        )
        .unwrap();
    }
}

fn evidence_example<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["example_analysis"]["examples"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["event_id"] == id)
        .unwrap_or_else(|| panic!("missing analyzed example {id}: {report}"))
}

fn string_set(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect()
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, directory: &Path, result: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            assert!(!kind.is_symlink(), "fixture contains an unexpected symlink");
            let key = path.strip_prefix(root).unwrap().to_path_buf();
            if kind.is_dir() {
                result.insert(key, Vec::new());
                visit(root, &path, result);
            } else {
                result.insert(key, fs::read(path).unwrap());
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}

fn assert_rejected(output: Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["example_analysis"].is_null(),
        "invalid evidence must not publish partial analysis: {report}"
    );
    assert!(report["error"].is_object(), "{report}");
}

#[test]
fn groups_actual_topics_and_finds_only_current_authorized_advisory_neighbors() {
    let rows = [
        ("database-a", DATABASE_A),
        ("database-b", DATABASE_B),
        ("certificate-a", CERTIFICATE_A),
        ("certificate-b", CERTIFICATE_B),
        ("astronomy", ASTRONOMY),
    ];
    let fixture = Fixture::new(
        rows.iter().map(|(id, _)| observation(id)).collect(),
        rows.iter().map(|(id, text)| example(id, text)).collect(),
    );
    let database = fixture.skill("postgres-migrations", DATABASE_A, false);
    let certificate = fixture.skill("certificate-rotation", CERTIFICATE_A, false);
    let manual = fixture.skill("manual-database-only", DATABASE_A, true);
    fixture.skill("omitted-database-skill", DATABASE_A, false);
    fixture.write_roster(vec![database, certificate, manual]);

    let report = fixture.report(true);
    assert_eq!(report["suspected_gap_events"], 5);
    assert_eq!(report["clusters"].as_array().unwrap().len(), 1);
    let analysis = &report["example_analysis"];
    assert_eq!(analysis["evidence"]["analyzed_examples"], 5);
    let clusters: BTreeSet<BTreeSet<String>> = analysis["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cluster| string_set(&cluster["event_ids"]))
        .collect();
    assert_eq!(
        clusters,
        BTreeSet::from([
            BTreeSet::from(["database-a".into(), "database-b".into()]),
            BTreeSet::from(["certificate-a".into(), "certificate-b".into()])
        ])
    );
    assert_eq!(
        string_set(&analysis["unclustered_event_ids"]),
        BTreeSet::from(["astronomy".into()])
    );
    for (id, neighbor) in [
        ("database-a", "postgres-migrations"),
        ("certificate-a", "certificate-rotation"),
    ] {
        let row = evidence_example(&report, id);
        assert_eq!(row["skill_neighbors"][0]["invocation_name"], neighbor);
        assert!(row["skill_neighbors"][0]["lexical_score"].as_f64().unwrap() > 0.0);
        assert!(row["skill_neighbors"][0]["content_hash"].is_string());
    }
    assert!(
        evidence_example(&report, "astronomy")["neighbors"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let text = report.to_string();
    for excluded in [
        "manual-database-only",
        "omitted-database-skill",
        "PRIVATE-SKILL-BODY-CANARY",
    ] {
        assert!(!text.contains(excluded), "{excluded} leaked: {text}");
    }
    assert!(report["actionable"].is_null() || report["actionable"] == false);

    let table = fixture
        .command()
        .arg("gaps")
        .arg("--input")
        .arg(&fixture.observations)
        .arg("--examples")
        .arg(&fixture.examples)
        .arg("--roster")
        .arg(&fixture.roster)
        .arg("--table")
        .output()
        .unwrap();
    assert!(table.status.success(), "{table:?}");
    let text = String::from_utf8(table.stdout).unwrap();
    assert!(text.contains("postgres-migrations"));
    assert!(text.contains("certificate-rotation"));
    assert!(text.contains("PostgreSQL migration"));
    assert!(!text.trim_start().starts_with('{'));
}

#[test]
fn analyzes_every_bound_event_including_those_beyond_the_metadata_example_limit() {
    let rows: Vec<_> = (0..8).map(|n| format!("event-{n}")).collect();
    let fixture = Fixture::new(
        rows.iter().map(|id| observation(id)).collect(),
        rows.iter().map(|id| example(id, DATABASE_A)).collect(),
    );
    let report = fixture.report(false);
    assert_eq!(
        report["clusters"][0]["example_event_ids"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        report["example_analysis"]["evidence"]["analyzed_examples"],
        8
    );
    for id in rows {
        let _ = evidence_example(&report, &id);
    }
}

#[test]
fn expired_unmatched_incomplete_and_non_gap_examples_never_become_gap_text() {
    let now = now_ms();
    let mut expired = example("expired", "EXPIRED-PRIVATE-CANARY");
    expired["captured_at_unix_ms"] = json!(now - 86_400_000);
    expired["expires_at_unix_ms"] = json!(now - 1_000);
    let mut incomplete = observation("incomplete");
    incomplete["context_complete"] = json!(false);
    let mut healthy = observation("healthy");
    healthy["decision"] = json!("ranked");
    healthy["reason"] = json!("eligible-candidates");
    healthy["max_fit"] = json!(0.9);
    let fixture = Fixture::new(
        vec![
            observation("valid"),
            observation("expired"),
            observation("no-text"),
            incomplete,
            healthy,
        ],
        vec![
            example("valid", DATABASE_A),
            expired,
            example("unmatched", "UNBOUND-PRIVATE-CANARY"),
            example("incomplete", "DEGRADED-PRIVATE-CANARY"),
            example("healthy", "NON-GAP-PRIVATE-CANARY"),
        ],
    );
    let report = fixture.report(false);
    let counts = &report["example_analysis"]["evidence"];
    assert_eq!(counts["supplied_examples"], 5);
    assert_eq!(counts["expired_examples"], 1);
    assert_eq!(counts["unmatched_examples"], 1);
    assert_eq!(counts["degraded_context_examples"], 1);
    assert_eq!(counts["non_gap_examples"], 1);
    assert_eq!(counts["analyzed_examples"], 1);
    assert!(counts["missing_text_events"].as_u64().unwrap() >= 1);
    assert_eq!(
        report["example_analysis"]["examples"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let text = report.to_string();
    for excluded in [
        "EXPIRED-PRIVATE-CANARY",
        "UNBOUND-PRIVATE-CANARY",
        "DEGRADED-PRIVATE-CANARY",
        "NON-GAP-PRIVATE-CANARY",
    ] {
        assert!(!text.contains(excluded), "{excluded} leaked: {text}");
    }
}

#[test]
fn example_text_cannot_supply_missing_need_fit_or_context_measurements() {
    let mut no_fit = observation("no-fit");
    no_fit["max_fit"] = Value::Null;
    let mut no_need = observation("no-need");
    no_need["needs_skill"] = Value::Null;
    let mut unknown_context = observation("unknown-context");
    unknown_context["context_complete"] = Value::Null;
    let mut judged = observation("judged");
    judged["context_complete"] = Value::Null;
    judged["needs_skill"] = Value::Null;
    judged["max_fit"] = Value::Null;
    judged["negative_feedback"] = json!(true);
    let fixture = Fixture::new(
        vec![no_fit, no_need, unknown_context, judged],
        ["no-fit", "no-need", "unknown-context", "judged"]
            .into_iter()
            .map(|id| example(id, DATABASE_A))
            .collect(),
    );
    let report = fixture.report(false);
    assert_eq!(report["suspected_gap_events"], 1);
    assert_eq!(
        report["example_analysis"]["evidence"]["non_gap_examples"],
        3
    );
    assert_eq!(
        report["example_analysis"]["evidence"]["analyzed_examples"],
        1
    );
    let row = evidence_example(&report, "judged");
    assert_eq!(row["category"], "judged-not-useful-or-missing-alternative");
    assert!(row["context_complete"].is_null());
}

#[test]
fn redacts_complete_fields_before_indexing_or_clipping_example_and_skill_text() {
    let secret_name = "sk-1234567890abcdefghijklmnopqrstuvwxyz";
    let secret_description = "description-private-value-123456";
    let secret_example = "example-private-value-123456";
    let long_text = format!(
        "{DATABASE_A} password={secret_example} credential=privateprefix\0CONTROL-SECRET-SUFFIX {} token=tail-private-value-123456",
        "diagnostic ".repeat(80)
    );
    let fixture = Fixture::new(
        vec![observation("a"), observation("b")],
        vec![example("a", &long_text), example("b", DATABASE_B)],
    );
    let skill = fixture.skill(
        secret_name,
        &format!("{DATABASE_A} api_key={secret_description}"),
        false,
    );
    fixture.write_roster(vec![skill]);
    let report = fixture.report(true);
    let text = report.to_string();
    for secret in [
        secret_name,
        secret_description,
        secret_example,
        "tail-private-value-123456",
        "CONTROL-SECRET-SUFFIX",
        "PRIVATE-SKILL-BODY-CANARY",
    ] {
        assert!(
            !text.contains(secret),
            "raw secret appeared in report: {secret}"
        );
    }
    let row = evidence_example(&report, "a");
    assert!(row["excerpt_truncated"].as_bool().unwrap());
    assert!(row["redactions"].as_u64().unwrap() >= 2);
    assert!(row["excerpt"].as_str().unwrap().chars().count() <= 512);
    assert!(!row["skill_neighbors"].as_array().unwrap().is_empty());
    for neighbor in row["skill_neighbors"].as_array().unwrap() {
        assert!(
            neighbor["description_excerpt"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= 512
        );
    }
}

#[test]
fn rejects_forged_schema_duplicate_records_future_capture_and_unbounded_retention() {
    let fixture = Fixture::new(vec![observation("a")], vec![example("a", DATABASE_A)]);
    let base: Value = serde_json::from_slice(&fs::read(&fixture.examples).unwrap()).unwrap();
    for problem in [
        "schema",
        "unknown-field",
        "duplicate-event",
        "future-capture",
        "zero-retention",
        "overlong-retention",
        "oversize-excerpt",
        "too-many-records",
    ] {
        let mut bad = base.clone();
        match problem {
            "schema" => bad["schema_version"] = json!(2),
            "unknown-field" => bad["examples"][0]["source_path"] = json!("/not-authority"),
            "duplicate-event" => {
                bad["examples"] = json!([base["examples"][0], base["examples"][0]])
            }
            "future-capture" => {
                bad["examples"][0]["captured_at_unix_ms"] = json!(now_ms() + 3_600_000);
                bad["examples"][0]["expires_at_unix_ms"] = json!(now_ms() + 7_200_000);
            }
            "zero-retention" => {
                bad["examples"][0]["expires_at_unix_ms"] =
                    bad["examples"][0]["captured_at_unix_ms"].clone();
            }
            "overlong-retention" => {
                let captured = bad["examples"][0]["captured_at_unix_ms"].as_u64().unwrap();
                bad["examples"][0]["expires_at_unix_ms"] = json!(captured + SEVEN_DAYS_MS + 1);
            }
            "oversize-excerpt" => bad["examples"][0]["excerpt"] = json!("é".repeat(4097)),
            "too-many-records" => {
                bad["examples"] = json!(
                    (0..1001)
                        .map(|n| example(&format!("event-{n}"), DATABASE_A))
                        .collect::<Vec<_>>()
                );
            }
            _ => unreachable!(),
        }
        fixture.write_evidence(bad);
        let output = fixture.run(true, false);
        assert!(!output.status.success(), "accepted {problem}: {output:?}");
        assert_rejected(output, 7);
    }
    let repeated_key = format!("{{\"schema_version\":1,{}", &base.to_string()[1..]);
    fs::write(&fixture.examples, repeated_key).unwrap();
    assert_rejected(fixture.run(true, false), 7);
    fs::write(&fixture.examples, vec![b' '; MAX_EVIDENCE_BYTES + 1]).unwrap();
    assert_rejected(fixture.run(true, false), 7);
}

#[test]
fn rejects_rosters_that_claim_stale_bytes_or_read_beyond_authorized_skill_roots() {
    let fixture = Fixture::new(vec![observation("a")], vec![example("a", DATABASE_A)]);
    let valid = fixture.skill("database", DATABASE_A, false);
    let mut stale = valid.clone();
    stale["content_hash"] = json!(ContentHash::from_bytes(b"different revision").as_str());
    fixture.write_roster(vec![stale]);
    assert_rejected(fixture.run(true, true), 5);
    let mut escaped = valid.clone();
    escaped["path"] = json!("../../private/SKILL.md");
    fixture.write_roster(vec![escaped]);
    assert_rejected(fixture.run(true, true), 5);
    fixture.write_roster(vec![valid]);
    assert!(fixture.run(true, true).status.success());
    assert_rejected(fixture.run(false, true), 2);
}

#[test]
fn local_analysis_never_contacts_the_configured_provider_or_writes_application_state() {
    let fixture = Fixture::new(
        vec![observation("a"), observation("b")],
        vec![example("a", DATABASE_A), example("b", DATABASE_B)],
    );
    let skill = fixture.skill("database", DATABASE_A, false);
    fixture.write_roster(vec![skill]);
    let trusted_config = fixture.root.join("config/sr");
    fs::create_dir(&trusted_config).unwrap();
    fs::write(
        trusted_config.join("config.toml"),
        "[network]\nenabled = true\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("https://{}", listener.local_addr().unwrap());
    let before = contents(&fixture.root);
    let output = fixture
        .gaps_command(true, true)
        .env("TYPESAFE_ENDPOINT", endpoint)
        .env("TYPESAFE_API_KEY", "fixture-credential-never-send")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert_eq!(contents(&fixture.root), before);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture-credential-never-send"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture-credential-never-send"));
}

#[test]
fn omitting_examples_preserves_the_existing_metadata_only_report() {
    let observations = vec![observation("legacy")];
    let fixture = Fixture::new(observations.clone(), vec![example("legacy", DATABASE_A)]);
    let output = fixture.run(false, false);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.get("example_analysis").is_none());
    assert!(!String::from_utf8_lossy(&output.stdout).contains(DATABASE_A));
    let inputs: Vec<GapObservationInput> = serde_json::from_value(json!(observations)).unwrap();
    let expected = serde_json::to_value(analyze_coverage_gaps(&inputs)).unwrap();
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(&report[key], value, "metadata field changed: {key}");
    }
    assert_eq!(report["source"]["kind"], "supplied");
    assert_eq!(report["prospective_proposals"], json!([]));
}
