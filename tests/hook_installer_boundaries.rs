#![cfg(unix)]
//! Installed hooks must execute the selected binary literally and preserve
//! settings they do not own, including malformed or customized entries.

use serde_json::{Value, json};
use skillranker::installer::{make_command_string, make_managed_entry, resolve_binary_path};
use skillranker::limits::{CONFIG_FILE_BYTES, CONFIG_FILE_DEPTH};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    settings: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "sr-installer-boundaries-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        let home = root.join("home");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(home.join(".claude"))
            .unwrap();
        let settings = home.join(".claude/settings.json");
        Self {
            root,
            home,
            settings,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .current_dir(&self.root)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut child = self.command(args).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!("installer stalled: {:?}", output);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_unchanged_without_backup(&self, expected: &[u8]) {
        assert_eq!(fs::read(&self.settings).unwrap(), expected);
        assert!(!self.home.join(".local/state/sr/backups").exists());
    }
}

#[test]
fn installed_shell_command_executes_the_literal_binary_and_exact_arguments() {
    for filename in [
        "sr",
        "sr with spaces",
        "sr;$SR_LITERAL",
        "sr $(printf substituted) `printf expanded`",
        "sr'quoted\" & (x) # * ? [x] \\",
        "sr-café-日本語",
    ] {
        let fixture = Fixture::new();
        let binary = fixture.root.join(filename);
        fs::write(
            &binary,
            "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$#\" \"$1\" \"$2\"\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let original = json!({"theme": "dark", "private_setting": "retained"});
        fs::write(&fixture.settings, serde_json::to_vec(&original).unwrap()).unwrap();

        let args = [
            "install-hook",
            "claude",
            "--binary-path",
            binary.to_str().unwrap(),
            "--apply",
        ];
        let installed = fixture.run(&args);
        assert_eq!(installed.status.code(), Some(0), "{installed:?}");
        let bytes = fs::read(&fixture.settings).unwrap();
        let settings: Value = serde_json::from_slice(&bytes).unwrap();
        let command = settings["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        let invoked = Command::new("/bin/sh")
            .env_clear()
            .env("SR_LITERAL", "unexpected-expansion")
            .current_dir(&fixture.root)
            .args(["-c", command])
            .output()
            .unwrap();
        assert!(invoked.status.success(), "{filename}: {invoked:?}");
        assert_eq!(
            String::from_utf8(invoked.stdout).unwrap(),
            format!("{}\n2\nhook\nclaude\n", binary.display()),
            "the shell must see one executable word and exactly two arguments"
        );

        let repeated = fixture.run(&args);
        assert_eq!(repeated.status.code(), Some(0), "{repeated:?}");
        assert_eq!(fs::read(&fixture.settings).unwrap(), bytes);
        let removed = fixture.run(&[
            "uninstall-hook",
            "claude",
            "--binary-path",
            binary.to_str().unwrap(),
            "--apply",
        ]);
        assert_eq!(removed.status.code(), Some(0), "{removed:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&fixture.settings).unwrap()).unwrap(),
            original
        );
    }
}

#[test]
fn ordinary_existing_commands_keep_their_exact_representation() {
    assert_eq!(
        make_command_string(Path::new("/usr/local/bin/sr")),
        "/usr/local/bin/sr hook claude"
    );
    assert_eq!(
        make_command_string(Path::new("/opt/Skill Ranker/sr")),
        "\"/opt/Skill Ranker/sr\" hook claude"
    );
    for path in ["relative/sr", "/tmp/sr\nnext", "/tmp/sr\tname", "/tmp/sr\0"] {
        assert!(resolve_binary_path(Some(PathBuf::from(path))).is_err());
    }
    let invalid_utf8 = PathBuf::from(OsString::from_vec(b"/tmp/sr-\xff".to_vec()));
    assert!(resolve_binary_path(Some(invalid_utf8)).is_err());
}

#[test]
fn malformed_settings_are_never_partially_decoded_or_overwritten() {
    let too_deep = format!(
        "{{\"nested\":{}0{}}}",
        "[".repeat(CONFIG_FILE_DEPTH.max()),
        "]".repeat(CONFIG_FILE_DEPTH.max()),
    );
    for original in [
        "{}{}",
        "{} trailing-private-text",
        "{\"hooks\":{},\"hooks\":{}}",
        "{\"key\":1,\"\\u006bey\":2}",
        "{\"hooks\":[]}",
        "{\"hooks\":{\"UserPromptSubmit\":{}}}",
        " \n\t ",
        &too_deep,
    ] {
        let fixture = Fixture::new();
        fs::write(&fixture.settings, original).unwrap();
        for command in ["install-hook", "uninstall-hook"] {
            let output = fixture.run(&[command, "claude", "--apply"]);
            assert_eq!(output.status.code(), Some(7), "{command}: {output:?}");
            fixture.assert_unchanged_without_backup(original.as_bytes());
            assert!(!String::from_utf8_lossy(&output.stdout).contains("trailing-private-text"));
        }
    }
}

#[test]
fn customized_or_duplicate_entries_are_preserved_and_not_disclosed() {
    let managed = make_managed_entry(&make_command_string(Path::new(env!("CARGO_BIN_EXE_sr"))), 4);
    let mut variants = Vec::new();
    for (pointer, value) in [
        ("/hooks/0/type", json!("prompt")),
        ("/hooks/0/timeout", json!(4_u64 + (1_u64 << 32))),
        (
            "/hooks/0/command",
            json!("sr hook claude --token synthetic-private-token"),
        ),
        ("/matcher", json!("some-custom-matcher")),
    ] {
        let mut changed = managed.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        variants.push(vec![changed]);
    }
    let mut asynchronous = managed.clone();
    asynchronous["hooks"][0]["async"] = json!(true);
    variants.push(vec![asynchronous]);
    let mut customized_matcher = managed.clone();
    customized_matcher["custom_metadata"] = json!("synthetic-private-token");
    variants.push(vec![customized_matcher]);
    let mut no_matcher = managed.clone();
    no_matcher.as_object_mut().unwrap().remove("matcher");
    variants.push(vec![no_matcher]);
    variants.push(vec![managed.clone(), managed]);

    for entries in variants {
        let fixture = Fixture::new();
        let original = serde_json::to_vec(&json!({
            "hooks": {"UserPromptSubmit": entries},
            "private_setting": "synthetic-private-token"
        }))
        .unwrap();
        fs::write(&fixture.settings, &original).unwrap();
        for command in ["install-hook", "uninstall-hook"] {
            let output = fixture.run(&[command, "claude", "--apply"]);
            assert_eq!(output.status.code(), Some(2), "{command}: {output:?}");
            fixture.assert_unchanged_without_backup(&original);
            for bytes in [&output.stdout, &output.stderr] {
                assert!(!String::from_utf8_lossy(bytes).contains("synthetic-private-token"));
            }
        }
    }
}

#[test]
fn unsafe_settings_file_types_fail_without_waiting_or_replacing_the_target() {
    let fifo = Fixture::new();
    nix::unistd::mkfifo(fifo.settings.as_path(), nix::sys::stat::Mode::S_IRUSR).unwrap();
    let output = fifo.run(&["install-hook", "claude", "--apply"]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert!(!fifo.home.join(".local/state/sr/backups").exists());

    let linked = Fixture::new();
    let target = linked.root.join("unrelated-settings.json");
    fs::write(&target, b"{\"theme\":\"dark\"}").unwrap();
    symlink(&target, &linked.settings).unwrap();
    for command in ["install-hook", "uninstall-hook"] {
        let output = linked.run(&[command, "claude", "--apply"]);
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        assert!(
            fs::symlink_metadata(&linked.settings)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&target).unwrap(), b"{\"theme\":\"dark\"}");
    }
}

#[test]
fn settings_size_is_bounded_on_input_and_before_publishing_a_larger_replacement() {
    let oversized = Fixture::new();
    let file = fs::File::create(&oversized.settings).unwrap();
    file.set_len(CONFIG_FILE_BYTES.max() as u64 + 1).unwrap();
    let output = oversized.run(&["install-hook", "claude", "--apply"]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(
        file.metadata().unwrap().len(),
        CONFIG_FILE_BYTES.max() as u64 + 1
    );
    assert!(!oversized.home.join(".local/state/sr/backups").exists());

    let growing = Fixture::new();
    let original = serde_json::to_vec(&json!({
        "padding": "x".repeat(CONFIG_FILE_BYTES.max() - 32)
    }))
    .unwrap();
    assert!(original.len() < CONFIG_FILE_BYTES.max());
    fs::write(&growing.settings, &original).unwrap();
    for args in [
        vec!["install-hook", "claude"],
        vec!["install-hook", "claude", "--apply"],
    ] {
        let output = growing.run(&args);
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        growing.assert_unchanged_without_backup(&original);
    }
}

#[test]
fn only_one_exact_managed_entry_can_extend_the_hook_runtime_budget() {
    let managed = make_managed_entry(
        &make_command_string(Path::new(env!("CARGO_BIN_EXE_sr"))),
        10,
    );
    let mut variants = Vec::new();
    for (pointer, value) in [
        ("/hooks/0/type", json!("prompt")),
        ("/hooks/0/timeout", json!(u64::MAX)),
        ("/matcher", json!("custom")),
    ] {
        let mut changed = managed.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        variants.push((vec![changed], true));
    }
    let mut mixed = managed.clone();
    mixed["hooks"].as_array_mut().unwrap().push(json!({
        "type": "command", "command": "unrelated-check", "timeout": 1
    }));
    variants.push((vec![mixed], true));
    variants.push((vec![managed.clone(), managed.clone()], true));
    variants.push((vec![managed], false));

    for (entries, should_clamp) in variants {
        let fixture = Fixture::new();
        fs::write(
            &fixture.settings,
            serde_json::to_vec(&json!({
                "hooks": {"UserPromptSubmit": entries}
            }))
            .unwrap(),
        )
        .unwrap();
        let output = fixture.run(&[
            "hook",
            "claude",
            "--offline",
            "--no-persist",
            "--timeout-ms",
            "8000",
        ]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).contains("exceeds installed hook budget"),
            should_clamp,
            "{output:?}",
        );
    }
}
