#![cfg(any(target_os = "linux", target_os = "macos"))]
//! A portable manifest selects files within the normalized caller's configured
//! inventory. It cannot change harness identity or import implicit native roots.

use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const PROMPT: &str = "Review the Rust implementation and explain the failing tests.";
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = fs::canonicalize("/tmp").unwrap().join(format!(
            "sr-portable-manifest-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        for child in ["workspace/.sr", "home/.config/sr"] {
            fs::create_dir_all(root.join(child)).unwrap();
        }
        let fixture = Self { root };
        fixture.skill("workspace/custom", "alpha", "");
        fixture.skill("workspace/custom", "beta", "");
        fixture.skill("workspace/.claude/skills", "implicit", "");
        fixture.project_config("[roster]\nroots=['custom']\n");
        fixture
    }

    fn skill(&self, base: &str, name: &str, restrictions: &str) {
        let directory = self.root.join(base).join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            format!(
                "---\ndescription: {name} procedure for Rust review\n{restrictions}---\nReview the code carefully.\n"
            ),
        )
        .unwrap();
    }

    fn project_config(&self, text: &str) {
        fs::write(self.root.join("workspace/.sr/config.toml"), text).unwrap();
    }

    fn write(&self, path: &str, value: &Value) {
        fs::write(
            self.root.join("workspace").join(path),
            serde_json::to_vec(value).unwrap(),
        )
        .unwrap();
    }

    fn context(&self, harness: &str, loads: &[&str]) {
        let mut events = vec![json!({
            "event_id":"request", "role":"user", "kind":"message",
            "agent_id":"agent-1", "branch_id":"main", "text":PROMPT
        })];
        for (index, name) in loads.iter().enumerate() {
            let parent = if index == 0 {
                "request".to_owned()
            } else {
                format!("load-{}", index - 1)
            };
            events.push(json!({
                "event_id":format!("load-{index}"), "parent_id":parent,
                "agent_id":"agent-1", "branch_id":"main", "turn_id":"turn-1",
                "role":"tool", "kind":"tool_invocation", "text":"",
                "tool":{"call_id":format!("call-{index}"), "name":name,
                    "status":"succeeded", "arguments":"{}", "result":"Skill loaded"}
            }));
        }
        self.write(
            "context.json",
            &json!({
                "schema_version":1, "harness":harness, "producer_id":"portable-normalizer",
                "workspace_root":self.root.join("workspace"), "session_id":"session-1",
                "agent_id":"agent-1", "branch_id":"main", "context_epoch":"epoch-1",
                "current_request":{"event_id":"request", "text":PROMPT,
                    "attachments_omitted":false, "essential_attachment_missing":false},
                "events":events, "explicit_skill_references":[], "supplied_loads":[]
            }),
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("home/.config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("SR_TIMEOUT_MS", "20000")
            .current_dir(self.root.join("workspace"))
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    }

    fn document(&self, expected: i32, args: &[&str]) -> Value {
        let output = self.run(args);
        assert_eq!(
            output.status.code(),
            Some(expected),
            "args={args:?}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn export(&self, harness: &str, selected: &[&str]) -> Value {
        let mut args = vec![
            "roster",
            "--export-manifest",
            "selected.json",
            "--harness",
            harness,
        ];
        for name in selected {
            args.extend(["--include-skill", name]);
        }
        let receipt = self.document(0, &args);
        assert_eq!(receipt["harness"], harness);
        let path = self.root.join("workspace/selected.json");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn rank(&self, manifest: &str, more: &[&str], expected: i32) -> Value {
        let mut args = vec![
            "rank",
            "--context",
            "context.json",
            "--roster",
            manifest,
            "--no-persist",
            "--json",
        ];
        args.extend_from_slice(more);
        self.document(expected, &args)
    }

    fn observe(&self, manifest: &str, expected: i32) -> Value {
        self.document(
            expected,
            &[
                "observe",
                "--context",
                "context.json",
                "--roster",
                manifest,
                "--json",
            ],
        )
    }

    fn inspect(&self, manifest: &str, expected: i32) -> Value {
        self.document(
            expected,
            &["doctor", "--descriptions", "--roster", manifest, "--json"],
        )
    }

    fn connection(&self) -> Connection {
        Connection::open(self.root.join("data/sr/ledger.sqlite3")).unwrap()
    }
}

#[test]
fn portable_export_selects_the_exact_harness_inventory_for_rank() {
    for harness in ["normalized", "omp", "grok", "custom_agent"] {
        let fixture = Fixture::new();
        fixture.context(harness, &[]);
        let manifest = fixture.export(harness, &["alpha"]);
        assert_eq!(manifest["harness"], harness);
        assert_eq!(manifest["skills"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["skills"][0]["path"], "alpha/SKILL.md");
        assert!(
            manifest["skills"][0]["source"]
                .as_str()
                .unwrap()
                .starts_with("configured.")
        );

        let explicit = fixture.rank(
            "selected.json",
            &["--offline", "--require-skill", "alpha"],
            0,
        );
        assert_eq!(explicit["decision"], "explicit");
        assert_eq!(explicit["harness"], harness);
        assert_eq!(explicit["skills"][0]["invocation_name"], "alpha");
        assert_eq!(explicit["skills"][0]["visibility"], "unverified");
        assert_eq!(explicit["usage"]["http_attempts"], 0);

        // The manifest replaces enumeration, including other configured files.
        for omitted in ["beta", "implicit"] {
            let missing = fixture.rank(
                "selected.json",
                &["--offline", "--require-skill", omitted],
                5,
            );
            assert_eq!(missing["error"]["kind"], "unresolved-explicit");
            assert_eq!(missing["unresolved"][0]["reason"], "missing");
        }
        let preview = fixture.rank("selected.json", &["--dry-run"], 0);
        assert_eq!(preview["kind"], "preview");
        assert_eq!(preview["provider_request"]["stages"][0]["candidates"], 1);
        assert!(!preview.to_string().contains("implicit procedure"));

        let inspection = fixture.inspect("selected.json", 0);
        assert_eq!(inspection["inspected_skills"], 1);
        assert_eq!(inspection["findings"].as_array().unwrap().len(), 1);
        assert_eq!(inspection["findings"][0]["invocation_name"], "alpha");
        assert_eq!(inspection["findings"][0]["kind"], "missing-tags");
        assert_eq!(inspection["ranking_history"]["status"], "missing-ledger");

        // Export remains private and refuses to replace a selected inventory.
        let before = fs::read(fixture.root.join("workspace/selected.json")).unwrap();
        assert!(
            !fixture
                .run(&[
                    "roster",
                    "--export-manifest",
                    "selected.json",
                    "--harness",
                    harness,
                ])
                .status
                .success()
        );
        assert_eq!(
            fs::read(fixture.root.join("workspace/selected.json")).unwrap(),
            before
        );
        assert!(!fixture.root.join("data").exists());
        assert!(!fixture.root.join("cache").exists());
    }
}

#[test]
fn a_manifest_cannot_select_another_harness_or_its_implicit_roots() {
    let fixture = Fixture::new();
    let mut manifest = json!({
        "schema":"sr.roster.v1", "harness":"claude_code", "mode":"authorized_files",
        "skills":[{"source":"claude_code.project", "path":"implicit/SKILL.md"}]
    });
    fixture.write("claude.json", &manifest);
    fixture.context("grok", &[]);
    let refused = fixture.rank(
        "claude.json",
        &["--offline", "--require-skill", "implicit"],
        5,
    );
    assert_eq!(refused["error"]["kind"], "unusable-roster");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("HarnessMismatch")
    );
    let observed = fixture.observe("claude.json", 7);
    assert!(
        observed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("HarnessMismatch")
    );

    // Merely changing the declaration still cannot authorize a Claude root.
    manifest["harness"] = json!("grok");
    fixture.write("foreign-root.json", &manifest);
    let refused = fixture.rank(
        "foreign-root.json",
        &["--offline", "--require-skill", "implicit"],
        5,
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UnknownSource")
    );
    fixture.observe("foreign-root.json", 7);
    let inspection = fixture.inspect("foreign-root.json", 5);
    assert!(
        inspection["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UnknownSource")
    );
    assert!(!fixture.root.join("data").exists());

    // The same actual Claude inventory remains valid for its own harness.
    fixture.context("claude_code", &[]);
    let actual = fixture.rank(
        "claude.json",
        &["--offline", "--require-skill", "implicit"],
        0,
    );
    assert_eq!(actual["harness"], "claude_code");
    assert_eq!(actual["skills"][0]["invocation_name"], "implicit");
}

#[test]
fn portable_observation_uses_the_manifest_without_claiming_native_provenance() {
    let fixture = Fixture::new();
    fixture.context("grok", &["alpha", "beta", "implicit"]);
    let mut manifest = fixture.export("grok", &["alpha"]);
    fixture.document(0, &["ledger", "init", "--json"]);

    for generation in [1, 2] {
        let observed = fixture.observe("selected.json", 0);
        assert_eq!(observed["observations_recorded"], 1);
        assert_eq!(observed["cursor_generation"], generation);
        let connection = fixture.connection();
        let (count, attributed): (u64, u64) = connection
            .query_row(
                "SELECT count(*),count(attributed_event_id) FROM observations",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, attributed), (1, 0));
        let key: String = connection
            .query_row("SELECT source_event_key FROM observations", [], |row| {
                row.get(0)
            })
            .unwrap();
        let scope: Value =
            serde_json::from_str(key.strip_prefix("normalized-v3:").unwrap()).unwrap();
        assert_eq!(scope[1], "grok");
        assert_eq!(scope[2], "portable-normalizer");
    }

    manifest["harness"] = json!("claude_code");
    fixture.write("mismatched.json", &manifest);
    fixture.observe("mismatched.json", 7);
    let generation: u64 = fixture
        .connection()
        .query_row(
            "SELECT max(transcript_generation) FROM session_cursors",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        generation, 2,
        "refused inventories cannot advance the observation cursor"
    );
}

#[test]
fn portable_manifests_preserve_restrictions_exclusions_and_root_authorization() {
    let fixture = Fixture::new();
    fixture.skill(
        "workspace/custom",
        "manual",
        "disable-model-invocation: true\n",
    );
    fixture.skill(
        "workspace/custom",
        "forbidden",
        "disable-model-invocation: true\nuser-invocable: false\n",
    );
    fixture.context("omp", &[]);
    fixture.export("omp", &["alpha", "manual", "forbidden"]);
    let manual = fixture.rank(
        "selected.json",
        &["--offline", "--require-skill", "manual"],
        0,
    );
    assert_eq!(manual["skills"][0]["manual_only"], true);
    assert_eq!(manual["skills"][0]["invocation_kind"], "manual-only");
    assert!(manual["skills"][0]["path"].is_null());
    for extra in [
        vec!["--offline", "--require-skill", "forbidden"],
        vec![
            "--offline",
            "--require-skill",
            "alpha",
            "--exclude-skill",
            "alpha",
        ],
    ] {
        let restricted = fixture.rank("selected.json", &extra, 5);
        assert_eq!(restricted["error"]["kind"], "unresolved-explicit");
        assert_eq!(restricted["usage"]["http_attempts"], 0);
    }

    // A saved inventory cannot retain permission to directories the caller
    // no longer authorizes. Restoring that authority makes the same file usable.
    fixture.project_config("[roster]\nroots=[]\n");
    let unconfigured = fixture.rank(
        "selected.json",
        &["--offline", "--require-skill", "alpha"],
        5,
    );
    assert_eq!(unconfigured["error"]["kind"], "unusable-roster");
    fixture.observe("selected.json", 5);
    let inspection = fixture.inspect("selected.json", 5);
    assert_eq!(inspection["error"]["kind"], "unusable-roster");
    fixture.project_config("[roster]\nroots=['custom']\n");
    let restored = fixture.rank(
        "selected.json",
        &["--offline", "--require-skill", "alpha"],
        0,
    );
    assert_eq!(restored["skills"][0]["invocation_name"], "alpha");

    // Workspace roots still cannot follow a directory alias outside the workspace.
    fixture.skill("external", "outside", "");
    symlink(
        fixture.root.join("external"),
        fixture.root.join("workspace/escape"),
    )
    .unwrap();
    fixture.project_config("[roster]\nroots=['escape']\n");
    let refused = fixture.run(&[
        "roster",
        "--export-manifest",
        "escape.json",
        "--harness",
        "omp",
    ]);
    assert_eq!(refused.status.code(), Some(5));
    assert!(!fixture.root.join("workspace/escape.json").exists());
}

#[test]
fn portable_inventory_support_does_not_claim_new_native_adapters() {
    let capabilities = skillranker::capabilities::registry();
    let export = &capabilities["roster_discovery"]["configured_manifest_export"];
    assert_eq!(
        export["additional_normalized_harnesses"],
        "any-valid-harness-id"
    );
    assert_eq!(export["harness_match"], "exact-context-harness");
    assert_eq!(export["sources"], "configured-roots-only");
    assert_eq!(export["visibility"], "unverified");
    assert_eq!(export["native_discovery"], false);
    for harness in ["omp", "grok", "custom_agent"] {
        assert!(capabilities["native_transcript_inputs"][harness].is_null());
    }
    for harness in ["codex", "pi_agent_rust"] {
        let native = &capabilities["native_transcript_inputs"][harness];
        assert_eq!(native["discovery"], false);
        assert_eq!(native["installed_harness_qualified"], false);
    }
}
