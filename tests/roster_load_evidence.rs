#![cfg(unix)]
//! Real CLI discovery, loaded-reference admission and SQLite observation must
//! agree about callable names, precedence and physical-file aliases.

mod support;

use rusqlite::Connection;
use serde_json::{Value, json};
use skillranker::storage::LEDGER_FILE;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const TASK: &str = "Diagnose and repair the failing Rust tests";

fn reference(display: &str, body: &str) -> String {
    format!(
        "---\nname: {display}\ndescription: Diagnose and repair failing Rust tests\nusage: reference\n---\n{body}\n"
    )
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("roster-load-evidence");
        for directory in ["workspace/.sr", "home", "config", "cache", "data", "state"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        Self { root }
    }

    fn skill(&self, base: &str, name: &str, bytes: &str) -> PathBuf {
        let path = self.root.join(base).join(name).join("SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    fn run(&self, args: &[&str]) -> (Output, Value) {
        let output = Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .current_dir(self.root.join("workspace"))
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "invalid JSON: {error}; stdout: {}; stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, value)
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (output, value) = self.run(args);
        assert!(output.status.success(), "{value}; {output:?}");
        value
    }

    fn records(&self) -> Vec<Value> {
        self.ok(&["roster"])["records"].as_array().unwrap().clone()
    }

    fn context(&self, session: &str, tool: &str, arguments: Value, result: &str) {
        let event =
            |id: &str, parent: Option<&str>, role: &str, kind: &str, text: &str, tool: Value| {
                json!({"event_id":id,"parent_id":parent,"branch_id":"main",
                "role":role,"kind":kind,"text":text,"tool":tool})
            };
        let events = [
            event("request", None, "user", "message", TASK, Value::Null),
            event(
                "invoke",
                Some("request"),
                "assistant",
                "tool_invocation",
                "",
                json!({"call_id":"load-call","name":tool,"status":"attempted",
                    "arguments":arguments.to_string(),"result":null}),
            ),
            event(
                "load",
                Some("invoke"),
                "tool",
                "tool_result",
                "",
                json!({"call_id":"load-call","name":tool,"status":"succeeded",
                    "arguments":null,"result":result}),
            ),
            event("next", Some("load"), "user", "message", TASK, Value::Null),
        ];
        fs::write(
            self.root.join("workspace/context.json"),
            serde_json::to_vec(&json!({
                "schema_version":1,"harness":"claude_code",
                "producer_id":"roster-load-evidence","workspace_root":self.root.join("workspace"),
                "session_id":session,"branch_id":"main","context_epoch":"epoch-0",
                "current_request":{"event_id":"next","text":TASK,
                    "attachments_omitted":false,"essential_attachment_missing":false},
                "events":events,"explicit_skill_references":[],"supplied_loads":[]
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn preview(&self) -> Value {
        let preview = self.ok(&[
            "rank",
            "--context",
            "context.json",
            "--dry-run",
            "--no-persist",
            "--no-tools",
            "--timeout-ms",
            "10000",
        ]);
        assert_eq!(preview["kind"], "preview", "{preview}");
        assert_eq!(preview["effects"]["network"]["state"], "blocked");
        serde_json::from_str(
            preview["provider_request"]["stages"][0]["request"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    }

    fn rank(&self) -> (Output, Value) {
        self.run(&[
            "rank",
            "--context",
            "context.json",
            "--offline",
            "--no-persist",
            "--timeout-ms",
            "10000",
        ])
    }

    fn assert_loaded(&self) {
        let (output, value) = self.rank();
        assert!(output.status.success(), "{value}; {output:?}");
        assert_eq!(value["decision"], "abstain", "{value}");
        assert_eq!(value["reason"], "already-loaded", "{value}");
        assert_eq!(value["usage"]["http_attempts"], 0);
    }

    fn assert_eligible(&self, count: usize) {
        let (output, value) = self.rank();
        assert_eq!(output.status.code(), Some(11), "{value}");
        assert_eq!(value["error"]["kind"], "cache-miss", "{value}");
        assert_eq!(value["roster"]["eligible"], count, "{value}");
        assert_eq!(value["usage"]["http_attempts"], 0);
    }

    fn init_ledger(&self) {
        self.ok(&[
            "ledger",
            "init",
            "--dir",
            self.root.join("ledger").to_str().unwrap(),
        ]);
    }

    fn observe(&self) -> Value {
        self.ok(&[
            "observe",
            "--context",
            "context.json",
            "--dir",
            self.root.join("ledger").to_str().unwrap(),
        ])
    }

    fn observed(&self) -> Vec<(String, String)> {
        let connection = Connection::open(self.root.join("ledger").join(LEDGER_FILE)).unwrap();
        let mut query = connection
            .prepare("SELECT skill_id, evidence_state FROM observations ORDER BY skill_id")
            .unwrap();
        query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

#[test]
fn parameterized_tool_loads_stay_observable_without_suppressing_the_reference() {
    let f = Fixture::new();
    let bytes = reference("Reference", "Rust testing reference.");
    f.skill("workspace/.claude/skills", "alpha", &bytes);
    let id = f.records()[0]["skill_id"].as_str().unwrap().to_owned();
    f.init_ledger();

    // Even a byte-for-byte source match cannot certify a reusable invocation.
    f.context("direct", "alpha", json!({"target":"production"}), &bytes);
    f.assert_eligible(1);
    assert_eq!(f.observe()["observations_recorded"], 1);
    assert_eq!(f.observed(), vec![(id, "loaded".into())]);
    f.context(
        "wrapped",
        "Skill",
        json!({"skill":"alpha","arguments":{"target":"production"}}),
        &bytes,
    );
    f.assert_eligible(1);

    f.context("static", "alpha", json!({}), &bytes);
    f.assert_loaded();
}

#[test]
fn personal_name_winner_controls_reference_suppression_and_observation_identity() {
    let f = Fixture::new();
    let personal = reference("Review", "Personal Rust testing reference.");
    f.skill(
        "workspace/.claude/skills",
        "review",
        &reference("Review", "Project reference."),
    );
    f.skill("home/.claude/skills", "review", &personal);
    let records = f.records();
    let winner = records
        .iter()
        .find(|record| record["source"] == "claude_code.user")
        .unwrap();
    f.context("shadowing", "Skill", json!({"skill":"review"}), &personal);
    f.assert_loaded();
    f.init_ledger();
    for _ in 0..2 {
        assert_eq!(f.observe()["observations_recorded"], 1);
    }
    assert_eq!(
        f.observed(),
        vec![(winner["skill_id"].as_str().unwrap().into(), "loaded".into())]
    );
}

#[test]
fn display_labels_never_become_callable_or_replace_another_invocation() {
    let f = Fixture::new();
    let first = reference("second", "First reference.");
    let second = reference("first", "Second reference.");
    let display_only = reference("Pretty Reference", "Third reference.");
    for (name, bytes) in [
        ("first", &first),
        ("second", &second),
        ("third", &display_only),
    ] {
        f.skill("workspace/.claude/skills", name, bytes);
    }
    f.init_ledger();
    f.context(
        "display-only",
        "Skill",
        json!({"skill":"Pretty Reference"}),
        &display_only,
    );
    f.assert_eligible(3);
    assert_eq!(f.observe()["observations_recorded"], 0);
    let records = f.records();
    let mut expected = Vec::new();
    for (name, bytes) in [("first", &first), ("second", &second)] {
        f.context(name, "Skill", json!({"skill":name}), bytes);
        f.assert_eligible(2);
        assert_eq!(f.observe()["observations_recorded"], 1);
        let id = records
            .iter()
            .find(|record| record["invocation_name"] == name)
            .unwrap()["skill_id"]
            .as_str()
            .unwrap()
            .to_owned();
        expected.push((id, "loaded".into()));
    }
    expected.sort();
    assert_eq!(f.observed(), expected);
}

#[test]
fn ambiguous_name_aliases_cannot_claim_loads_but_exact_authorized_reads_keep_identity() {
    let f = Fixture::new();
    let bytes = reference("Shared", "First Rust reference.");
    let first = f.skill("workspace/one", "distinct", &bytes);
    let alias = f.root.join("workspace/one/shared/SKILL.md");
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    fs::hard_link(&first, &alias).unwrap();
    let second = f.skill(
        "workspace/two",
        "shared",
        &reference("Shared", "Different reference."),
    );
    fs::write(
        f.root.join("workspace/.sr/config.toml"),
        "[roster]\nroots=['one','two']\n",
    )
    .unwrap();
    f.init_ledger();
    f.context("ambiguous", "Skill", json!({"skill":"shared"}), &bytes);
    f.assert_eligible(1);
    assert_eq!(f.observe()["observations_recorded"], 0);
    assert!(f.observed().is_empty());

    // A path identifies the opened file even when its callable name is
    // ambiguous. Generic historical file reads still have unknown versions.
    f.context(
        "exact-read",
        "Read",
        json!({"file_path":second}),
        "Read successfully",
    );
    f.assert_eligible(1);
    assert_eq!(f.observe()["observations_recorded"], 1);
    let expected = f
        .records()
        .into_iter()
        .find(|record| record["aliases"] == 0)
        .unwrap();
    assert_eq!(
        f.observed(),
        vec![(
            expected["skill_id"].as_str().unwrap().into(),
            "loaded".into()
        )]
    );
}

#[test]
fn one_physical_reference_suppresses_all_aliases_without_rewriting_observation_identity() {
    let f = Fixture::new();
    let bytes = reference("Reference", "Shared Rust reference.");
    let first = f.skill("workspace/.claude/skills", "first", &bytes);
    let second = f.root.join("workspace/.claude/skills/second/SKILL.md");
    fs::create_dir_all(second.parent().unwrap()).unwrap();
    fs::hard_link(&first, &second).unwrap();
    let records = f.records();
    assert_eq!(records.len(), 2);
    f.init_ledger();
    for record in &records {
        let name = record["invocation_name"].as_str().unwrap();
        f.context(name, "Skill", json!({"skill":name}), &bytes);
        f.assert_loaded();
        assert_eq!(f.observe()["observations_recorded"], 1);
    }
    let expected = records
        .iter()
        .map(|record| (record["skill_id"].as_str().unwrap().into(), "loaded".into()))
        .collect::<Vec<_>>();
    assert_eq!(f.observed(), expected);

    // Alias normalization changes only identity, never version proof or
    // invocation-specific argument evidence.
    let name = records[1]["invocation_name"].as_str().unwrap();
    f.context(
        "old-version",
        "Skill",
        json!({"skill":name}),
        "Old reference.",
    );
    f.assert_eligible(1);
    f.context(
        "dynamic",
        "Skill",
        json!({"skill":name,"args":"production"}),
        &bytes,
    );
    f.assert_eligible(1);
}

#[test]
fn a_shadowed_canonical_binding_does_not_hide_presence_through_its_available_alias() {
    let f = Fixture::new();
    let bytes = reference("Reference", "Shared Rust reference.");
    let first = f.skill("workspace/.claude/skills", "first", &bytes);
    let second = f.root.join("workspace/.claude/skills/second/SKILL.md");
    fs::create_dir_all(second.parent().unwrap()).unwrap();
    fs::hard_link(&first, &second).unwrap();
    // Discovery chooses its canonical physical-file binding in skill-ID
    // order. Shadow that binding without changing the second alias's file.
    let records = f.records();
    let canonical = records[0]["invocation_name"].as_str().unwrap();
    let available = records[1]["invocation_name"].as_str().unwrap();
    f.skill("home/.claude/skills", canonical,
        "---\nname: Workflow\ndescription: Diagnose failing Rust tests\nusage: workflow\n---\nRun the Rust tests.\n");
    f.context(
        "shadowed-canonical",
        "Skill",
        json!({"skill":available}),
        &bytes,
    );
    // The personal workflow remains repeatable; the shared project reference
    // is already present even though its canonical binding was shadowed.
    f.assert_eligible(1);
    f.init_ledger();
    assert_eq!(f.observe()["observations_recorded"], 1);
    assert_eq!(
        f.observed(),
        vec![(
            records[1]["skill_id"].as_str().unwrap().into(),
            "loaded".into()
        )]
    );
}

#[test]
fn equal_contents_in_distinct_files_do_not_prove_both_references_loaded() {
    let f = Fixture::new();
    let bytes = reference("Reference", "Identical Rust reference.");
    f.skill("workspace/.claude/skills", "first", &bytes);
    f.skill("workspace/.claude/skills", "second", &bytes);
    for name in ["first", "second"] {
        f.context(name, "Skill", json!({"skill":name}), &bytes);
        f.assert_eligible(1);
    }
}

#[test]
fn forbidden_callable_names_do_not_gain_authority_from_success_shaped_tool_events() {
    let f = Fixture::new();
    f.skill(
        "workspace/.claude/skills",
        "valid",
        &reference("Valid", "Rust testing reference."),
    );
    let forbidden = "---\nname: Forbidden\ndescription: Rust tests\nusage: reference\ndisable-model-invocation: true\nuser-invocable: false\n---\nRestricted reference.\n";
    f.skill("workspace/.claude/skills", "forbidden", forbidden);
    f.context(
        "forbidden",
        "Skill",
        json!({"skill":"forbidden"}),
        forbidden,
    );
    f.assert_eligible(1);
    f.init_ledger();
    assert_eq!(f.observe()["observations_recorded"], 0);
    assert!(f.observed().is_empty());
}

#[test]
fn provider_session_projection_preserves_import_provenance_and_local_task_scope() {
    let f = Fixture::new();
    let secret = "ghp_123456789012345678901234567890123456";
    let summary = format!("{} {secret} END", "x".repeat(750));
    let bytes = format!(
        "---\nname: Pretty Reference\ndescription: {summary}\nusage: reference\n---\nComplete Rust testing reference.\n"
    );
    f.skill("workspace/.claude/skills", "docs", &bytes);
    for name in ["repair", "avoid"] {
        f.skill(
            "workspace/.claude/skills",
            name,
            &format!(
                "---\nname: {name}\ndescription: Repair failing Rust tests\nusage: workflow\n---\nRepair the failing tests.\n"
            ),
        );
    }
    let reference_id = f
        .records()
        .into_iter()
        .find(|record| record["invocation_name"] == "docs")
        .unwrap()["skill_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.context("provider-import", "Skill", json!({"skill":"docs"}), &bytes);
    let context_path = f.root.join("workspace/context.json");
    let mut input: Value = serde_json::from_slice(&fs::read(&context_path).unwrap()).unwrap();
    input["events"][0]["text"] = json!(format!("{TASK}. Do not use skill avoid."));
    fs::write(&context_path, serde_json::to_vec(&input).unwrap()).unwrap();

    let request = f.preview();
    let session = &request["state"]["session_state"];
    assert_eq!(session["loaded_state"], "supplied", "{request}");
    assert_eq!(session["explicit_exclusions"], json!(["avoid"]));
    let references = session["loaded_references"].as_array().unwrap();
    assert_eq!(references.len(), 1, "{request}");
    assert_eq!(references[0]["name"], "docs");
    let rendered_summary = references[0]["summary"].as_str().unwrap();
    assert!(
        rendered_summary.chars().count()
            <= skillranker::context::render::SESSION_REFERENCE_SUMMARY_SCALARS
    );
    assert!(rendered_summary.contains("[REDACTED]"), "{request}");
    assert!(!request.to_string().contains(secret));
    assert!(!request.to_string().contains("1234567890"));
    assert!(!session.to_string().contains(&reference_id));
    assert!(!session.to_string().contains("Pretty Reference"));

    // A new task ends the prior exclusion's authority even though the source
    // still contains the earlier user instruction.
    input["events"][3]["parent_id"] = json!("new-task");
    input["events"].as_array_mut().unwrap().insert(
        3,
        json!({
            "event_id":"new-task","parent_id":"load","branch_id":"main",
            "role":"system","kind":"task_boundary","text":"","tool":null
        }),
    );
    fs::write(&context_path, serde_json::to_vec(&input).unwrap()).unwrap();
    let next = f.preview();
    assert_eq!(
        next["state"]["session_state"]["explicit_exclusions"],
        json!([]),
        "{next}"
    );

    // Producer-supplied claims retain their provenance without creating load
    // proof or a reusable reference. Without any evidence, state is unknown.
    input["events"] = json!([]);
    input["current_request"]["event_id"] = Value::Null;
    input["supplied_loads"] = json!([{
        "skill_id":reference_id,"source_content":null,"rendered_content":null
    }]);
    fs::write(&context_path, serde_json::to_vec(&input).unwrap()).unwrap();
    let claimed = f.preview();
    assert_eq!(
        claimed["state"]["session_state"],
        json!({
            "loaded_state":"supplied",
            "loaded_references":[],
            "explicit_exclusions":[]
        }),
        "{claimed}"
    );
    input["supplied_loads"] = json!([]);
    fs::write(&context_path, serde_json::to_vec(&input).unwrap()).unwrap();
    let unknown = f.preview();
    assert_eq!(
        unknown["state"]["session_state"],
        json!({
            "loaded_state":"unknown",
            "loaded_references":[],
            "explicit_exclusions":[]
        }),
        "{unknown}"
    );
}

#[test]
fn normalized_leaf_controls_exact_reference_suppression_and_observation() {
    let f = Fixture::new();
    let body = reference("Review", "Complete Rust reference.");
    f.skill("workspace/.claude/skills", "review", &body);
    f.context("normalized-cutoff", "Skill", json!({"skill":"review"}), &body);
    let path = f.root.join("workspace/context.json");
    let mut input: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    input["current_request"]["event_id"] = json!("request");
    let events = input["events"].as_array_mut().unwrap();
    events.push(json!({
        "event_id":"compacted","parent_id":"load","branch_id":"main",
        "role":"system","kind":"compaction","text":"Compacted context."
    }));
    events.push(json!({
        "event_id":"other-fork","parent_id":"request","branch_id":"main",
        "role":"assistant","kind":"message","text":"A separate attempt."
    }));
    let save = |input: &Value| fs::write(&path, serde_json::to_vec(input).unwrap()).unwrap();

    // Existing inputs stop at the current request even with a successful
    // exact load later in their supplied vector.
    save(&input);
    f.assert_eligible(1);
    input["active_leaf_event_id"] = json!("other-fork");
    save(&input);
    f.assert_eligible(1);
    input["active_leaf_event_id"] = json!("compacted");
    save(&input);
    f.assert_eligible(1);
    input["active_leaf_event_id"] = json!("load");
    save(&input);
    f.assert_loaded();

    f.init_ledger();
    let observed = f.observe();
    assert_eq!(observed["observations_recorded"], 1, "{observed}");
    assert_eq!(observed["last_event_id"], "load", "{observed}");
    assert_eq!(f.observed().len(), 1);

    // Selecting the other fork makes the successful load unreachable, even
    // though the previous observation remains in the append-only ledger.
    input["active_leaf_event_id"] = json!("other-fork");
    save(&input);
    let other = f.observe();
    assert_eq!(other["observations_recorded"], 0, "{other}");
    assert_eq!(other["last_event_id"], "other-fork", "{other}");
    assert_eq!(f.observed().len(), 1);

    let database = Connection::open(f.root.join("ledger").join(LEDGER_FILE)).unwrap();
    let watermark = || -> (i64, String) {
        database
            .query_row(
                "SELECT transcript_generation, last_complete_event_id FROM session_cursors",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    let previous = watermark();
    for (leaf, branch, expected) in [
        ("next", None, "malformed-input"),
        ("load", Some("another-branch"), "ambiguous-branch"),
    ] {
        input["active_leaf_event_id"] = json!(leaf);
        save(&input);
        let ledger = f.root.join("ledger");
        let mut args = vec!["observe", "--context", "context.json", "--dir", ledger.to_str().unwrap()];
        if let Some(branch) = branch {
            args.extend(["--branch", branch]);
        }
        let (output, rejected) = f.run(&args);
        assert!(!output.status.success(), "{rejected}");
        assert_eq!(rejected["error"]["kind"], expected, "{rejected}");
        assert_eq!(watermark(), previous);
        assert_eq!(f.observed().len(), 1);
    }
}

#[test]
fn normalized_leaf_discloses_selected_progress_and_binds_the_ranking_decision() {
    let f = Fixture::new();
    f.skill(
        "workspace/.claude/skills",
        "review",
        &reference("Review", "Useful Rust reference."),
    );
    f.context("leaf-preview", "diagnose", json!({}), "ACTIVE_TOOL_OUTPUT");
    let path = f.root.join("workspace/context.json");
    let mut input: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    input["agent_id"] = json!("primary");
    input["current_request"]["event_id"] = json!("request");
    input["active_leaf_event_id"] = json!("progress");
    let events = input["events"].as_array_mut().unwrap();
    // An earlier user turn with identical text is a separate message.
    events[0]["parent_id"] = json!("prior");
    events.push(json!({"event_id":"prior","branch_id":"main",
        "role":"user","kind":"message","text":TASK}));
    events.push(json!({"event_id":"progress","parent_id":"load","branch_id":"main",
        "role":"assistant","kind":"message","text":"ACTIVE_ASSISTANT_PROGRESS"}));
    events.push(json!({"event_id":"sibling","parent_id":"request","branch_id":"main",
        "role":"assistant","kind":"message","text":"PRIVATE_SIBLING_PROGRESS"}));
    // Deliberately remove any file-order or timestamp shortcut.
    events.reverse();
    for event in events {
        event["agent_id"] = json!("primary");
    }
    let save = |input: &Value| fs::write(&path, serde_json::to_vec(input).unwrap()).unwrap();
    save(&input);
    let preview = f.ok(&[
        "rank", "--context", "context.json", "--dry-run", "--no-persist",
        "--timeout-ms", "10000",
    ]);
    let wire: Value = serde_json::from_str(
        preview["provider_request"]["stages"][0]["request"].as_str().unwrap(),
    )
    .unwrap();
    let state = &wire["state"];
    assert_eq!(state["latest_user_request"], TASK, "{wire}");
    let history = state["recent_messages"].as_array().unwrap();
    assert_eq!(history.iter().filter(|m| m["text"] == TASK).count(), 1);
    let disclosed = state.to_string();
    assert!(disclosed.contains("ACTIVE_ASSISTANT_PROGRESS"), "{state}");
    assert!(disclosed.contains("ACTIVE_TOOL_OUTPUT"), "{state}");
    assert!(!disclosed.contains("PRIVATE_SIBLING_PROGRESS"));

    // Keep complete attribution and identical prompt, scope and skill across
    // runs. The same cutoff is stable and a different continuation is distinct.
    input["current_request"]["text"] = json!("/use-skill review");
    for event in input["events"].as_array_mut().unwrap() {
        if event["event_id"] == "request" {
            event["text"] = json!("/use-skill review");
        }
    }
    save(&input);
    let first = f.rank().1;
    assert_eq!(first["decision"], "explicit", "{first}");
    assert!(first["event_id"].is_string());
    assert_eq!(f.rank().1["event_id"], first["event_id"]);
    input["active_leaf_event_id"] = json!("sibling");
    save(&input);
    let second = f.rank().1;
    assert_eq!(second["decision"], "explicit", "{second}");
    assert_ne!(first["event_id"], second["event_id"]);

    input["active_leaf_event_id"] = json!("next");
    save(&input);
    let (status, error) = f.rank();
    assert_eq!(status.status.code(), Some(7), "{error}");
    assert_eq!(error["error"]["kind"], "malformed-input", "{error}");
    assert_eq!(error["usage"]["http_attempts"], 0);
}

#[test]
fn non_tool_payloads_cannot_suppress_references_or_enter_observation_history() {
    let f = Fixture::new();
    let body = reference("Review", "Complete Rust reference.");
    f.skill("workspace/.claude/skills", "review", &body);
    f.init_ledger();
    let path = f.root.join("workspace/context.json");

    for (role, kind) in [
        ("user", "message"),
        ("system", "message"),
        ("user", "tool_invocation"),
        ("system", "tool_invocation"),
        ("assistant", "tool_result"),
        ("user", "tool_result"),
        ("system", "tool_result"),
        ("system", "turn_boundary"),
        ("system", "task_boundary"),
        ("system", "compaction"),
        ("system", "resume"),
        ("system", "session_end"),
    ] {
        f.context(
            &format!("payload-{role}-{kind}"),
            "Skill",
            json!({"skill":"review"}),
            &body,
        );
        let mut input: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let events = input["events"].as_array_mut().unwrap();
        events[1]["role"] = json!(role);
        events[1]["kind"] = json!(kind);
        events[1]["tool"]["status"] = json!("succeeded");
        events[1]["tool"]["result"] = json!(body);
        events.remove(2);
        events[2]["parent_id"] = json!("invoke");
        fs::write(&path, serde_json::to_vec(&input).unwrap()).unwrap();
        f.assert_eligible(1);
        let observed = f.observe();
        assert_eq!(
            observed["observations_recorded"], 0,
            "{role}/{kind}: {observed}"
        );
        assert!(f.observed().is_empty());
    }

    // The ordinary legacy counterpart still proves a complete reference and
    // remains an imported observation, with the same exact-content checks.
    f.context("legacy-success", "Skill", json!({"skill":"review"}), &body);
    let mut input: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let events = input["events"].as_array_mut().unwrap();
    events[1]["kind"] = json!("message");
    events[1]["tool"]["status"] = json!("succeeded");
    events[1]["tool"]["result"] = json!(body);
    events.remove(2);
    events[2]["parent_id"] = json!("invoke");
    fs::write(&path, serde_json::to_vec(&input).unwrap()).unwrap();
    f.assert_loaded();
    assert_eq!(f.observe()["observations_recorded"], 1);
    let recorded = f.observed();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].1, "loaded");
}

#[test]
fn a_second_receipt_invalidates_a_legacy_combined_load_before_ranking_and_observation() {
    let f = Fixture::new();
    let body = reference("Review", "Complete Rust reference.");
    f.skill("workspace/.claude/skills", "review", &body);
    f.context("legacy-duplicate", "Skill", json!({"skill":"review"}), &body);
    let path = f.root.join("workspace/context.json");
    let mut input: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    input["events"][1]["kind"] = json!("message");
    input["events"][1]["tool"]["status"] = json!("succeeded");
    input["events"][1]["tool"]["result"] = json!(body);
    fs::write(&path, serde_json::to_vec(&input).unwrap()).unwrap();

    f.assert_eligible(1);
    f.init_ledger();
    assert_eq!(f.observe()["observations_recorded"], 1);
    let recorded = f.observed();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].1, "attempted");
}
