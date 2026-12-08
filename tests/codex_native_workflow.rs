#![cfg(unix)]
//! Real CLI journeys for explicit, self-contained Codex legacy and paginated rollouts.
//! Configured inventory is exported through the CLI; tool success requires the
//! exact durable MCP receipt and an explicitly registered direct skill tool.

use rusqlite::Connection;
use serde_json::{Value, json};
use skillranker::context::CursorKind;
use skillranker::context::codex::{CodexError, CodexSnapshot, parse_codex_transcript};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const STAMP: &str = "2026-01-01T00:00:00Z";
const PROMPT: &str = "Review the Rust changes for defects and missing tests.";
const SKILL_TOOL: &str = "mcp__skills__rust_review";
const CONFIG: &str = "[roster]\nroots = ['skills']\n";

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    skill_text: String,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sr-codex-workflow-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        for directory in [
            "workspace/.sr",
            "workspace/skills/mcp__skills__rust_review",
            "workspace/.claude/skills/claude-only",
            "home",
            "config",
            "data/sr",
            "cache",
        ] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(directory))
                .unwrap();
        }
        let root = fs::canonicalize(root).unwrap();
        let workspace = root.join("workspace");
        fs::write(workspace.join(".sr/config.toml"), CONFIG).unwrap();
        let skill_text = format!(
            "---\nname: {SKILL_TOOL}\ndescription: Review Rust changes for defects and missing tests\nusage: reference\n---\nInspect ownership and error paths, then verify the regression tests.\n"
        );
        fs::write(
            workspace.join("skills/mcp__skills__rust_review/SKILL.md"),
            &skill_text,
        )
        .unwrap();
        fs::write(
            workspace.join(".claude/skills/claude-only/SKILL.md"),
            "---\nname: claude-only\ndescription: CLAUDE_INVENTORY_PRIVATE\n---\nClaude-only procedure.\n",
        ).unwrap();
        let fixture = Self {
            root,
            workspace,
            skill_text,
        };
        fixture.ok(&["ledger", "init", "--json"]);
        fixture.export_manifest();
        fixture
    }

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("SR_TIMEOUT_MS", "20000")
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .args(arguments)
            .output()
            .unwrap()
    }

    fn ok(&self, arguments: &[&str]) -> Value {
        let output = self.run(arguments);
        assert!(
            output.status.success(),
            "args={arguments:?}; stdout={}; stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn export_manifest(&self) {
        let receipt = self.ok(&[
            "roster",
            "--export-manifest",
            "codex-roster.json",
            "--harness",
            "codex",
        ]);
        assert_eq!(receipt["records"], 1);
    }

    fn base(&self) -> Vec<Value> {
        vec![
            record(
                "session_meta",
                json!({
                    "id":"same-session", "session_id":"same-session", "cwd":self.workspace,
                    "timestamp":STAMP, "originator":"codex_cli_rs", "cli_version":"0.0.0-fixture",
                    "source":"cli", "history_mode":"legacy", "history_base":null
                }),
            ),
            record(
                "event_msg",
                json!({"type":"task_started", "turn_id":"turn-1"}),
            ),
            user(PROMPT),
        ]
    }

    fn write(&self, rows: &[Value]) {
        let text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(self.workspace.join("rollout.jsonl"), text).unwrap();
    }

    fn parsed(&self) -> CodexSnapshot {
        parse_codex_transcript(
            &fs::read(self.workspace.join("rollout.jsonl")).unwrap(),
            &self.workspace,
            CursorKind::Ranking,
        )
        .unwrap()
    }

    fn rank(&self, more: &[&str]) -> Value {
        let mut arguments = vec![
            "rank",
            "--transcript",
            "rollout.jsonl",
            "--harness",
            "codex",
            "--roster",
            "codex-roster.json",
            "--json",
        ];
        arguments.extend_from_slice(more);
        self.ok(&arguments)
    }

    fn preview(&self, more: &[&str]) -> Value {
        let mut arguments = vec!["--dry-run", "--no-persist"];
        arguments.extend_from_slice(more);
        let preview = self.rank(&arguments);
        assert_eq!(preview["kind"], "preview", "{preview}");
        preview
    }

    fn observe(&self, more: &[&str]) -> Value {
        let mut arguments = vec![
            "observe",
            "--transcript",
            "rollout.jsonl",
            "--harness",
            "codex",
            "--roster",
            "codex-roster.json",
            "--json",
        ];
        arguments.extend_from_slice(more);
        self.ok(&arguments)
    }

    fn connection(&self) -> Connection {
        Connection::open(self.root.join("data/sr/ledger.sqlite3")).unwrap()
    }

    fn counts(&self) -> (i64, i64, i64) {
        self.connection().query_row(
            "SELECT (SELECT count(*) FROM ranking_events), (SELECT count(*) FROM observations), (SELECT count(*) FROM session_cursors)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap()
    }

    fn observations(&self) -> Vec<(String, String, String, String)> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT observation_id, source_event_key, evidence_state, agent_branch FROM observations ORDER BY observation_id",
        ).unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    fn skill_call(&self, id: &str) -> Vec<Value> {
        vec![
            call(id, SKILL_TOOL, json!({})),
            result(id, &self.skill_text),
        ]
    }

    fn assert_refused(&self, expected_kind: &str, expected_code: i32) {
        for command in ["rank", "observe"] {
            let output = self.run(&[
                command,
                "--transcript",
                "rollout.jsonl",
                "--harness",
                "codex",
                "--roster",
                "codex-roster.json",
                "--json",
            ]);
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected_code),
                "{command}: {value}"
            );
            assert_eq!(value["error"]["kind"], expected_kind, "{command}: {value}");
            assert_eq!(self.counts(), (0, 0, 0));
        }
    }
}

fn record(kind: &str, payload: Value) -> Value {
    json!({"timestamp":STAMP, "type":kind, "payload":payload})
}

