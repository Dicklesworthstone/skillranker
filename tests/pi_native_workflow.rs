#![cfg(unix)]

//! Real CLI journeys: configured roster export/import, native branch previews,
//! isolated persistence, repeated observation, and lifecycle-aware ranking.

use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const STAMP: &str = "2026-01-01T00:00:00Z";

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    skill_text: String,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sr-pi-workflow-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .unwrap();
        let root = fs::canonicalize(root).unwrap();
        for directory in [
            "workspace/.sr",
            "workspace/skills/rust-review",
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
        let workspace = root.join("workspace");
        fs::write(
            workspace.join(".sr/config.toml"),
            "[roster]\nroots = ['skills']\n",
        )
        .unwrap();
        let skill_text = "---\nname: rust-review\ndescription: Review Rust changes for defects and missing tests\n---\nInspect ownership and error paths.\n".to_owned();
        fs::write(workspace.join("skills/rust-review/SKILL.md"), &skill_text).unwrap();
        fs::write(workspace.join(".claude/skills/claude-only/SKILL.md"), "---\nname: claude-only\ndescription: CLAUDE_INVENTORY_PRIVATE\n---\nClaude-only procedure.\n").unwrap();
        let fixture = Self {
            root,
            workspace,
            skill_text,
        };
        fixture.ok(&["ledger", "init", "--json"]);
        fixture.export_manifest();
        fixture
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("SR_TIMEOUT_MS", "20000")
            .current_dir(&self.workspace)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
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

    fn connection(&self) -> Connection {
        Connection::open(self.root.join("data/sr/ledger.sqlite3")).unwrap()
    }

    fn counts(&self) -> (u64, u64, u64) {
        self.connection().query_row(
            "SELECT (SELECT count(*) FROM ranking_events), (SELECT count(*) FROM observations), (SELECT count(*) FROM session_cursors)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap()
    }

    fn export_manifest(&self) {
        // This is the documented setup path. No internal source digest or
        // opaque skill ID must be calculated by the user.
        self.ok(&["roster", "--snapshot", "configured-roster.json", "--json"]);
        let snapshot: Value = serde_json::from_slice(
            &fs::read(self.workspace.join("configured-roster.json")).unwrap(),
        )
        .unwrap();
        let skills: Vec<_> = snapshot["records"].as_array().unwrap().iter()
            .filter(|record| record["source"].as_str().unwrap().starts_with("configured."))
            .map(|record| json!({"source":record["source"], "path":format!("{}/SKILL.md", record["invocation_name"].as_str().unwrap())}))
            .collect();
        assert_eq!(skills.len(), 1);
        fs::write(self.workspace.join("pi-roster.json"), json!({"schema":"sr.roster.v1","harness":"pi_agent_rust","mode":"authorized_files","skills":skills}).to_string()).unwrap();
    }

    fn transcript(&self, leaf: Option<&str>, rows: &[Value]) {
        let mut header = json!({"type":"session","version":3,"id":"same-session","cwd":self.workspace,"timestamp":STAMP});
        if let Some(leaf) = leaf {
            header["leafId"] = json!(leaf);
        }
        let mut lines = header.to_string() + "\n";
        for row in rows {
            lines.push_str(&row.to_string());
            lines.push('\n');
        }
        fs::write(self.workspace.join("session.jsonl"), lines).unwrap();
    }

    fn rank(&self, more: &[&str]) -> Value {
        let mut arguments = vec![
            "rank",
            "--transcript",
            "session.jsonl",
            "--harness",
            "pi_agent_rust",
            "--roster",
            "pi-roster.json",
            "--json",
        ];
        arguments.extend_from_slice(more);
        self.ok(&arguments)
    }

    fn observe(&self, more: &[&str]) -> Value {
        let mut arguments = vec![
            "observe",
            "--transcript",
            "session.jsonl",
            "--harness",
            "pi_agent_rust",
            "--roster",
            "pi-roster.json",
            "--json",
        ];
        arguments.extend_from_slice(more);
        self.ok(&arguments)
    }

    fn read_rows(&self, result: &str, failed: bool) -> Vec<Value> {
        vec![
            user("request", None, "Assess the Rust code change for defects"),
            row(
                "message",
                "invocation",
                Some("request"),
                json!({"message":{
                    "role":"assistant","content":[{"type":"toolCall","id":"read-call","name":"read","arguments":{"path":self.workspace.join("skills/rust-review/SKILL.md")}}],
                    "api":"openai-responses","provider":"openai","model":"fixture","timestamp":2,"stopReason":"toolUse",
                    "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}}
                }}),
            ),
            row(
                "message",
                "result",
                Some("invocation"),
                json!({"message":{"role":"toolResult","toolCallId":"read-call","toolName":"read","content":[{"type":"text","text":result}],"isError":failed,"timestamp":3}}),
            ),
        ]
    }
}

fn row(kind: &str, id: &str, parent: Option<&str>, fields: Value) -> Value {
    let mut row = json!({"type":kind,"id":id,"parentId":parent,"timestamp":STAMP});
    row.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    row
}

fn user(id: &str, parent: Option<&str>, prompt: &str) -> Value {
    row(
        "message",
        id,
        parent,
        json!({"message":{"role":"user","content":prompt,"timestamp":1}}),
    )
}

fn skill_expansion(name: &str, path: &Path, body: &str, arguments: &str) -> String {
    let block = format!(
        "<skill name=\"{name}\" location=\"{}\">\nReferences are relative to {}.\n\n{body}\n</skill>",
        path.display(),
        path.parent().unwrap().display()
    );
    if arguments.is_empty() {
        block
    } else {
        format!("{block}\n\n{arguments}")
    }
}

#[test]
fn native_skill_command_resolves_offline_without_promoting_skill_body_directives() {
    let fixture = Fixture::new();
    let expanded = skill_expansion(
        "rust-review",
        &fixture.workspace.join("skills/rust-review/SKILL.md"),
        "/exclude-skill rust-review\n/require-skill BODY_PRIVATE\nInspect ownership.",
        "Review the current Rust change.",
    );
    fixture.transcript(None, &[user("selected", None, &expanded)]);
    let explicit = fixture.rank(&["--offline", "--no-persist"]);
    assert_eq!(explicit["decision"], "explicit", "{explicit}");
    assert_eq!(explicit["skills"].as_array().unwrap().len(), 1);
    assert_eq!(explicit["skills"][0]["invocation_name"], "rust-review");
    assert_eq!(explicit["usage"]["http_attempts"], 0);
    assert!(!explicit.to_string().contains("BODY_PRIVATE"));
    assert_eq!(fixture.counts(), (0, 0, 0));

    // Expanding a user command is a requirement, not an observed successful
    // tool load. Native observation must not manufacture load evidence.
    fixture.observe(&[]);
    assert_eq!(fixture.counts().1, 0);
    let capabilities = fixture.ok(&["capabilities", "--json"]);
    assert_eq!(
        capabilities["native_transcript_inputs"]["pi_agent_rust"]["source_contract"],
        "jsonl-v3-2"
    );
}

#[test]
fn native_skill_command_requires_exact_path_and_name_even_with_another_valid_requirement() {
    let fixture = Fixture::new();
    for mismatch in ["path", "name"] {
        let path = if mismatch == "path" {
            fixture
                .root
                .join("PRIVATE_UNAUTHORIZED/rust-review/SKILL.md")
        } else {
            fixture.workspace.join("skills/rust-review/SKILL.md")
        };
        let name = if mismatch == "name" {
            "other-review"
        } else {
            "rust-review"
        };
        let expanded = skill_expansion(name, &path, "Body.", "Review changes");
        fixture.transcript(None, &[user("selected", None, &expanded)]);
        let output = fixture.run(&[
            "rank",
            "--transcript",
            "session.jsonl",
            "--harness",
            "pi_agent_rust",
            "--roster",
            "pi-roster.json",
            "--require-skill",
            "rust-review",
            "--offline",
            "--no-persist",
            "--json",
        ]);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(5), "{mismatch}: {value}");
        assert_eq!(value["error"]["kind"], "explicit-resolution");
        assert_eq!(value["decision"], "unavailable");
        assert!(value.get("skills").is_none());
        assert!(!value.to_string().contains("PRIVATE_UNAUTHORIZED"));
        assert_eq!(fixture.counts(), (0, 0, 0));
    }
}

