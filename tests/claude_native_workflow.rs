#![cfg(unix)]
//! Native Claude selection is shared by preview, hook overlay, and observation.
//! Fixtures keep actual parent/response identities and execute real CLI paths.

use rusqlite::Connection;
use serde_json::{Value, json};
use skillranker::adapter::{ClaudeUserPromptSubmit, UnknownFieldPolicy};
use skillranker::context::{ClaudeOverlayRequest, apply_claude_prompt_overlay};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const PROMPT: &str = "Find and repair the failing Rust tests, then explain the change.";
const REFERENCE: &str = "---\nname: reference\ndescription: Explain Rust test failures\nusage: reference\n---\nComplete reference for diagnosing Rust test failures.\n";

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sr-claude-native-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        for directory in [
            "workspace/.claude/skills/reference",
            "home",
            "config",
            "data",
            "cache",
        ] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(directory))
                .unwrap();
        }
        let workspace = fs::canonicalize(root.join("workspace")).unwrap();
        fs::write(
            workspace.join(".claude/skills/reference/SKILL.md"),
            REFERENCE,
        )
        .unwrap();
        Self { root, workspace }
    }

    fn workflow(&self, name: &str) {
        let directory = self.workspace.join(".claude/skills").join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Repair failing Rust tests\nusage: workflow\n---\nRun and repair the tests.\n"
            ),
        )
        .unwrap();
    }

    fn row(&self, id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
        json!({
            "type": role, "uuid": id, "parentUuid": parent,
            "sessionId": "claude-native-session", "cwd": self.workspace,
            "message": {"role": role, "content": content}
        })
    }

    fn user(&self, id: &str, parent: Option<&str>, text: &str) -> Value {
        self.row(id, parent, "user", json!(text))
    }

    fn call(&self, id: &str, parent: &str, call: &str, name: &str, input: Value) -> Value {
        let mut row = self.row(
            id,
            Some(parent),
            "assistant",
            json!([{"type":"tool_use","id":call,"name":name,"input":input}]),
        );
        row["message"]["id"] = json!("shared-assistant-response");
        row
    }

    fn result(&self, id: &str, parent: &str, call: &str, content: &str) -> Value {
        self.row(
            id,
            Some(parent),
            "user",
            json!([{"type":"tool_result","tool_use_id":call,"content":content,"is_error":false}]),
        )
    }

    fn write(&self, rows: &[Value]) {
        let text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(self.workspace.join("session.jsonl"), text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("SR_TIMEOUT_MS", "20000")
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "args={args:?}; stdout={}; stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn preview(&self, extra: &[&str]) -> Value {
        let mut args = vec![
            "rank",
            "--transcript",
            "session.jsonl",
            "--harness",
            "claude_code",
            "--dry-run",
            "--json",
        ];
        args.extend_from_slice(extra);
        let preview = self.ok(&args);
        assert_eq!(preview["kind"], "preview", "{preview}");
        serde_json::from_str(
            preview["provider_request"]["stages"][0]["request"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    }

    fn parallel(&self, load: bool) -> Vec<Value> {
        let name = if load { "Skill" } else { "Bash" };
        let input = if load {
            json!({"skill":"reference"})
        } else {
            json!({"command":"cargo test"})
        };
        let first = if load {
            REFERENCE
        } else {
            "PARALLEL_FIRST_RESULT"
        };
        let second = if load {
            REFERENCE
        } else {
            "PARALLEL_SECOND_RESULT"
        };
        vec![
            self.user("u", None, PROMPT),
            self.call("a1", "u", "call-1", name, input.clone()),
            self.call("a2", "a1", "call-2", name, input),
            self.result("r1", "a1", "call-1", first),
            self.result("r2", "a2", "call-2", second),
            self.row(
                "finish",
                Some("r2"),
                "assistant",
                json!("The two checks completed."),
            ),
        ]
    }
}

#[test]
fn native_preview_retains_tool_work_after_the_current_user_request() {
    let fixture = Fixture::new();
    fixture.write(&[
        fixture.user("u", None, PROMPT),
        fixture.call("a", "u", "call", "Bash", json!({"command":"cargo test"})),
        fixture.result("r", "a", "call", "TOOL_EVIDENCE_AFTER_CURRENT_REQUEST"),
        fixture.row(
            "end",
            Some("r"),
            "assistant",
            json!("ASSISTANT_CONCLUSION_AFTER_REQUEST"),
        ),
    ]);
    let request = fixture.preview(&[]);
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    let rendered = request["state"].to_string();
    assert!(
        rendered.contains("TOOL_EVIDENCE_AFTER_CURRENT_REQUEST"),
        "{request}"
    );
    assert!(
        rendered.contains("ASSISTANT_CONCLUSION_AFTER_REQUEST"),
        "{request}"
    );
    let private = fixture.preview(&["--no-tools"]);
    assert!(
        !private["state"]
            .to_string()
            .contains("TOOL_EVIDENCE_AFTER_CURRENT_REQUEST")
    );
    assert_eq!(private["state"]["latest_user_request"], PROMPT);
}

#[test]
fn sidechain_requests_cannot_replace_or_influence_the_main_request() {
    let fixture = Fixture::new();
    let mut rows = fixture.parallel(false);
    let mut side = fixture.user("side-user", Some("u"), "Use skill SIDECHAIN_MISSING_SKILL");
    side["isSidechain"] = json!(true);
    rows.push(side);
    let mut side_result = fixture.row(
        "side-assistant",
        Some("side-user"),
        "assistant",
        json!("SIDECHAIN_PRIVATE_RESULT"),
    );
    side_result["isSidechain"] = json!(true);
    rows.push(side_result);
    fixture.write(&rows);
    let request = fixture.preview(&[]);
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    assert!(!request.to_string().contains("SIDECHAIN_"), "{request}");
}

#[test]
fn unrelated_main_forks_are_refused_instead_of_using_physical_recency() {
    let fixture = Fixture::new();
    fixture.write(&[
        fixture.user("root", None, PROMPT),
        fixture.user("left", Some("root"), "Fix the parser regression."),
        fixture.user("right", Some("root"), "Review the cache implementation."),
    ]);
    let output = fixture.run(&[
        "rank",
        "--transcript",
        "session.jsonl",
        "--harness",
        "claude_code",
        "--dry-run",
        "--json",
    ]);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(3), "{value}");
    assert_eq!(value["error"]["kind"], "ambiguous-branch");
}

#[test]
fn completed_parallel_results_survive_preview_and_authoritative_hook_overlay() {
    let fixture = Fixture::new();
    fixture.write(&fixture.parallel(false));
    let request = fixture.preview(&[]);
    for marker in ["PARALLEL_FIRST_RESULT", "PARALLEL_SECOND_RESULT"] {
        assert!(request["state"].to_string().contains(marker), "{request}");
    }
    for prompt_id in [Some("new-hook-prompt"), None] {
        let hook = ClaudeUserPromptSubmit::from_json(
            &serde_json::to_vec(&json!({
                "hook_event_name":"UserPromptSubmit",
                "session_id":"claude-native-session",
                "transcript_path":fixture.workspace.join("session.jsonl"),
                "cwd":fixture.workspace, "prompt":"Continue with the next repair.",
                "prompt_id":prompt_id
            }))
            .unwrap(),
            UnknownFieldPolicy::RejectUnknown,
        )
        .unwrap();
        let overlay = apply_claude_prompt_overlay(&ClaudeOverlayRequest {
            hook_input: hook,
            transcript_path: None,
            authorized_root: None,
        })
        .unwrap();
        assert_eq!(
            overlay.current_request.text.as_str(),
            "Continue with the next repair."
        );
        let serialized = serde_json::to_string(&overlay.events).unwrap();
        for marker in ["PARALLEL_FIRST_RESULT", "PARALLEL_SECOND_RESULT"] {
            assert!(serialized.contains(marker), "{serialized}");
        }
        assert_eq!(
            overlay
                .events
                .iter()
                .filter(|event| event.text.as_str() == "Continue with the next repair.")
                .count(),
            1
        );
    }
}

#[test]
fn observation_keeps_parallel_loads_and_the_complete_source_cursor() {
    let fixture = Fixture::new();
    fixture.ok(&["ledger", "init", "--json"]);
    let mut rows = fixture.parallel(true);
    let mut side = fixture.user("side-last", Some("u"), "SIDECHAIN_TAIL");
    side["isSidechain"] = json!(true);
    rows.push(side);
    fixture.write(&rows);
    let arguments = [
        "observe",
        "--transcript",
        "session.jsonl",
        "--harness",
        "claude_code",
        "--json",
    ];
    let first = fixture.ok(&arguments);
    assert_eq!(first["observations_recorded"], 2, "{first}");
    assert_eq!(first["last_event_id"], "side-last", "{first}");
    let conn = Connection::open(fixture.root.join("data/sr/ledger.sqlite3")).unwrap();
    let counts = || {
        conn.query_row(
            "SELECT count(*) FROM observations WHERE evidence_state = 'loaded'",
            [],
            |row| row.get::<_, u64>(0),
        )
        .unwrap()
    };
    assert_eq!(counts(), 2);
    fixture.ok(&arguments);
    assert_eq!(
        counts(),
        2,
        "repeated bounded observation must not duplicate native loads"
    );
}

#[test]
fn anonymous_legacy_user_keeps_its_identity_before_later_assistant_work() {
    let fixture = Fixture::new();
    fixture.write(&[
        json!({
            "type":"user", "sessionId":"claude-native-session", "cwd":fixture.workspace,
            "message":{"role":"user","content":PROMPT}
        }),
        json!({
            "type":"assistant", "sessionId":"claude-native-session", "cwd":fixture.workspace,
            "message":{"role":"assistant","content":"LEGACY_ASSISTANT_AFTER_REQUEST"}
        }),
    ]);
    let request = fixture.preview(&[]);
    assert_eq!(request["state"]["latest_user_request"], PROMPT);
    assert!(
        request["state"]
            .to_string()
            .contains("LEGACY_ASSISTANT_AFTER_REQUEST")
    );
}

#[test]
fn native_preview_passes_proven_references_and_active_exclusions_to_the_provider() {
    let fixture = Fixture::new();
    fixture.workflow("repair");
    fixture.workflow("avoid");
    fixture.write(&[
        fixture.user(
            "u",
            None,
            "Find and repair the failing Rust tests. Do not use skill avoid.",
        ),
        fixture.call("a", "u", "load", "Skill", json!({"skill":"reference"})),
        fixture.result("r", "a", "load", REFERENCE),
        fixture.user("next", Some("r"), "Continue with the repair."),
    ]);
    for extra in [
        &[][..],
        &["--no-tools"][..],
        &["--context-profile", "minimal"][..],
    ] {
        let request = fixture.preview(extra);
        assert_eq!(
            request["state"]["session_state"],
            json!({
                "loaded_state":"observed",
                "loaded_references":[{
                    "name":"reference",
                    "summary":"Explain Rust test failures"
                }],
                "explicit_exclusions":["avoid"]
            }),
            "{request}"
        );
        if !extra.is_empty() {
            assert!(
                !request["state"]
                    .to_string()
                    .contains("Complete reference for diagnosing Rust test failures."),
                "{request}"
            );
        }
    }
}

#[test]
fn native_provider_state_requires_current_matching_successful_loads() {
    let fixture = Fixture::new();
    fixture.workflow("repair");
    let loaded = || {
        vec![
            fixture.user("u", None, PROMPT),
            fixture.call("a", "u", "load", "Skill", json!({"skill":"reference"})),
            fixture.result("r", "a", "load", REFERENCE),
        ]
    };
    let mut stale = loaded();
    stale[2]["message"]["content"][0]["content"] = json!("Earlier reference version.");
    let mut failed = loaded();
    failed[2]["message"]["content"][0]["is_error"] = json!(true);
    let mut dynamic = loaded();
    dynamic[1]["message"]["content"][0]["input"]["args"] = json!("production");
    let mut compacted = loaded();
    compacted.push(json!({
        "type":"system","subtype":"compact_boundary","uuid":"boundary",
        "parentUuid":null,"logicalParentUuid":"r",
        "sessionId":"claude-native-session","cwd":fixture.workspace,
        "content":"Conversation compacted"
    }));
    compacted.push(fixture.user("next", Some("boundary"), PROMPT));
    for (case, rows) in [
        ("version changed", stale),
        ("failed load", failed),
        ("dynamic invocation", dynamic),
        ("compacted load", compacted),
    ] {
        fixture.write(&rows);
        let request = fixture.preview(&["--no-tools"]);
        assert_eq!(
            request["state"]["session_state"],
            json!({
                "loaded_state":"unknown",
                "loaded_references":[],
                "explicit_exclusions":[]
            }),
            "{case}: {request}"
        );
    }

    // A complete successful event still proves its reference, but a source
    // gap must not turn the observed subset into an attested session state.
    fixture.write(&loaded());
    let path = fixture.workspace.join("session.jsonl");
    let mut partial = fs::read(&path).unwrap();
    partial.extend_from_slice(br#"{"uuid":"unfinished"#);
    fs::write(path, partial).unwrap();
    let request = fixture.preview(&["--no-tools"]);
    assert_eq!(request["state"]["session_state"]["loaded_state"], "unknown");
    assert_eq!(
        request["state"]["session_state"]["loaded_references"],
        json!([{"name":"reference","summary":"Explain Rust test failures"}]),
        "{request}"
    );
}