fn user(text: &str) -> Value {
    record(
        "event_msg",
        json!({
            "type":"user_message", "message":text, "images":[], "local_images":[]
        }),
    )
}

fn message(role: &str, text: &str) -> Value {
    record(
        "response_item",
        json!({
            "type":"message", "role":role,
            "content":[{
                "type":if role == "assistant" { "output_text" } else { "input_text" },
                "text":text
            }]
        }),
    )
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    record(
        "response_item",
        json!({
            "type":"function_call", "call_id":id, "name":name,
            "arguments":arguments.to_string()
        }),
    )
}

fn result(id: &str, text: &str) -> Value {
    record(
        "response_item",
        json!({
            "type":"function_call_output", "call_id":id, "output":text
        }),
    )
}

fn receipt(id: &str, failed: bool) -> Value {
    record(
        "event_msg",
        json!({
            "type":"mcp_tool_call_end", "call_id":id,
            "invocation":{"server":"skills", "tool":"rust_review", "arguments":{}},
            "result":{"Ok":{"content":[], "isError":failed}}
        }),
    )
}

fn provider_request(preview: &Value) -> Value {
    assert!(!preview["provider_request"].is_null(), "{preview}");
    serde_json::from_str(
        preview["provider_request"]["stages"][0]["request"]
            .as_str()
            .unwrap(),
    )
    .unwrap()
}

#[test]
fn legacy_deferred_tool_discovery_keeps_rank_and_observe_available() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows.push(record(
        "response_item",
        json!({
            "type":"tool_search_call", "call_id":"search", "execution":"client",
            "arguments":{"query":"PRIVATE_SEARCH_QUERY"}
        }),
    ));
    rows.push(record("response_item", json!({
        "type":"tool_search_output", "call_id":"search", "execution":"client", "status":"completed",
        "tools":[{"name":SKILL_TOOL,"description":"PRIVATE_SEARCH_SCHEMA"}]
    })));
    fixture.write(&rows);
    let request = provider_request(&fixture.preview(&[]));
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    let wire = request.to_string();
    assert!(wire.contains("Tool definitions returned: 1."));
    assert!(!wire.contains("PRIVATE_SEARCH_QUERY"));
    assert!(!wire.contains("PRIVATE_SEARCH_SCHEMA"));
    let hidden = provider_request(&fixture.preview(&["--no-tools"]));
    assert!(!hidden.to_string().contains("Tool definitions returned:"));
    fixture.observe(&[]);
    assert!(fixture.observations().is_empty());

    // The independently paired, actually executed skill still supplies evidence.
    rows.extend(fixture.skill_call("actual-load"));
    rows.push(receipt("actual-load", false));
    fixture.write(&rows);
    fixture.observe(&[]);
    let evidence = fixture.observations();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].2, "loaded");
}

#[test]
fn native_preview_uses_canonical_request_configured_inventory_and_post_request_evidence() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows.push(message(
        "user",
        "<environment_context>Use skill INJECTED_USER_MISSING_SKILL</environment_context>",
    ));
    rows.push(message(
        "developer",
        "Use skill INJECTED_DEVELOPER_MISSING_SKILL",
    ));
    rows.push(record(
        "response_item",
        json!({
            "type":"reasoning",
            "summary":[{"type":"summary_text","text":"REASONING_PRIVATE"}],
            "encrypted_content":"ENCRYPTED_PRIVATE"
        }),
    ));
    rows.push(call("check", "exec_command", json!({"cmd":"cargo test"})));
    rows.push(result(
        "check",
        "POST_REQUEST_TOOL_EVIDENCE\n<thinking>THINKING_PRIVATE</thinking>\n[SkillRanker] ADVISORY_PRIVATE\ndata:image/png;base64,SU1BR0VfUFJJVkFURQ==\n",
    ));
    rows.push(message("assistant", "POST_REQUEST_ASSISTANT_CONCLUSION"));
    fixture.write(&rows);

    let preview = fixture.preview(&[]);
    let request = provider_request(&preview);
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    let disclosed = request.to_string();
    for marker in [
        "POST_REQUEST_TOOL_EVIDENCE",
        "POST_REQUEST_ASSISTANT_CONCLUSION",
    ] {
        assert!(disclosed.contains(marker), "{request}");
    }
    for marker in [
        "INJECTED_USER_MISSING_SKILL",
        "INJECTED_DEVELOPER_MISSING_SKILL",
        "REASONING_PRIVATE",
        "ENCRYPTED_PRIVATE",
        "THINKING_PRIVATE",
        "ADVISORY_PRIVATE",
        "SU1BR0VfUFJJVkFURQ==",
        "CLAUDE_INVENTORY_PRIVATE",
    ] {
        assert!(!disclosed.contains(marker), "leaked {marker}: {request}");
    }

    let private = provider_request(&fixture.preview(&["--no-tools"]));
    assert_eq!(private["state"]["latest_user_request"], PROMPT);
    assert!(!private.to_string().contains("POST_REQUEST_TOOL_EVIDENCE"));
    assert!(
        private
            .to_string()
            .contains("POST_REQUEST_ASSISTANT_CONCLUSION")
    );
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn exact_mcp_receipt_upgrades_one_attempted_observation_without_fabricating_generic_success() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    fixture.write(&rows);
    let ranking = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    assert_eq!(ranking["decision"], "explicit");
    assert_eq!(ranking["harness"], "codex");
    rows.extend(fixture.skill_call("load"));
    fixture.write(&rows);

    let unproven = fixture.observe(&[]);
    assert_eq!(unproven["observations_recorded"], 1, "{unproven}");
    let attempted = fixture.observations();
    assert_eq!(attempted.len(), 1);
    assert_eq!(attempted[0].2, "attempted");
    assert!(attempted[0].1.starts_with("native:"));
    assert!(attempted[0].1.contains("codex"));
    assert!(attempted[0].1.contains("rollout-jsonl-4"));
    assert!(!fixture.preview(&[])["provider_request"].is_null());

    // Matching output bytes alone, another tool's receipt, changed arguments,
    // and explicit failure all leave this exact source invocation attempted.
    for variant in ["wrong-tool", "wrong-arguments", "failed"] {
        let mut completion = receipt("load", variant == "failed");
        if variant == "wrong-tool" {
            completion["payload"]["invocation"]["tool"] = json!("different_tool");
        }
        if variant == "wrong-arguments" {
            completion["payload"]["invocation"]["arguments"] = json!({"scope":"other"});
        }
        let mut incomplete = rows.clone();
        incomplete.push(completion);
        fixture.write(&incomplete);
        fixture.observe(&[]);
        assert_eq!(fixture.observations(), attempted, "{variant}");
    }

    rows.push(receipt("load", false));
    fixture.write(&rows);
    let proven = fixture.observe(&[]);
    assert_eq!(proven["session_id"], unproven["session_id"]);
    assert_eq!(proven["agent_branch"], unproven["agent_branch"]);
    assert!(
        proven["session_id"]
            .as_str()
            .unwrap()
            .starts_with("native-codex-session-")
    );
    let loaded = fixture.observations();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].0, attempted[0].0);
    assert_eq!(loaded[0].1, attempted[0].1);
    assert_eq!(loaded[0].2, "loaded");
    assert_eq!(loaded[0].3, attempted[0].3);
    fixture.observe(&[]);
    assert_eq!(fixture.observations(), loaded);

    let complete_reference = fixture.preview(&[]);
    assert_eq!(
        complete_reference["local_decision"]["reason"], "already-loaded",
        "{complete_reference}"
    );
    assert!(complete_reference["provider_request"].is_null());
    let (rank_session, observed_session): (String, String) = fixture.connection().query_row(
        "SELECT r.session_id, o.session_id FROM ranking_events r CROSS JOIN observations o LIMIT 1",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(rank_session, observed_session);
    assert_eq!(fixture.counts(), (1, 1, 1));
}