#[test]
fn native_skill_command_preserves_manual_restrictions_and_authored_exclusions() {
    let fixture = Fixture::new();
    let path = fixture.workspace.join("skills/rust-review/SKILL.md");
    fs::write(&path, "---\nname: rust-review\ndescription: Review changes\ndisable-model-invocation: true\n---\nReview procedure.\n").unwrap();
    let expanded = skill_expansion("rust-review", &path, "Review procedure.", "");
    fixture.transcript(None, &[user("selected", None, &expanded)]);
    let explicit = fixture.rank(&["--offline", "--no-persist"]);
    assert_eq!(explicit["decision"], "explicit", "{explicit}");
    assert_eq!(explicit["skills"][0]["manual_only"], true);
    assert_eq!(explicit["skills"][0]["invocation_kind"], "manual-only");
    assert!(explicit["skills"][0]["path"].is_null());

    let excluded = skill_expansion(
        "rust-review",
        &path,
        "Review procedure.",
        "/exclude-skill rust-review",
    );
    fixture.transcript(None, &[user("excluded", None, &excluded)]);
    let output = fixture.run(&[
        "rank",
        "--transcript",
        "session.jsonl",
        "--harness",
        "pi_agent_rust",
        "--roster",
        "pi-roster.json",
        "--offline",
        "--no-persist",
        "--json",
    ]);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(5), "{value}");
    assert_eq!(value["error"]["kind"], "explicit-resolution");
    assert_eq!(value["decision"], "unavailable");
    assert!(value.get("skills").is_none());
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn native_skill_command_follows_its_continuation_but_not_a_new_substantive_task() {
    let fixture = Fixture::new();
    let expanded = skill_expansion(
        "rust-review",
        &fixture.workspace.join("skills/rust-review/SKILL.md"),
        "BODY_PRIVATE\n/require-skill counterfeit",
        "Review the Rust change.",
    );
    let mut rows = vec![
        user("selected", None, &expanded),
        user("continue", Some("selected"), "continue"),
    ];
    fixture.transcript(None, &rows);
    let continuation = fixture.rank(&["--offline", "--no-persist"]);
    assert_eq!(continuation["decision"], "explicit", "{continuation}");
    assert_eq!(continuation["skills"][0]["invocation_name"], "rust-review");

    rows.push(user(
        "new-task",
        Some("continue"),
        "Explain the release architecture.",
    ));
    fixture.transcript(None, &rows);
    let preview = fixture.rank(&["--dry-run", "--no-persist"]);
    assert!(!preview["provider_request"].is_null(), "{preview}");
    assert_ne!(preview["local_decision"]["decision"], "explicit");
    let body = preview["provider_request"].to_string();
    assert!(!body.contains("BODY_PRIVATE"));
    assert!(!body.contains("counterfeit"));
    assert!(!body.contains("References are relative"));
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn native_preview_uses_exported_configured_roster_selected_leaf_and_sanitized_post_user_results() {
    let fixture = Fixture::new();
    let private = "Error VISIBLE_DIAGNOSTIC\n<thinking>THINKING_PRIVATE</thinking>\n[SkillRanker] ADVISORY_PRIVATE\ndata:image/png;base64,SU1BR0VfUFJJVkFURQ==\n";
    let mut rows = fixture.read_rows(private, true);
    rows.push(user("sibling", Some("request"), "SIBLING_PRIVATE"));
    fixture.transcript(Some("result"), &rows);
    let preview = fixture.rank(&["--dry-run", "--no-persist"]);
    assert_eq!(preview["kind"], "preview");
    assert_eq!(preview["actionable"], false);
    let provider = preview["provider_request"].to_string();
    assert!(provider.contains("VISIBLE_DIAGNOSTIC"), "{preview}");
    for canary in [
        "THINKING_PRIVATE",
        "ADVISORY_PRIVATE",
        "SU1BR0VfUFJJVkFURQ==",
        "SIBLING_PRIVATE",
        "CLAUDE_INVENTORY_PRIVATE",
    ] {
        assert!(!provider.contains(canary), "leaked {canary}");
    }
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn native_rank_and_observe_share_isolated_identity_and_idempotent_complete_snapshot_replay() {
    let fixture = Fixture::new();
    fixture.transcript(
        None,
        &[user(
            "request",
            None,
            "Assess the Rust code change for defects",
        )],
    );
    let before = fixture.rank(&["--offline", "--require-skill", "rust-review"]);
    assert_eq!(before["decision"], "explicit");
    assert_eq!(before["harness"], "pi_agent_rust");
    assert!(
        before["event_id"]
            .as_str()
            .unwrap()
            .starts_with("native-pi-event-")
    );

    // A later tool result changes the ranked state despite retaining the same
    // current native user event, branch, and context epoch.
    let rows = fixture.read_rows(&fixture.skill_text, false);
    fixture.transcript(None, &rows);
    let after = fixture.rank(&["--offline", "--require-skill", "rust-review"]);
    assert_ne!(before["event_id"], after["event_id"]);
    let retry = fixture.rank(&["--offline", "--require-skill", "rust-review"]);
    assert_eq!(retry["event_id"], after["event_id"]);
    let first = fixture.observe(&[]);
    assert_eq!(first["cursor_generation"], 1);
    assert!(
        first["session_id"]
            .as_str()
            .unwrap()
            .starts_with("native-pi-session-")
    );
    let branch = first["agent_branch"].as_str().unwrap();
    let second = fixture.observe(&["--branch", branch]);
    assert_eq!(second["cursor_generation"], 2);
    assert_eq!(fixture.counts(), (2, 1, 1));
    let connection = fixture.connection();
    let (rank_session, observation_session, state, key, attributed): (String, String, String, String, Option<String>) = connection.query_row(
        "SELECT r.session_id, o.session_id, o.evidence_state, o.source_event_key, o.attributed_event_id FROM ranking_events r CROSS JOIN observations o LIMIT 1", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).unwrap();
    assert_eq!(rank_session, observation_session);
    assert_eq!(state, "loaded");
    assert!(key.starts_with("native:pi-v1:"));
    assert!(key.contains("pi_agent_rust"));
    assert!(key.contains("jsonl-v3-2"));
    // Native call time predates every emitted ranking in this fixture.
    assert!(attributed.is_none());

    let conflicting = fixture.run(&[
        "observe",
        "--transcript",
        "session.jsonl",
        "--harness",
        "pi_agent_rust",
        "--roster",
        "pi-roster.json",
        "--branch",
        "main",
        "--json",
    ]);
    assert_eq!(conflicting.status.code(), Some(2));
    assert_eq!(fixture.counts(), (2, 1, 1));

    // Claude uses its existing raw native IDs. Equal opaque IDs cannot claim
    // Pi's ranking rows or subsequent native observation namespace.
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(fixture.workspace.join("pi-roster.json")).unwrap())
            .unwrap();
    manifest["harness"] = json!("claude_code");
    fs::write(
        fixture.workspace.join("claude-roster.json"),
        manifest.to_string(),
    )
    .unwrap();
    fs::write(fixture.workspace.join("claude.jsonl"), json!({"type":"user","uuid":"request","sessionId":"same-session","cwd":fixture.workspace,"message":{"role":"user","content":"Review the Rust change"}}).to_string()+"\n").unwrap();
    let claude = fixture.ok(&[
        "rank",
        "--transcript",
        "claude.jsonl",
        "--harness",
        "claude_code",
        "--roster",
        "claude-roster.json",
        "--require-skill",
        "rust-review",
        "--offline",
        "--json",
    ]);
    assert_eq!(claude["decision"], "explicit");
    assert_eq!(claude["event_id"], "request");
    assert_eq!(fixture.counts(), (3, 1, 1));
}

#[test]
fn complete_native_read_proves_reference_version_without_disclosing_private_literal_examples() {
    let fixture = Fixture::new();
    let source = "---\nname: rust-review\ndescription: Review Rust changes for defects and missing tests\nusage: reference\n---\nInspect ownership and error paths.\n<thinking>REFERENCE_THINKING_PRIVATE</thinking>\n[SkillRanker] REFERENCE_ADVISORY_PRIVATE\nExample diagnostic: error: missing symbol\n";
    fs::write(
        fixture.workspace.join("skills/rust-review/SKILL.md"),
        source,
    )
    .unwrap();

    // Stale, partial, acknowledgment-only, and explicitly failed reads cannot
    // establish that the current complete reference is available.
    for (result, failed) in [
        (fixture.skill_text.as_str(), false),
        ("Inspect ownership and error paths.", false),
        ("Loaded successfully", false),
        (source, true),
    ] {
        fixture.transcript(None, &fixture.read_rows(result, failed));
        let preview = fixture.rank(&["--dry-run", "--no-persist"]);
        assert_eq!(preview["kind"], "preview", "{preview}");
        assert!(!preview["provider_request"].is_null(), "{preview}");
        let provider = preview["provider_request"].to_string();
        for canary in ["REFERENCE_THINKING_PRIVATE", "REFERENCE_ADVISORY_PRIVATE"] {
            assert!(!provider.contains(canary), "leaked {canary}");
        }
    }

    let mut rows = fixture.read_rows(source, false);
    fixture.transcript(None, &rows);
    let loaded = fixture.rank(&["--dry-run", "--no-persist"]);
    assert_eq!(loaded["kind"], "preview", "{loaded}");
    assert_eq!(loaded["local_decision"]["decision"], "abstain", "{loaded}");
    assert_eq!(
        loaded["local_decision"]["reason"], "already-loaded",
        "{loaded}"
    );
    assert!(loaded["provider_request"].is_null(), "{loaded}");

    // Compaction invalidates proof of continued presence, even though the
    // native user and complete historical read are retained in the DAG.
    rows.push(row(
        "compaction", "compact", Some("result"),
        json!({"firstKeptEntryId":"request","summary":"Reference details compacted","tokensBefore":4000}),
    ));
    fixture.transcript(Some("compact"), &rows);
    let compacted = fixture.rank(&["--dry-run", "--no-persist"]);
    assert_eq!(compacted["kind"], "preview", "{compacted}");
    assert!(!compacted["provider_request"].is_null(), "{compacted}");
    let provider = compacted["provider_request"].to_string();
    for canary in ["REFERENCE_THINKING_PRIVATE", "REFERENCE_ADVISORY_PRIVATE"] {
        assert!(!provider.contains(canary), "leaked {canary}");
    }
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn later_compaction_rebinds_epoch_and_provider_history_without_inventing_a_new_user() {
    let fixture = Fixture::new();
    let request = user("request", None, "Assess the Rust code change for defects");
    fixture.transcript(None, std::slice::from_ref(&request));
    let before = fixture.rank(&["--offline", "--require-skill", "rust-review"]);
    let compaction = row(
        "compaction",
        "compact",
        Some("request"),
        json!({"firstKeptEntryId":"request","summary":"COMPACTION_CURRENT_SUMMARY","tokensBefore":4000}),
    );
    fixture.transcript(Some("compact"), &[request, compaction]);
    let preview = fixture.rank(&["--dry-run", "--no-persist"]);
    assert!(
        preview["provider_request"]
            .to_string()
            .contains("COMPACTION_CURRENT_SUMMARY")
    );
    let after = fixture.rank(&["--offline", "--require-skill", "rust-review"]);
    assert_ne!(before["event_id"], after["event_id"]);
    let parsed = skillranker::context::pi::parse_pi_transcript(
        &fs::read(fixture.workspace.join("session.jsonl")).unwrap(),
        &fixture.workspace,
        skillranker::context::CursorKind::Ranking,
    )
    .unwrap();
    assert_eq!(
        parsed
            .context
            .current_request
            .event_id
            .as_ref()
            .unwrap()
            .as_str(),
        "request"
    );
    assert_eq!(
        parsed.context.context_epoch.as_ref().unwrap().as_str(),
        "epoch-1"
    );
    assert_eq!(fixture.counts(), (2, 0, 0));
}

#[test]
fn incomplete_or_unbound_pi_inputs_cannot_write_rankings_observations_or_watermarks() {
    let fixture = Fixture::new();
    fixture.transcript(None, &[user("request", None, "Review the Rust change")]);
    let valid = fs::read(fixture.workspace.join("session.jsonl")).unwrap();
    let mut partial = valid.clone();
    partial.extend_from_slice(b"{\"type\":\"message\"");
    fs::write(fixture.workspace.join("session.jsonl"), partial).unwrap();
    for command in ["rank", "observe"] {
        let output = fixture.run(&[
            command,
            "--transcript",
            "session.jsonl",
            "--harness",
            "pi_agent_rust",
            "--roster",
            "pi-roster.json",
            "--json",
        ]);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(fixture.counts(), (0, 0, 0));
    }
    fs::write(fixture.workspace.join("session.jsonl"), valid).unwrap();
    for command in ["rank", "observe"] {
        let output = fixture.run(&[
            command,
            "--transcript",
            "session.jsonl",
            "--harness",
            "pi_agent_rust",
            "--json",
        ]);
        assert_eq!(output.status.code(), Some(5));
    }
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(fixture.workspace.join("pi-roster.json")).unwrap())
            .unwrap();
    manifest["harness"] = json!("claude_code");
    fs::write(
        fixture.workspace.join("pi-roster.json"),
        manifest.to_string(),
    )
    .unwrap();
    assert!(
        !fixture
            .run(&[
                "rank",
                "--transcript",
                "session.jsonl",
                "--harness",
                "pi_agent_rust",
                "--roster",
                "pi-roster.json",
                "--dry-run",
                "--json"
            ])
            .status
            .success()
    );
    manifest["harness"] = json!("pi_agent_rust");
    manifest["skills"][0]["source"] = json!("claude_code.project");
    manifest["skills"][0]["path"] = json!("claude-only/SKILL.md");
    fs::write(
        fixture.workspace.join("pi-roster.json"),
        manifest.to_string(),
    )
    .unwrap();
    assert!(
        !fixture
            .run(&[
                "observe",
                "--transcript",
                "session.jsonl",
                "--harness",
                "pi_agent_rust",
                "--roster",
                "pi-roster.json",
                "--json"
            ])
            .status
            .success()
    );
    assert_eq!(fixture.counts(), (0, 0, 0));
}

#[test]
fn capabilities_distinguish_manual_pi_input_from_installed_harness_qualification() {
    let capabilities = skillranker::capabilities::registry();
    let pi = &capabilities["native_transcript_inputs"]["pi_agent_rust"];
    assert_eq!(pi["implemented"], true);
    assert_eq!(pi["hooks"], false);
    assert_eq!(pi["discovery"], false);
    assert_eq!(pi["installed_harness_qualified"], false);
    assert!(
        pi["requires"]
            .as_array()
            .unwrap()
            .contains(&json!("explicit-roster"))
    );
    assert_eq!(
        capabilities["schemas"]["description_overlay"],
        skillranker::experiments::DESCRIPTION_OVERLAY_SCHEMA
    );
    assert_eq!(
        capabilities["schemas"]["monitor"],
        skillranker::learning::BOUND_MONITOR_SCHEMA
    );
    assert_eq!(
        capabilities["evaluation"]["description_overlay"]["fresh_requests"],
        true
    );
    assert_eq!(
        capabilities["evaluation"]["description_overlay"]["default_enabled"],
        false
    );
}

#[test]
fn normalized_pi_keeps_imported_provenance_and_configured_root_compatibility() {
    let fixture = Fixture::new();
    fixture.transcript(None, &fixture.read_rows(&fixture.skill_text, false));
    let mut context = skillranker::context::pi::parse_pi_transcript(
        &fs::read(fixture.workspace.join("session.jsonl")).unwrap(),
        &fixture.workspace,
        skillranker::context::CursorKind::Ranking,
    )
    .unwrap()
    .context;
    context.producer_id =
        Some(skillranker::identity::ProducerId::new("external-normalizer").unwrap());
    fs::write(
        fixture.workspace.join("import.json"),
        serde_json::to_vec(&context).unwrap(),
    )
    .unwrap();
    let preview = fixture.ok(&[
        "rank",
        "--context",
        "import.json",
        "--dry-run",
        "--no-persist",
        "--json",
    ]);
    assert_eq!(preview["kind"], "preview");
    let observed = fixture.ok(&[
        "observe",
        "--context",
        "import.json",
        "--roster",
        "pi-roster.json",
        "--json",
    ]);
    assert_eq!(observed["session_id"], "same-session");
    let key: String = fixture
        .connection()
        .query_row("SELECT source_event_key FROM observations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(key.starts_with("normalized-v3:"));
    assert!(!key.starts_with("native:"));
    assert!(key.contains("external-normalizer"));
    assert_eq!(fixture.counts(), (0, 1, 1));
}
