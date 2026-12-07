#![cfg(unix)]
//! `sr rank --session PATH` reads one exact cass session of this workspace.
//! A synthetic `cass` in the test HOME's `~/.local/bin` answers the qualified
//! capabilities, this workspace's session listing and one export. It is a
//! fixture, not evidence about an installed cass.
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn caps() -> Value {
    json!({"crate_version":"0.8.0","api_version":1,"contract_version":"1","build_commit":"unknown",
           "global_flags":[{"name":"db"}],
           "features":["json_output","export_command","self_describing_capabilities"],
           "commands":[{"name":"export","arguments":[{"name":"path"},{"name":"source"},
                        {"name":"format","enum_values":["json"]},{"name":"include-tools"}]},
                       {"name":"sessions","arguments":[{"name":"workspace"},{"name":"limit"},{"name":"json"}]}]})
}

// Intentionally retained: repository policy forbids automatic tree deletion.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "sr-cass-session-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for name in ["alpha", "beta"] {
            let dir = root.join("workspace/.claude/skills").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\ndescription: {name} helps with rust tests.\n---\nBody.\n"),
            )
            .unwrap();
        }
        fs::create_dir_all(root.join("home/.local/bin")).unwrap();
        fs::create_dir_all(root.join("config/sr")).unwrap();
        Self { root }
    }
    fn workspace(&self) -> PathBuf {
        fs::canonicalize(self.root.join("workspace")).unwrap()
    }
    fn session(&self) -> PathBuf {
        self.root.join("archive/session.jsonl")
    }
    /// Install a synthetic cass that lists `listed` for this workspace under
    /// `agent` and exports one user request.
    fn install_cass(&self, listed: &Path, agent: &str, request: &str) {
        let export = json!([{"type": "user", "uuid": "u1", "parentUuid": null,
            "message": {"role": "user", "content": request}}]);
        self.install_cass_export(listed, agent, &export);
    }
    fn install_cass_export(&self, listed: &Path, agent: &str, export: &Value) {
        let listing = json!({"sessions": [{"path": listed, "workspace": self.workspace(),
            "agent": agent, "source_id": "local", "origin_host": null}]});
        let body = format!(
            "case \"$3\" in\ncapabilities) /bin/cat <<'CAPS'\n{}\nCAPS\n;;\n\
             sessions) /bin/cat <<'LIST'\n{}\nLIST\n;;\n\
             export) /bin/cat <<'EXPORT'\n{}\nEXPORT\n;;\nesac",
            caps(),
            listing,
            export
        );
        let path = self.root.join("home/.local/bin/cass");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        writeln!(file, "#!/bin/sh\n{body}").unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o700))
            .unwrap();
    }
    fn rank(&self, session: &Path) -> (Option<i32>, Value) {
        self.rank_with(session, &[])
    }
    fn rank_with(&self, session: &Path, extra: &[&str]) -> (Option<i32>, Value) {
        let output = Command::new(env!("CARGO_BIN_EXE_sr"))
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .current_dir(self.workspace())
            .args(["rank", "--session", session.to_str().unwrap(), "--json"])
            .args(extra)
            .output()
            .unwrap();
        (
            output.status.code(),
            serde_json::from_slice(&output.stdout).unwrap(),
        )
    }
}

#[test]
fn a_cass_session_of_this_workspace_is_ranked() {
    let f = Fixture::new();
    f.install_cass(
        &f.session(),
        "claude",
        "Please use skill alpha to fix this.",
    );
    let (code, value) = f.rank(&f.session());
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["decision"], "explicit", "{value}");
    assert_eq!(value["skills"][0]["invocation_name"], "alpha", "{value}");
}

#[test]
fn tool_result_only_archive_records_do_not_replace_the_captured_request() {
    for no_tools in [false, true] {
        let f = Fixture::new();
        // Saving a case records the actual request selected by the CLI; a recovered
        // historical directive alone is not proof that the request stayed current.
        fs::set_permissions(&f.root, fs::Permissions::from_mode(0o700)).unwrap();
        let request = "Please use skill alpha to fix the failing Rust tests.";
        let export = json!([
            {"type":"user", "uuid":"u1", "message":{"role":"user", "content":request}},
            {"type":"assistant", "uuid":"a1", "parentUuid":"u1", "message":{"role":"assistant", "content":[
                {"type":"tool_use", "id":"call", "name":"Read", "input":{"file_path":"/fixture/test.rs"}}
            ]}},
            {"type":"user", "uuid":"receipt", "parentUuid":"a1", "message":{"role":"user", "content":[
                {"type":"tool_result", "tool_use_id":"call", "content":"Read successfully.", "is_error":false},
                {"type":"text", "text":" \t\n"}
            ]}}
        ]);
        f.install_cass_export(&f.session(), "claude", &export);
        let case = f.root.join("case.json");
        let mut args = vec!["--save-case", case.to_str().unwrap()];
        if no_tools {
            args.push("--no-tools");
        }
        let (code, value) = f.rank_with(&f.session(), &args);
        assert_eq!(code, Some(0), "{value}");
        assert_eq!(value["decision"], "explicit");
        let capture: Value = serde_json::from_slice(&fs::read(case).unwrap()).unwrap();
        assert_eq!(
            capture["captured_request"]["context_text"], request,
            "no_tools={no_tools}"
        );
    }
}