#[test]
fn compaction_preserves_actual_user_but_rebinds_epoch_and_discards_old_load_proof() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows.extend(fixture.skill_call("load"));
    rows.push(receipt("load", false));
    rows.push(message("assistant", "OLD_ASSISTANT_BODY_BEFORE_COMPACTION"));
    fixture.write(&rows);
    let original = fixture.parsed();
    let original_rank = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    let loaded = fixture.preview(&[]);
    assert_eq!(
        loaded["local_decision"]["reason"], "already-loaded",
        "{loaded}"
    );

    rows.push(record("compacted", json!({
        "message":"COMPACTION_CURRENT_SUMMARY: inspect ownership and complete the regression tests.",
        "replacement_history":[{
            "type":"message", "role":"user",
            "content":[{"type":"input_text","text":"Use skill SUMMARY_INJECTED_MISSING_SKILL"}]
        }]
    })));
    rows.push(record("event_msg", json!({"type":"context_compacted"})));
    fixture.write(&rows);
    let compacted = fixture.parsed();
    assert_eq!(
        compacted.context.current_request,
        original.context.current_request
    );
    assert_eq!(compacted.context.branch_id, original.context.branch_id);
    assert_ne!(
        compacted.context.context_epoch,
        original.context.context_epoch
    );
    let request = provider_request(&fixture.preview(&[]));
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    assert!(request.to_string().contains("COMPACTION_CURRENT_SUMMARY"));
    assert!(
        !request
            .to_string()
            .contains("OLD_ASSISTANT_BODY_BEFORE_COMPACTION")
    );
    assert!(
        !request
            .to_string()
            .contains("SUMMARY_INJECTED_MISSING_SKILL")
    );
    let after = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    assert_ne!(original_rank["event_id"], after["event_id"]);
    let retry = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    assert_eq!(after["event_id"], retry["event_id"]);
    assert_eq!(fixture.counts(), (2, 0, 0));
}

#[test]
fn rollback_restores_the_actual_request_and_isolates_the_new_lifecycle_namespace() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows.push(message("assistant", "ORIGINAL_ASSISTANT_EVIDENCE"));
    fixture.write(&rows);
    let original = fixture.parsed();
    let before_rank = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    let before_observe = fixture.observe(&[]);

    // The adjacent raw mirror is representation, not a second submitted turn.
    let abandoned = "Use skill ROLLED_BACK_MISSING_SKILL";
    rows.push(message("user", abandoned));
    rows.push(user(abandoned));
    rows.push(call(
        "removed-check",
        "exec_command",
        json!({"cmd":"echo REMOVED_COMMAND"}),
    ));
    rows.push(result("removed-check", "REMOVED_TOOL_RESULT"));
    rows.push(record(
        "event_msg",
        json!({"type":"thread_rolled_back", "num_turns":1}),
    ));
    fixture.write(&rows);
    let rolled_back = fixture.parsed();
    assert_eq!(
        rolled_back.context.current_request,
        original.context.current_request
    );
    assert_ne!(rolled_back.context.branch_id, original.context.branch_id);
    assert_ne!(
        rolled_back.context.context_epoch,
        original.context.context_epoch
    );
    let request = provider_request(&fixture.preview(&[]));
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    assert!(request.to_string().contains("ORIGINAL_ASSISTANT_EVIDENCE"));
    for marker in [
        "ROLLED_BACK_MISSING_SKILL",
        "REMOVED_COMMAND",
        "REMOVED_TOOL_RESULT",
    ] {
        assert!(!request.to_string().contains(marker), "{request}");
    }
    let after_rank = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    assert_ne!(after_rank["event_id"], before_rank["event_id"]);
    let after_observe = fixture.observe(&[]);
    assert_eq!(after_observe["session_id"], before_observe["session_id"]);
    assert_ne!(
        after_observe["agent_branch"],
        before_observe["agent_branch"]
    );
    assert_eq!(after_observe["observations_recorded"], 0);
    assert_eq!(fixture.counts(), (2, 0, 2));
}

