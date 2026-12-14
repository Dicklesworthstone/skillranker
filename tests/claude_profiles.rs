#![cfg(unix)]
//! Real filesystem and CLI checks for selecting a personal Claude profile.
//! These exercise SkillRanker's local contract, not installed-harness conformance.

mod support;

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    home: PathBuf,
    profile: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("claude-profile");
        let fixture = Self {
            workspace: root.join("workspace"),
            home: root.join("home"),
            profile: root.join("work-profile"),
            root,
        };
        for directory in [
            fixture.workspace.join(".git"),
            fixture.home.join(".config/sr"),
            fixture.profile.clone(),
        ] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(directory)
                .unwrap();
        }
        fixture.skill(&fixture.home.join(".claude"), "default-skill");
        fixture.skill(&fixture.profile, "profile-skill");
        fixture.skill(&fixture.workspace.join(".claude"), "project-skill");
        fixture.session(&fixture.home.join(".claude"), "default", "default-skill");
        fixture.session(&fixture.profile, "profile", "profile-skill");
        fixture
    }

    fn skill(&self, directory: &Path, name: &str) {
        let path = directory.join("skills").join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), format!("---\nname: {name}\ndescription: Review Rust test failures\n---\nInspect the test failure.\n")).unwrap();
    }

    fn session(&self, directory: &Path, name: &str, skill: &str) -> PathBuf {
        let project = directory
            .join("projects")
            .join(self.workspace.to_str().unwrap().replace('/', "-"));
        fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{name}.jsonl"));
        fs::write(
            &path,
            format!(
                "{}\n",
                json!({
                    "type":"user", "uuid":format!("{name}-turn"), "sessionId":name,
                    "cwd":self.workspace, "timestamp":"2026-12-01T12:00:00Z",
                    "message":{"role":"user", "content":format!("/use-skill {skill}")},
                })
            ),
        )
        .unwrap();
        path
    }

    fn command(&self, profile: bool) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .current_dir(&self.workspace)
            .stdin(Stdio::null());
        if profile {
            command.env("CLAUDE_CONFIG_DIR", &self.profile);
        }
        command
    }

    fn run(&self, profile: bool, args: &[&str]) -> Output {
        self.command(profile).args(args).output().unwrap()
    }

    fn json(&self, profile: bool, args: &[&str]) -> Value {
        success_json(self.run(profile, args))
    }
}