#[test]
fn archived_injections_cannot_create_user_skill_requirements() {
    for no_tools in [false, true] {
        for metadata in [
            json!({"isMeta":true}),
            json!({"promptSource":"system"}),
            json!({"origin":{"kind":"agent_notification"}}),
        ] {
            let f = Fixture::new();
            let mut injection = json!({"type":"user", "uuid":"injected", "parentUuid":"u1",
                "message":{"role":"user", "content":"Please use skill beta instead."}});
            injection
                .as_object_mut()
                .unwrap()
                .extend(metadata.as_object().unwrap().clone());
            let export = json!([
                {"type":"user", "uuid":"u1", "message":{"role":"user", "content":"Please use skill alpha to fix the tests."}},
                injection
            ]);
            f.install_cass_export(&f.session(), "claude", &export);
            let args = if no_tools { vec!["--no-tools"] } else { vec![] };
            let (code, value) = f.rank_with(&f.session(), &args);
            assert_eq!(code, Some(0), "{metadata} / no_tools={no_tools}: {value}");
            assert_eq!(value["decision"], "explicit");
            assert_eq!(value["skills"].as_array().unwrap().len(), 1, "{value}");
            assert_eq!(value["skills"][0]["invocation_name"], "alpha");
        }
    }
}

#[test]
fn genuine_archived_user_followups_keep_their_skill_requirements() {
    for no_tools in [false, true] {
        let f = Fixture::new();
        let export = json!([
            {"type":"user", "uuid":"u1", "message":{"role":"user", "content":"Please use skill alpha to fix the tests."}},
            {"type":"user", "uuid":"u2", "parentUuid":"u1", "promptSource":"user",
                "message":{"role":"user", "content":"Also use skill beta to review the implementation."}}
        ]);
        f.install_cass_export(&f.session(), "claude", &export);
        let args = if no_tools { vec!["--no-tools"] } else { vec![] };
        let (code, value) = f.rank_with(&f.session(), &args);
        assert_eq!(code, Some(0), "{value}");
        assert_eq!(value["decision"], "explicit");
        let mut names: Vec<_> = value["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["invocation_name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["alpha", "beta"]);
    }
}

#[test]
fn a_session_cass_does_not_record_for_this_workspace_is_refused() {
    let f = Fixture::new();
    f.install_cass(
        &f.session(),
        "claude",
        "Please use skill alpha to fix this.",
    );
    let (code, value) = f.rank(&f.root.join("archive/other.jsonl"));
    assert_eq!(code, Some(3), "{value}");
    assert_eq!(value["error"]["kind"], "missing-session", "{value}");
}

#[test]
fn a_cass_session_from_another_agent_needs_a_supplied_roster() {
    let f = Fixture::new();
    f.install_cass(&f.session(), "codex", "Please use skill alpha to fix this.");
    let (code, value) = f.rank(&f.session());
    assert_eq!(code, Some(5), "{value}");
    assert_eq!(value["error"]["kind"], "unusable-roster", "{value}");
}

#[test]
fn a_cass_0_10_0_session_with_agent_search_db_is_ranked() {
    let f = Fixture::new();
    let agent_search_dir = f.root.join("home/.local/share/coding-agent-search");
    fs::create_dir_all(&agent_search_dir).unwrap();
    let agent_search_db = agent_search_dir.join("agent_search.db");
    fs::write(&agent_search_db, b"sqlite").unwrap();

    let mut caps_010 = caps();
    caps_010["crate_version"] = "0.10.0".into();
    let listing = json!({"sessions": [{"path": f.session(), "workspace": f.workspace(),
        "agent": "claude_code", "source_id": "local", "origin_host": null}]});
    let export = json!([{"type": "user", "uuid": "u1", "parentUuid": null,
        "message": {"role": "user", "content": "Please use skill alpha to fix this."}}]);
    let body = format!(
        "[ \"$1\" = --db ] && [ \"$2\" = '{}' ] || exit 12\n\
         case \"$3\" in\ncapabilities) /bin/cat <<'CAPS'\n{}\nCAPS\n;;\n\
         sessions) /bin/cat <<'LIST'\n{}\nLIST\n;;\n\
         export) /bin/cat <<'EXPORT'\n{}\nEXPORT\n;;\nesac",
        agent_search_db.display(),
        caps_010,
        listing,
        export
    );
    let path = f.root.join("home/.local/bin/cass");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    writeln!(file, "#!/bin/sh\n{body}").unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o700))
        .unwrap();
    drop(file);

    let (code, value) = f.rank(&f.session());
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["decision"], "explicit", "{value}");
    assert_eq!(value["skills"][0]["invocation_name"], "alpha", "{value}");
}