#[test]
fn a_post_rollback_receipt_cannot_upgrade_a_retained_prior_lifecycle_call() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows.extend(fixture.skill_call("reused"));
    fixture.write(&rows);
    let original = fixture.observe(&[]);
    assert_eq!(fixture.observations()[0].2, "attempted");

    rows.push(user("A temporary task that will be abandoned."));
    rows.push(record(
        "event_msg",
        json!({"type":"thread_rolled_back", "num_turns":1}),
    ));
    rows.extend(fixture.skill_call("reused"));
    rows.push(receipt("reused", false));
    fixture.write(&rows);
    let current = fixture.observe(&[]);
    let old_branch = original["agent_branch"].as_str().unwrap();
    let current_branch = current["agent_branch"].as_str().unwrap();
    assert_ne!(old_branch, current_branch);
    let observed = fixture.observations();
    assert_eq!(observed.len(), 3);
    let older: Vec<_> = observed.iter().filter(|row| row.3 == old_branch).collect();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].2, "attempted");
    let mut current_states: Vec<_> = observed
        .iter()
        .filter(|row| row.3 == current_branch)
        .map(|row| row.2.as_str())
        .collect();
    current_states.sort_unstable();
    assert_eq!(current_states, ["attempted", "loaded"]);
    fixture.observe(&[]);
    assert_eq!(fixture.observations(), observed);
    assert_eq!(fixture.counts(), (0, 3, 2));
}

#[test]
fn missing_roster_foreign_workspace_and_incomplete_or_external_history_cannot_persist() {
    let fixture = Fixture::new();
    let valid = fixture.base();
    fixture.write(&valid);
    assert_eq!(
        provider_request(&fixture.preview(&[]))["state"]["latest_user_request"],
        PROMPT
    );
    for command in ["rank", "observe"] {
        let output = fixture.run(&[
            command,
            "--transcript",
            "rollout.jsonl",
            "--harness",
            "codex",
            "--json",
        ]);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(5), "{command}: {value}");
        assert_eq!(fixture.counts(), (0, 0, 0));
    }
    fs::write(fixture.workspace.join(".sr/config.toml"), "").unwrap();
    fixture.assert_refused("unusable-roster", 5);
    fs::write(fixture.workspace.join(".sr/config.toml"), CONFIG).unwrap();

    let mut foreign = valid.clone();
    foreign[0]["payload"]["cwd"] = json!("/a-different-workspace");
    fixture.write(&foreign);
    let mismatch = CodexError::WorkspaceMismatch.kind();
    fixture.assert_refused(mismatch.as_str(), mismatch.exit_code() as i32);

    fixture.write(&valid);
    let mut partial = fs::read(fixture.workspace.join("rollout.jsonl")).unwrap();
    partial.extend_from_slice(b"{\"type\":\"event_msg\"");
    fs::write(fixture.workspace.join("rollout.jsonl"), partial).unwrap();
    fixture.assert_refused("insufficient-context", 3);

    let mut bounded = valid.clone();
    for _ in 0..CursorKind::Ranking.record_cap() {
        bounded.push(record("event_msg", json!({"type":"token_count"})));
    }
    bounded.push(user(
        "A retained latest request with an incomplete history.",
    ));
    fixture.write(&bounded);
    fixture.assert_refused("insufficient-context", 3);

    let unsupported = CodexError::UnsupportedHistory.kind();
    for (field, value) in [
        ("history_mode", json!("unsupported-future-mode")),
        (
            "history_base",
            json!({"thread_id":"external", "end_byte_offset":100}),
        ),
        ("forked_from_id", json!("a-parent-thread")),
    ] {
        let mut rows = valid.clone();
        rows[0]["payload"][field] = value;
        fixture.write(&rows);
        fixture.assert_refused(unsupported.as_str(), unsupported.exit_code() as i32);
    }
    assert_eq!(fixture.counts(), (0, 0, 0));
}

fn paginated_item(turn: &str, item: Value) -> Value {
    record(
        "event_msg",
        json!({
            "type": "item_completed",
            "thread_id": "same-session",
            "turn_id": turn,
            "item": item,
            "started_at_ms": null,
            "completed_at_ms": 0
        }),
    )
}

fn paginated_user(turn: &str, id: &str, text: &str) -> Value {
    paginated_item(
        turn,
        json!({
            "type": "UserMessage",
            "id": id,
            "content": [{"type": "text", "text": text, "text_elements": []}]
        }),
    )
}

fn paginated_base(fixture: &Fixture) -> Vec<Value> {
    let mut rows = fixture.base();
    rows[0]["payload"]["history_mode"] = json!("paginated");
    rows[1]["payload"]["root_turn_id"] = json!("turn-1");
    rows[2] = paginated_user("turn-1", "user-1", PROMPT);
    rows
}

#[test]
fn completed_codex_turns_preserve_continuation_context_and_explicit_requirements() {
    for paginated in [false, true] {
        let fixture = Fixture::new();
        let mut rows = if paginated {
            paginated_base(&fixture)
        } else {
            fixture.base()
        };
        rows.push(record(
            "event_msg",
            json!({
                "type":"task_complete", "turn_id":"turn-1", "root_turn_id":"turn-1"
            }),
        ));
        rows.push(record(
            "event_msg",
            json!({
                "type":"turn_started", "turn_id":"turn-2", "root_turn_id":"turn-2"
            }),
        ));
        rows.push(if paginated {
            paginated_user("turn-2", "user-2", "continue")
        } else {
            user("continue")
        });
        fixture.write(&rows);
        for profile in ["minimal", "standard"] {
            let preview = fixture.preview(&["--context-profile", profile]);
            let request = provider_request(&preview);
            assert_eq!(request["state"]["latest_user_request"], "continue");
            assert_eq!(request["state"]["task_anchor"], PROMPT);
            assert_eq!(preview["effects"]["network"]["state"], "blocked");
        }

        let directive = format!("/use-skill {SKILL_TOOL}");
        rows[2] = if paginated {
            paginated_user("turn-1", "user-1", &directive)
        } else {
            user(&directive)
        };
        fixture.write(&rows);
        let explicit = fixture.rank(&["--offline", "--no-persist"]);
        assert_eq!(explicit["decision"], "explicit", "{explicit}");
        assert_eq!(explicit["skills"][0]["invocation_name"], SKILL_TOOL);
        assert_eq!(explicit["usage"]["http_attempts"], 0);
        assert_eq!(fixture.counts(), (0, 0, 0));
    }
}