fn success_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn implicit_session_and_roster_use_the_same_selected_profile() {
    let fixture = Fixture::new();
    for (profile, expected, excluded, source) in [
        (false, "default-skill", "profile-skill", "HOME/.claude"),
        (true, "profile-skill", "default-skill", "CLAUDE_CONFIG_DIR"),
    ] {
        let rank = fixture.json(profile, &["rank", "--offline", "--no-persist", "--json"]);
        assert_eq!(rank["decision"], "explicit");
        assert_eq!(rank["skills"][0]["invocation_name"], expected);
        assert_eq!(rank["usage"]["http_attempts"], 0);
        let roster = fixture.json(profile, &["roster", "--json"]);
        let names: Vec<_> = roster["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|record| record["invocation_name"].as_str())
            .collect();
        assert!(names.contains(&expected));
        assert!(names.contains(&"project-skill"));
        assert!(!names.contains(&excluded));
        assert_eq!(roster["personal_profile_source"], source);
        let doctor = fixture.json(profile, &["doctor", "--config", "--json"]);
        assert_eq!(
            doctor["settings"]["claude.personal_directory"]["sources"][0],
            source
        );
    }
}

#[test]
fn selected_settings_apply_to_project_skills_without_importing_default_settings() {
    let fixture = Fixture::new();
    fs::write(
        fixture.home.join(".claude/settings.json"),
        r#"{"skillOverrides":{"profile-skill":"off"}}"#,
    )
    .unwrap();
    fs::write(
        fixture.profile.join("settings.json"),
        r#"{"skillOverrides":{"project-skill":"off"}}"#,
    )
    .unwrap();
    let allowed = fixture.json(true, &["rank", "--offline", "--no-persist", "--json"]);
    assert_eq!(allowed["decision"], "explicit");
    assert_eq!(allowed["skills"][0]["invocation_name"], "profile-skill");
    let path = fixture.session(&fixture.profile, "profile", "project-skill");
    let rejected = fixture
        .command(true)
        .args(["rank", "--transcript"])
        .arg(&path)
        .args([
            "--harness",
            "claude_code",
            "--offline",
            "--no-persist",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(5));
    assert_eq!(
        serde_json::from_slice::<Value>(&rejected.stdout).unwrap()["decision"],
        "unavailable"
    );
}

#[test]
fn missing_or_invalid_selected_profile_never_discovers_default_sessions() {
    let fixture = Fixture::new();
    let absent = fixture
        .command(true)
        .env("CLAUDE_CONFIG_DIR", fixture.root.join("absent"))
        .args(["rank", "--offline", "--no-persist", "--json"])
        .output()
        .unwrap();
    assert_eq!(absent.status.code(), Some(3));
    for invalid in [
        "",
        "relative-profile",
        "/tmp/../profile",
        "/tmp/profile\ninvalid",
    ] {
        for args in [
            vec!["rank", "--offline", "--no-persist", "--json"],
            vec!["roster", "--json"],
            vec!["doctor", "--config", "--json"],
            vec!["install-hook", "claude"],
        ] {
            let output = fixture
                .command(true)
                .env("CLAUDE_CONFIG_DIR", invalid)
                .args(args)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(2),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains("default-skill"));
        }
    }
}

#[test]
fn installer_and_uninstaller_only_mutate_the_selected_profile() {
    let fixture = Fixture::new();
    let default_settings = fixture.home.join(".claude/settings.json");
    let profile_settings = fixture.profile.join("settings.json");
    fs::write(&default_settings, r#"{"defaultProfileCanary":true}"#).unwrap();
    fs::write(&profile_settings, r#"{"selectedProfileCanary":true}"#).unwrap();
    let unchanged = fs::read(&default_settings).unwrap();
    let preview = fixture.run(true, &["install-hook", "claude"]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(String::from_utf8_lossy(&preview.stdout).contains(profile_settings.to_str().unwrap()));
    assert_eq!(
        fs::read(&profile_settings).unwrap(),
        br#"{"selectedProfileCanary":true}"#
    );
    for _ in 0..2 {
        let installed = fixture.run(true, &["install-hook", "claude", "--apply"]);
        assert!(
            installed.status.success(),
            "{}",
            String::from_utf8_lossy(&installed.stderr)
        );
    }
    let settings: Value = serde_json::from_slice(&fs::read(&profile_settings).unwrap()).unwrap();
    assert_eq!(settings["selectedProfileCanary"], true);
    assert_eq!(
        settings["hooks"]["UserPromptSubmit"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(fs::read(&default_settings).unwrap(), unchanged);
    let removed = fixture.run(true, &["uninstall-hook", "claude", "--apply"]);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    let settings: Value = serde_json::from_slice(&fs::read(&profile_settings).unwrap()).unwrap();
    assert_eq!(settings["selectedProfileCanary"], true);
    assert!(
        settings["hooks"]["UserPromptSubmit"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(fs::read(&default_settings).unwrap(), unchanged);
}

#[test]
fn hook_resolves_profile_skill_and_invalid_profile_keeps_stdout_quiet() {
    let fixture = Fixture::new();
    fs::write(
        fixture.home.join(".config/sr/config.toml"),
        "[hook]\nmode='advisory'\n",
    )
    .unwrap();
    let transcript = fixture.session(&fixture.profile, "profile", "profile-skill");
    let input = json!({"hook_event_name":"UserPromptSubmit", "session_id":"profile",
        "transcript_path":transcript, "cwd":fixture.workspace, "prompt":"/use-skill profile-skill"});
    for valid in [true, false] {
        let mut command = fixture.command(true);
        if !valid {
            command.env("CLAUDE_CONFIG_DIR", "relative-profile");
        }
        let mut child = command
            .args(["hook", "claude", "--offline"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let written = child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes());
        if valid {
            written.unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        if valid {
            let output: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(
                output["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap()
                    .contains("profile-skill")
            );
        } else {
            assert!(output.stdout.is_empty());
        }
    }
}

#[test]
fn profile_snapshots_cannot_be_diffed_against_a_different_personal_inventory() {
    let fixture = Fixture::new();
    let snapshot = fixture.root.join("default-snapshot.json");
    let exported = fixture
        .command(false)
        .args(["roster", "--snapshot"])
        .arg(&snapshot)
        .output()
        .unwrap();
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let changed = fixture
        .command(true)
        .args(["roster", "--diff"])
        .arg(&snapshot)
        .output()
        .unwrap();
    assert_eq!(changed.status.code(), Some(5));
}

#[test]
fn same_relative_skill_names_keep_distinct_ids_and_page_cursors() {
    let fixture = Fixture::new();
    fixture.skill(&fixture.home.join(".claude"), "shared");
    fixture.skill(&fixture.profile, "shared");
    let find = |profile| {
        fixture.json(profile, &["roster", "--json"])["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["invocation_name"] == "shared")
            .unwrap()
            .clone()
    };
    let default = find(false);
    let selected = find(true);
    assert_eq!(default["content_hash"], selected["content_hash"]);
    assert_ne!(default["skill_id"], selected["skill_id"]);
    let page = fixture.json(false, &["roster", "--json", "--limit", "1"]);
    let continued = fixture.run(
        true,
        &[
            "roster",
            "--json",
            "--cursor",
            page["next_cursor"].as_str().unwrap(),
        ],
    );
    assert_eq!(continued.status.code(), Some(5));
}

#[test]
fn observation_resolves_profile_skills_against_the_selected_inventory() {
    let fixture = Fixture::new();
    fixture.skill(&fixture.home.join(".claude"), "shared");
    fixture.skill(&fixture.profile, "shared");
    let ledger = fixture.root.join("ledger");
    let initialized = fixture
        .command(true)
        .args(["ledger", "init", "--dir"])
        .arg(&ledger)
        .arg("--json")
        .output()
        .unwrap();
    success_json(initialized);
    let context = fixture.workspace.join("context.json");
    fs::write(&context, json!({
        "schema_version":1, "harness":"claude_code", "producer_id":"profile-fixture",
        "workspace_root":fixture.workspace, "session_id":"profile-observation", "branch_id":"main", "context_epoch":"epoch-0",
        "current_request":{"event_id":"request", "text":"Review the tests", "attachments_omitted":false, "essential_attachment_missing":false},
        "events":[
            {"event_id":"request", "branch_id":"main", "role":"user", "kind":"message", "text":"Review the tests"},
            {"event_id":"loaded", "parent_id":"request", "branch_id":"main", "role":"tool", "kind":"tool_invocation", "text":"",
                "tool":{"call_id":"load-profile", "name":"shared", "status":"succeeded", "arguments":"{}", "result":"Skill loaded"}},
        ], "explicit_skill_references":[], "supplied_loads":[],
    }).to_string()).unwrap();
    for profile in [false, true, true] {
        let observed = fixture
            .command(profile)
            .args(["observe", "--context"])
            .arg(&context)
            .arg("--dir")
            .arg(&ledger)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(success_json(observed)["observations_recorded"], 1);
    }
    let database =
        rusqlite::Connection::open(ledger.join(skillranker::storage::ledger::LEDGER_FILE)).unwrap();
    let (rows, skills): (u64, u64) = database
        .query_row(
            "SELECT count(*), count(DISTINCT skill_id) FROM observations",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((rows, skills), (2, 2));
}

#[test]
fn invalid_claude_profile_does_not_block_other_harnesses() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.workspace.join(".sr")).unwrap();
    fs::write(
        fixture.workspace.join(".sr/config.toml"),
        "[roster]\nroots=['.claude/skills']\n",
    )
    .unwrap();
    let prompt = "/use-skill project-skill";
    for harness in ["codex", "pi_agent_rust", "normalized", "custom"] {
        let path = fixture.workspace.join("foreign-context.json");
        fs::write(&path, json!({
            "schema_version":1,"harness":harness,"workspace_root":fixture.workspace,
            "session_id":"foreign", "producer_id":"profile-scope-test",
            "current_request":{"event_id":"user","text":prompt,"attachments_omitted":false,"essential_attachment_missing":false},
            "events":[],"explicit_skill_references":[],"supplied_loads":[],
        }).to_string()).unwrap();
        let output = fixture
            .command(true)
            .env("CLAUDE_CONFIG_DIR", "invalid-relative-profile")
            .args(["rank", "--context"])
            .arg(path)
            .args(["--offline", "--no-persist", "--json"])
            .output()
            .unwrap();
        assert_eq!(success_json(output)["decision"], "explicit");
        let roster = fixture
            .command(true)
            .env("CLAUDE_CONFIG_DIR", "invalid-relative-profile")
            .args(["roster", "--harness", harness, "--json"])
            .output()
            .unwrap();
        assert_eq!(success_json(roster)["harness"], harness);
    }
    let stamp = "2026-12-01T12:00:00Z";
    let record =
        |kind: &str, payload: Value| json!({"timestamp":stamp,"type":kind,"payload":payload});
    let codex = [
        record(
            "session_meta",
            json!({"id":"codex-profile-scope","session_id":"codex-profile-scope","cwd":fixture.workspace,"timestamp":stamp,"originator":"codex_cli_rs","cli_version":"0.0.0-fixture","source":"cli","history_mode":"legacy","history_base":null}),
        ),
        record("event_msg", json!({"type":"task_started","turn_id":"turn"})),
        record(
            "event_msg",
            json!({"type":"user_message","message":prompt,"images":[],"local_images":[]}),
        ),
    ];
    let pi = [
        json!({"type":"session","version":3,"id":"pi-profile-scope","cwd":fixture.workspace,"timestamp":stamp}),
        json!({"type":"message","id":"user","parentId":null,"timestamp":stamp,"message":{"role":"user","content":prompt,"timestamp":1}}),
    ];
    for (harness, records) in [
        ("codex", codex.as_slice()),
        ("pi_agent_rust", pi.as_slice()),
    ] {
        let manifest = fixture.workspace.join(format!("{harness}-roster.json"));
        let exported = fixture
            .command(true)
            .env("CLAUDE_CONFIG_DIR", "invalid-relative-profile")
            .args(["roster", "--export-manifest"])
            .arg(&manifest)
            .args(["--harness", harness])
            .output()
            .unwrap();
        success_json(exported);
        let path = fixture.workspace.join("foreign-native.jsonl");
        fs::write(
            &path,
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let output = fixture
            .command(true)
            .env("CLAUDE_CONFIG_DIR", "invalid-relative-profile")
            .args(["rank", "--transcript"])
            .arg(path)
            .arg("--roster")
            .arg(manifest)
            .args(["--harness", harness, "--offline", "--no-persist", "--json"])
            .output()
            .unwrap();
        assert_eq!(success_json(output)["decision"], "explicit");
    }
}