#[test]
fn a_native_turn_start_cannot_invent_a_missing_continuation_objective() {
    let fixture = Fixture::new();
    let mut rows = fixture.base();
    rows[2] = user("continue");
    fixture.write(&rows);
    let output = fixture.run(&[
        "rank",
        "--transcript",
        "rollout.jsonl",
        "--harness",
        "codex",
        "--roster",
        "codex-roster.json",
        "--dry-run",
        "--json",
    ]);
    let error: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(7), "{error}");
    assert_eq!(error["error"]["kind"], "insufficient-context");
    assert_eq!(fixture.counts(), (0, 0, 0));
}

fn selected_skill(fixture: &Fixture) -> Value {
    json!({
        "type": "skill",
        "name": SKILL_TOOL,
        "path": fixture.workspace.join(format!("skills/{SKILL_TOOL}/SKILL.md"))
    })
}

#[test]
fn native_skill_picker_resolves_locally_without_provider_or_load_observation() {
    let fixture = Fixture::new();
    let mut rows = paginated_base(&fixture);
    rows[2]["payload"]["item"]["content"] = json!([selected_skill(&fixture)]);
    fixture.write(&rows);
    let explicit = fixture.rank(&["--offline", "--no-persist"]);
    assert_eq!(explicit["decision"], "explicit", "{explicit}");
    assert_eq!(explicit["skills"].as_array().unwrap().len(), 1);
    assert_eq!(explicit["skills"][0]["invocation_name"], SKILL_TOOL);
    assert_eq!(explicit["skills"][0]["invocation_kind"], "agent");
    assert!(explicit["skills"][0]["fits"].is_null());
    assert_eq!(explicit["usage"]["http_attempts"], 0);
    assert_eq!(fixture.counts(), (0, 0, 0));

    rows.push(rows[2].clone());
    fixture.write(&rows);
    let duplicate = fixture.rank(&["--offline", "--no-persist", "--require-skill", SKILL_TOOL]);
    assert_eq!(duplicate["decision"], "explicit");
    assert_eq!(duplicate["skills"].as_array().unwrap().len(), 1);
    assert_eq!(duplicate["event_id"], explicit["event_id"]);

    fixture.observe(&[]);
    assert!(fixture.observations().is_empty(), "selection is not a load");
}

#[test]
fn native_skill_picker_does_not_fall_back_to_a_matching_name_or_another_file() {
    let fixture = Fixture::new();
    let valid = selected_skill(&fixture);
    for variant in ["foreign-path", "wrong-name", "mixed"] {
        let mut rows = paginated_base(&fixture);
        let mut selected = valid.clone();
        if variant == "wrong-name" {
            selected["name"] = json!("other-skill");
        } else {
            selected["path"] = json!(fixture.root.join("PRIVATE_UNAUTHORIZED/SKILL.md"));
        }
        rows[2]["payload"]["item"]["content"] = if variant == "mixed" {
            json!([valid.clone(), selected])
        } else {
            json!([selected])
        };
        fixture.write(&rows);
        let output = fixture.run(&[
            "rank",
            "--transcript",
            "rollout.jsonl",
            "--harness",
            "codex",
            "--roster",
            "codex-roster.json",
            "--offline",
            "--no-persist",
            "--json",
        ]);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(5), "{variant}: {value}");
        assert_eq!(value["decision"], "unavailable");
        assert_eq!(value["error"]["kind"], "explicit-resolution");
        assert!(value.get("skills").is_none());
        assert!(!value.to_string().contains("PRIVATE_UNAUTHORIZED"));
        assert_eq!(fixture.counts(), (0, 0, 0));
    }
}

#[test]
fn native_skill_picker_respects_manual_only_and_explicit_exclusions() {
    let fixture = Fixture::new();
    fs::write(
        fixture.workspace.join(format!("skills/{SKILL_TOOL}/SKILL.md")),
        format!("---\nname: {SKILL_TOOL}\ndescription: Review changes\ndisable-model-invocation: true\n---\nReview procedure.\n"),
    ).unwrap();
    let mut rows = paginated_base(&fixture);
    rows[2]["payload"]["item"]["content"] = json!([selected_skill(&fixture)]);
    fixture.write(&rows);
    let explicit = fixture.rank(&["--offline", "--no-persist"]);
    assert_eq!(explicit["decision"], "explicit");
    assert_eq!(explicit["skills"][0]["manual_only"], true);
    assert_eq!(explicit["skills"][0]["invocation_kind"], "manual-only");
    assert!(explicit["skills"][0]["path"].is_null());
    assert_eq!(explicit["usage"]["http_attempts"], 0);

    rows[2]["payload"]["item"]["content"] = json!([
        {"type":"text", "text":format!("Do not use skill {SKILL_TOOL}"), "text_elements":[]},
        selected_skill(&fixture)
    ]);
    fixture.write(&rows);
    let output = fixture.run(&[
        "rank",
        "--transcript",
        "rollout.jsonl",
        "--harness",
        "codex",
        "--roster",
        "codex-roster.json",
        "--offline",
        "--no-persist",
        "--json",
    ]);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(5), "{value}");
    assert_eq!(value["decision"], "unavailable");
    assert_eq!(value["error"]["kind"], "explicit-resolution");
    assert!(value.get("skills").is_none());
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn unresolved_native_selections_share_the_cli_reference_limit() {
    let fixture = Fixture::new();
    let mut rows = paginated_base(&fixture);
    rows[2]["payload"]["item"]["content"] = Value::Array(
        (0..32)
            .map(|index| {
                json!({
                    "type":"skill", "name":format!("missing-{index}"),
                    "path":fixture.root.join(format!("unlisted/{index}/SKILL.md"))
                })
            })
            .collect(),
    );
    fixture.write(&rows);
    let output = fixture.run(&[
        "rank",
        "--transcript",
        "rollout.jsonl",
        "--harness",
        "codex",
        "--roster",
        "codex-roster.json",
        "--require-skill",
        SKILL_TOOL,
        "--offline",
        "--no-persist",
        "--json",
    ]);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(2), "{value}");
    assert_eq!(value["error"]["kind"], "invalid-usage");
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn native_skill_picker_follows_the_continuation_anchor_but_not_a_new_task() {
    let fixture = Fixture::new();
    let mut rows = paginated_base(&fixture);
    rows[2]["payload"]["item"]["content"] = json!([
        {"type":"text", "text":PROMPT, "text_elements":[]}, selected_skill(&fixture)
    ]);
    rows.push(record(
        "event_msg",
        json!({
            "type":"task_started", "turn_id":"turn-2", "root_turn_id":"turn-2"
        }),
    ));
    rows.push(paginated_user("turn-2", "user-2", "continue"));
    fixture.write(&rows);
    let continuation = fixture.rank(&["--offline", "--no-persist"]);
    assert_eq!(continuation["decision"], "explicit", "{continuation}");
    assert_eq!(continuation["skills"][0]["invocation_name"], SKILL_TOOL);
    assert_eq!(continuation["usage"]["http_attempts"], 0);

    rows.push(record(
        "event_msg",
        json!({
            "type":"task_started", "turn_id":"turn-3", "root_turn_id":"turn-3"
        }),
    ));
    rows.push(paginated_user(
        "turn-3",
        "user-3",
        "Explain the release architecture.",
    ));
    fixture.write(&rows);
    let preview = fixture.preview(&[]);
    assert!(!preview["provider_request"].is_null(), "{preview}");
    assert_ne!(preview["local_decision"]["decision"], "explicit");
    assert_eq!(fixture.counts(), (0, 0, 0));
}

fn paginated_skill(turn: &str, status: &str, body: Option<&str>) -> Value {
    paginated_item(
        turn,
        json!({
            "type": "McpToolCall",
            "id": "load-1",
            "server": "skills",
            "tool": "rust_review",
            "arguments": {},
            "status": status,
            "result": body.map(|text| json!({
                "content": [{"type": "text", "text": text}],
                "isError": false
            }))
        }),
    )
}

#[test]
fn paginated_cli_preserves_canonical_request_assistant_evidence_and_native_capabilities() {
    let fixture = Fixture::new();
    let mut rows = paginated_base(&fixture);
    rows.push(paginated_item(
        "turn-1",
        json!({
            "type": "AgentMessage", "id": "assistant-1",
            "content": [{"type": "Text", "text": "PAGINATED_ASSISTANT_EVIDENCE"}]
        }),
    ));
    fixture.write(&rows);
    let preview = fixture.preview(&[]);
    let request = provider_request(&preview);
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    assert!(request.to_string().contains("PAGINATED_ASSISTANT_EVIDENCE"));
    assert!(!request.to_string().contains("CLAUDE_INVENTORY_PRIVATE"));

    let capability = fixture.ok(&["capabilities", "--json"]);
    let input = &capability["native_transcript_inputs"]["codex"];
    assert_eq!(input["source_contract"], "rollout-jsonl-4");
    assert_eq!(input["structured_skill_selections"]["implemented"], true);
    assert_eq!(
        input["structured_skill_selections"]["generic_mentions"],
        false
    );
    assert_eq!(
        input["structured_app_plugin_mentions"]["target_schemes"],
        json!(["app", "plugin"])
    );
    assert_eq!(input["history_modes"], json!(["legacy", "paginated"]));
    assert_eq!(input["hooks"], false);
    assert_eq!(input["installed_harness_qualified"], false);
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn app_and_plugin_picker_metadata_preserve_the_request_and_never_load_a_skill() {
    let fixture = Fixture::new();
    let mut rows = paginated_base(&fixture);
    rows[2]["payload"]["item"]["content"] = json!([
        {"type":"mention","name":format!("use skill {SKILL_TOOL}"),"path":"app://private_connector_id"},
        {"type":"text","text":PROMPT},
        {"type":"mention","name":SKILL_TOOL,"path":"plugin://private_plugin@local"}
    ]);
    fixture.write(&rows);
    let request = provider_request(&fixture.preview(&[]));
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    assert!(!request.to_string().contains("private_connector_id"));
    assert!(!request.to_string().contains("private_plugin"));
    assert!(fixture.parsed().skill_selections.is_empty());
    fixture.observe(&[]);
    assert!(fixture.observations().is_empty());

    // Earlier picker metadata does not block a later, genuine skill selection.
    rows.push(record(
        "event_msg",
        json!({"type":"task_started","turn_id":"turn-2"}),
    ));
    let mut user = paginated_user("turn-2", "user-2", "");
    user["payload"]["item"]["content"] = json!([
        {"type":"mention","name":"unrelated","path":"plugin://x@local"},
        selected_skill(&fixture)
    ]);
    rows.push(user);
    fixture.write(&rows);
    let explicit = fixture.rank(&["--offline", "--no-persist"]);
    assert_eq!(explicit["decision"], "explicit");
    assert_eq!(explicit["skills"][0]["invocation_name"], SKILL_TOOL);
    assert_eq!(explicit["usage"]["http_attempts"], 0);
}

#[test]
fn paginated_native_mcp_snapshot_upgrades_one_observation_and_survives_replay() {
    let fixture = Fixture::new();
    let mut rows = paginated_base(&fixture);
    rows.push(paginated_skill("turn-1", "inProgress", None));
    fixture.write(&rows);
    fixture.observe(&[]);
    let attempted = fixture.observations();
    assert_eq!(attempted.len(), 1);
    assert_eq!(attempted[0].2, "attempted");

    rows.push(paginated_skill(
        "turn-1",
        "completed",
        Some(&fixture.skill_text),
    ));
    fixture.write(&rows);
    fixture.observe(&[]);
    let loaded = fixture.observations();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].0, attempted[0].0);
    assert_eq!(loaded[0].1, attempted[0].1);
    assert_eq!(loaded[0].2, "loaded");
    let attribution: Option<String> = fixture
        .connection()
        .query_row("SELECT attributed_event_id FROM observations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(
        attribution.is_none(),
        "combined completion is not an invocation clock"
    );

    let before_duplicate = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);

    rows.push(rows.last().unwrap().clone());
    fixture.write(&rows);
    fixture.observe(&[]);
    assert_eq!(fixture.observations(), loaded);
    let after_duplicate = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    assert_eq!(before_duplicate["event_id"], after_duplicate["event_id"]);
    assert_eq!(fixture.counts(), (1, 1, 1));

    let preview = fixture.preview(&[]);
    assert_ne!(
        preview["local_decision"]["reason"], "already-loaded",
        "{preview}"
    );
    assert!(
        !preview["provider_request"].is_null(),
        "canonical UI output cannot prove the full reference reached model context"
    );
}

#[test]
fn reverted_paginated_cli_ranks_retained_work_and_isolates_discarded_loads() {
    const THREAD: &str = "0195fb18-52b3-7000-8000-000000000001";
    const REPLACEMENT: &str = "0195fb18-52b3-7000-8000-000000000002";
    const ABANDONED: &str = "DISCARDED_REQUEST_CANARY";

    let fixture = Fixture::new();
    let base = format!("rollout-2026-01-01T00-00-00-{THREAD}.jsonl");
    let leaf = format!("rollout-2026-01-01T00-01-00-{THREAD}_{REPLACEMENT}.jsonl");
    let encode = |rows: &[Value], start: u64| {
        let mut text = String::new();
        for (index, row) in rows.iter().enumerate() {
            let mut row = row.clone();
            row["ordinal"] = json!(start + index as u64);
            if row["type"] == "session_meta" {
                row["payload"]["id"] = json!(THREAD);
                row["payload"]["session_id"] = json!(THREAD);
            }
            if row["payload"].get("thread_id").is_some() {
                row["payload"]["thread_id"] = json!(THREAD);
            }
            text.push_str(&row.to_string());
            text.push('\n');
        }
        text
    };
    let retained = paginated_base(&fixture);
    let prefix = encode(&retained, 0);
    let end = retained.len() as u64;
    let load = paginated_skill("turn-1", "completed", Some(&fixture.skill_text));
    let suffix = encode(&[
        load.clone(),
        record("event_msg", json!({"type":"task_started","turn_id":"turn-2","root_turn_id":"turn-2"})),
        paginated_user("turn-2", "abandoned-user", ABANDONED),
    ], end);
    fs::write(fixture.workspace.join(&base), format!("{prefix}{suffix}")).unwrap();
    let mut header = retained[0].clone();
    header["payload"]["history_base"] = json!({
        "thread_id": THREAD,
        "end_byte_offset": prefix.len(),
        "end_ordinal_exclusive": end,
    });
    let leaf_path = fixture.workspace.join(&leaf);
    fs::write(&leaf_path, encode(&[header.clone()], end)).unwrap();
    let args = |command, path: &str| {
        [command, "--transcript", path, "--harness", "codex", "--roster", "codex-roster.json", "--json"]
            .map(str::to_owned)
    };
    let base_observe = args("observe", &base);
    fixture.ok(&base_observe.each_ref().map(String::as_str));
    let abandoned_observations = fixture.observations();
    assert_eq!(abandoned_observations.len(), 1);
    assert_eq!(abandoned_observations[0].2, "loaded");

    let rank = args("rank", &leaf);
    let mut preview_args = rank.each_ref().map(String::as_str).to_vec();
    preview_args.extend(["--history-base", &base, "--dry-run", "--no-persist"]);
    let preview = fixture.ok(&preview_args);
    let request = provider_request(&preview);
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    assert!(!request.to_string().contains(ABANDONED));

    let observe = args("observe", &leaf);
    let mut observe_args = observe.each_ref().map(String::as_str).to_vec();
    let before_refusal = fixture.counts();
    assert!(!fixture.run(&observe_args).status.success());
    observe_args.extend(["--history-base", &base, "--history-base", &base]);
    assert!(!fixture.run(&observe_args).status.success());
    assert_eq!(fixture.counts(), before_refusal);
    observe_args.truncate(observe_args.len() - 2);
    fixture.ok(&observe_args);
    assert_eq!(fixture.observations(), abandoned_observations);

    // A fresh invocation on the replacement branch must get its own receipt,
    // even if the tool and item ID match a receipt from the abandoned suffix.
    fs::write(&leaf_path, encode(&[header, load], end)).unwrap();
    fixture.ok(&observe_args);
    let both = fixture.observations();
    assert_eq!(both.len(), 2);
    assert_ne!(both[0].3, both[1].3);
    assert!(both.iter().all(|row| row.2 == "loaded"));
    fixture.ok(&observe_args);
    assert_eq!(fixture.observations(), both);
}

#[test]
fn paginated_late_completion_keeps_the_newer_actual_user_request() {
    let fixture = Fixture::new();
    let mut rows = paginated_base(&fixture);
    rows.push(paginated_skill("turn-1", "inProgress", None));
    rows.push(record(
        "event_msg",
        json!({
            "type": "task_started", "turn_id": "turn-2", "root_turn_id": "turn-2"
        }),
    ));
    let newer = "Review the build configuration and identify the next test.";
    rows.push(paginated_user("turn-2", "user-2", newer));
    fixture.write(&rows);
    let before = fixture.parsed();
    let first = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);

    rows.push(paginated_skill(
        "turn-1",
        "completed",
        Some(&fixture.skill_text),
    ));
    fixture.write(&rows);
    let after = fixture.parsed();
    assert_eq!(after.context.current_request.text.as_str(), newer);
    assert_eq!(
        after.context.current_request,
        before.context.current_request
    );
    let second = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    assert_ne!(
        first["event_id"], second["event_id"],
        "changed evidence invalidates the prior outcome"
    );
    fixture.observe(&[]);
    assert_eq!(fixture.observations()[0].2, "loaded");
}

#[test]
fn paginated_foreign_thread_conflicting_item_and_external_history_cannot_persist() {
    let fixture = Fixture::new();
    let valid = paginated_base(&fixture);
    fixture.write(&valid);
    assert_eq!(
        provider_request(&fixture.preview(&[]))["state"]["latest_user_request"],
        PROMPT
    );
    for case in [
        "foreign-thread",
        "foreign-turn",
        "changed-user",
        "external-history",
        "rollback",
    ] {
        let mut rows = valid.clone();
        match case {
            "foreign-thread" => {
                rows[2]["payload"]["thread_id"] = json!("another-session");
            }
            "foreign-turn" => {
                rows[2]["payload"]["turn_id"] = json!("unseen-turn");
            }
            "changed-user" => {
                rows.push(paginated_user(
                    "turn-1",
                    "user-1",
                    "A changed instruction under a reused item ID.",
                ));
            }
            "external-history" => {
                rows[0]["payload"]["history_base"] = json!({
                    "thread_id": "external", "end_byte_offset": 100
                });
            }
            "rollback" => {
                rows.push(record(
                    "event_msg",
                    json!({
                        "type": "thread_rolled_back", "num_turns": 1
                    }),
                ));
            }
            _ => unreachable!(),
        }
        fixture.write(&rows);
        for command in ["rank", "observe"] {
            let output = fixture.run(&[
                command,
                "--transcript",
                "rollout.jsonl",
                "--harness",
                "codex",
                "--roster",
                "codex-roster.json",
                "--json",
            ]);
            assert!(!output.status.success(), "{command} accepted {case}");
            let error: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                error["decision"], "unavailable",
                "{command} / {case}: {error}"
            );
            assert!(
                error["error"]["kind"].is_string(),
                "{command} / {case}: {error}"
            );
            assert_eq!(fixture.counts(), (0, 0, 0));
        }
    }
}

fn at_source_time(mut row: Value, milliseconds: u64) -> Value {
    let date = time::OffsetDateTime::from_unix_timestamp((milliseconds / 1_000) as i64).unwrap();
    row["timestamp"] = json!(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second(),
        milliseconds % 1_000
    ));
    row
}

fn legacy_timed_adoption_journey(scenario: &str) {
    let fixture = Fixture::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut rows: Vec<_> = fixture
        .base()
        .into_iter()
        .enumerate()
        .map(|(index, row)| at_source_time(row, now - 5_000 + index as u64))
        .collect();
    fixture.write(&rows);
    let ranking = fixture.rank(&["--offline", "--require-skill", SKILL_TOOL]);
    let ranking_id = ranking["event_id"].as_str().unwrap();
    // The real CLI created the scoped event and returned candidate. Seed the
    // fixture's historical emission boundary, without making a live hook claim.
    assert_eq!(
        fixture.connection().execute(
            "UPDATE ranking_events SET created_at_unix_ms=?1, exposure_state='emitted' WHERE event_id=?2",
            rusqlite::params![(now - 3_000) as i64, ranking_id],
        ).unwrap(),
        1
    );

    if scenario == "new-task" {
        rows.push(at_source_time(
            record(
                "event_msg",
                json!({"type":"task_started", "turn_id":"turn-2"}),
            ),
            now - 2_500,
        ));
    }
    let pair = fixture.skill_call("timed-load");
    rows.push(at_source_time(pair[0].clone(), now - 2_000));
    if scenario != "late-receipt" {
        rows.push(at_source_time(receipt("timed-load", false), now - 1_500));
    }
    rows.push(at_source_time(pair[1].clone(), now - 1_000));
    fixture.write(&rows);
    fixture.observe(&[]);
    let (observation_id, state, attribution): (String, String, Option<String>) = fixture
        .connection()
        .query_row(
            "SELECT observation_id, evidence_state, attributed_event_id FROM observations",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        if scenario == "late-receipt" {
            "attempted"
        } else {
            "loaded"
        }
    );
    assert_eq!(
        attribution.as_deref(),
        (scenario != "new-task").then_some(ranking_id),
        "{scenario}"
    );

    if scenario == "late-receipt" {
        rows.push(at_source_time(
            user("Review a different task now."),
            now - 750,
        ));
        rows.push(at_source_time(receipt("timed-load", false), now - 500));
        fixture.write(&rows);
        fixture.observe(&[]);
        let (same_id, state, attribution): (String, String, Option<String>) = fixture
            .connection()
            .query_row(
                "SELECT observation_id, evidence_state, attributed_event_id FROM observations",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(same_id, observation_id);
        assert_eq!(state, "loaded");
        assert!(
            attribution.is_none(),
            "late confirmation must clear provisional credit"
        );
        fixture.observe(&[]);
    }
    assert_eq!(fixture.observations().len(), 1);
}

#[test]
fn legacy_codex_adoption_requires_an_emission_inside_its_native_task_boundary() {
    legacy_timed_adoption_journey("ordered-receipt");
    legacy_timed_adoption_journey("new-task");
}

#[test]
fn legacy_codex_late_receipt_upgrades_the_load_without_crediting_the_old_prompt() {
    legacy_timed_adoption_journey("late-receipt");
}
