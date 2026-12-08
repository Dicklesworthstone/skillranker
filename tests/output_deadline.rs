#![cfg(unix)]
//! Real descriptors and subprocesses exercise publication after ranking has
//! finished, including consumers that keep a pipe open without draining it.

mod support;

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::unistd::{pipe, write};
use skillranker::limits::DurationMillis;
use skillranker::runtime::EntryClock;
use skillranker::runtime::output::{OutputWriteKind, write_fd_before_expiry};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

fn clock(total_ms: u64, reserve_ms: u64) -> EntryClock {
    EntryClock::capture_with(
        DurationMillis::new("output_test", total_ms, 10_000).unwrap(),
        DurationMillis::new("output_reserve", reserve_ms, 10_000).unwrap(),
    )
    .unwrap()
}

fn flags(fd: &impl AsFd) -> OFlag {
    OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL).unwrap())
}

/// Fill exactly the available capacity without depending on a platform's
/// pipe size. Keep the reader open, but do not consume until publication ends.
fn filled_pipe() -> (OwnedFd, OwnedFd, usize) {
    let (reader, writer) = pipe().unwrap();
    let original = flags(&writer);
    fcntl(&writer, FcntlArg::F_SETFL(original | OFlag::O_NONBLOCK)).unwrap();
    let block = [b'x'; 4096];
    let mut filled = 0;
    let mut small = false;
    loop {
        match write(&writer, if small { &block[..1] } else { &block }) {
            Ok(count) => filled += count,
            Err(Errno::EAGAIN) if !small => small = true,
            Err(Errno::EAGAIN) => break,
            other => panic!("cannot fill fixture pipe: {other:?}"),
        }
        assert!(filled <= 16 * 1024 * 1024, "unexpected pipe capacity");
    }
    fcntl(&writer, FcntlArg::F_SETFL(original)).unwrap();
    (reader, writer, filled)
}

fn drain(reader: OwnedFd, writer: OwnedFd) -> Vec<u8> {
    drop(writer);
    let mut actual = Vec::new();
    File::from(reader).read_to_end(&mut actual).unwrap();
    actual
}

#[test]
fn a_full_pipe_uses_one_deadline_and_restores_the_inherited_blocking_mode() {
    let (reader, writer, filled) = filled_pipe();
    let original = flags(&writer);
    let alias = writer.try_clone().unwrap();
    let clock = clock(150, 50);
    let started = Instant::now();
    let error = write_fd_before_expiry(&clock, &writer, b"advice\n").unwrap_err();
    assert_eq!(error.kind, OutputWriteKind::Deadline);
    assert_eq!(error.bytes_written, 0);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(flags(&writer), original);
    assert_eq!(
        flags(&alias),
        original,
        "the shared description was restored"
    );
    drop(alias);
    assert_eq!(drain(reader, writer), vec![b'x'; filled]);
}

#[test]
fn an_undrained_partial_write_retains_exact_prefix_and_unknown_delivery() {
    let (reader, writer) = pipe().unwrap();
    let bytes = "an already-rendered recommendation 🦀\n"
        .repeat(100_000)
        .into_bytes();
    let original = flags(&writer);
    let error = write_fd_before_expiry(&clock(150, 50), &writer, &bytes).unwrap_err();
    assert_eq!(error.kind, OutputWriteKind::Deadline);
    assert!(error.bytes_written > 0 && error.bytes_written < bytes.len());
    assert_eq!(flags(&writer), original);
    let actual = drain(reader, writer);
    assert_eq!(actual.len(), error.bytes_written);
    assert_eq!(actual, bytes[..error.bytes_written]);
}

#[test]
fn a_draining_consumer_receives_every_byte_once_and_preserves_flags() {
    let (reader, writer) = pipe().unwrap();
    let original = flags(&writer);
    let reader = std::thread::spawn(move || {
        let mut actual = Vec::new();
        File::from(reader).read_to_end(&mut actual).unwrap();
        actual
    });
    let bytes = "exact JSON bytes, UTF-8 🦀, and one final newline\n"
        .repeat(20_000)
        .into_bytes();
    let written = write_fd_before_expiry(&clock(3_000, 200), &writer, &bytes).unwrap();
    assert_eq!(written, bytes.len());
    assert_eq!(flags(&writer), original);
    drop(writer);
    assert_eq!(reader.join().unwrap(), bytes);
}

#[test]
fn a_preexisting_nonblocking_socket_and_a_broken_pipe_keep_their_flags() {
    let (writer, mut reader) = std::os::unix::net::UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    let original = flags(&writer);
    let bytes = b"one complete envelope\n";
    assert_eq!(
        write_fd_before_expiry(&clock(500, 50), &writer, bytes).unwrap(),
        bytes.len()
    );
    assert_eq!(flags(&writer), original);
    let mut actual = vec![0; bytes.len()];
    reader.read_exact(&mut actual).unwrap();
    assert_eq!(actual, bytes);

    let (reader, writer) = pipe().unwrap();
    drop(reader);
    let original = flags(&writer);
    let error = write_fd_before_expiry(&clock(500, 50), &writer, bytes).unwrap_err();
    assert_eq!(error.kind, OutputWriteKind::Io);
    assert_eq!(error.bytes_written, 0);
    assert_eq!(flags(&writer), original);
}

#[test]
fn publication_can_use_the_cleanup_reserve_but_never_an_expired_clock() {
    let (reader, writer) = pipe().unwrap();
    let clock = clock(1_000, 950);
    std::thread::sleep(Duration::from_millis(60));
    assert!(clock.admit_new_work().is_err());
    assert_eq!(
        write_fd_before_expiry(&clock, &writer, b"ready\n").unwrap(),
        6
    );
    assert_eq!(drain(reader, writer), b"ready\n");

    let (reader, writer) = pipe().unwrap();
    let expired = self::clock(10, 1);
    std::thread::sleep(Duration::from_millis(20));
    let error = write_fd_before_expiry(&expired, &writer, b"late\n").unwrap_err();
    assert_eq!(error.kind, OutputWriteKind::Deadline);
    assert_eq!(error.bytes_written, 0);
    assert!(drain(reader, writer).is_empty());
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::private_store_dir("output-deadline");
        for dir in [
            "workspace/.claude/skills/output-review",
            "home",
            "config/sr",
            "data",
            "cache",
            "ledger",
        ] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(dir))
                .unwrap();
        }
        fs::write(
            root.join("workspace/.claude/skills/output-review/SKILL.md"),
            "---\ndescription: Review the implementation carefully.\n---\nReview the change.\n",
        )
        .unwrap();
        fs::write(
            root.join("config/sr/config.toml"),
            "[hook]\nmode='advisory'\n",
        )
        .unwrap();
        fs::write(
            root.join("workspace/context.json"),
            serde_json::json!({
                "schema_version": 1, "harness": "claude_code", "producer_id": "output-test",
                "workspace_root": root.join("workspace"), "session_id": "output-session",
                "agent_id": "agent", "branch_id": "main", "context_epoch": "epoch-0",
                "current_request": {"event_id": "rank-turn", "text": "Review the change.",
                    "attachments_omitted": false, "essential_attachment_missing": false},
                "events": [], "explicit_skill_references": [], "supplied_loads": []
            })
            .to_string(),
        )
        .unwrap();
        Self { root }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .current_dir(self.root.join("workspace"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn rank(&self) -> Command {
        let mut command = self.command();
        command.args([
            "rank",
            "--context",
            "context.json",
            "--require-skill",
            "output-review",
            "--offline",
            "--no-persist",
            "--json",
            "--timeout-ms",
            "2000",
        ]);
        command
    }

    fn hook_payload(&self, event_id: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "hook_event_name": "UserPromptSubmit", "prompt_id": event_id,
            "prompt": "Please use skill output-review to review this change.",
            "session_id": "hook-output-session", "cwd": self.root.join("workspace"),
            "transcript_path": self.root.join("workspace/transcript.jsonl")
        }))
        .unwrap()
    }

    fn hook(&self) -> Command {
        let mut command = self.command();
        command
            .args([
                "hook",
                "claude",
                "--offline",
                "--no-cache",
                "--timeout-ms",
                "2000",
                "--dir",
            ])
            .arg(self.root.join("ledger"))
            .stdin(Stdio::piped());
        command
    }

    fn hook_exposure(&self, event_id: &str) -> (String, String) {
        rusqlite::Connection::open(
            self.root
                .join("ledger")
                .join(skillranker::storage::LEDGER_FILE),
        )
        .unwrap()
        .query_row(
            "SELECT decision, exposure_state FROM ranking_events WHERE event_id = ?1",
            [event_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }
}

/// A failed regression must also reap its child rather than hang the suite.
fn wait_bounded(child: &mut Child) -> ExitStatus {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= until {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("publication remained blocked beyond the invocation deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn rank_exits_on_an_undrained_stdout_and_the_successful_twin_still_ranks() {
    let fixture = Fixture::new();
    let successful = fixture.rank().output().unwrap();
    assert_eq!(successful.status.code(), Some(0), "{successful:?}");
    let document: serde_json::Value = serde_json::from_slice(&successful.stdout).unwrap();
    assert_eq!(document["decision"], "explicit");
    assert_eq!(document["usage"]["http_attempts"], 0);

    let (reader, writer, filled) = filled_pipe();
    let original = flags(&writer);
    let mut child = fixture
        .rank()
        .stdout(Stdio::from(writer.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let started = Instant::now();
    assert_eq!(wait_bounded(&mut child).code(), Some(6));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "configured rank deadline was lost"
    );
    assert_eq!(flags(&writer), original);
    assert_eq!(
        drain(reader, writer),
        vec![b'x'; filled],
        "no replacement output may be appended"
    );
}

#[test]
fn hook_output_timeout_keeps_delivery_prepared_and_success_records_emission() {
    let fixture = Fixture::new();
    let initialized = fixture
        .command()
        .args(["ledger", "init", "--json", "--dir"])
        .arg(fixture.root.join("ledger"))
        .output()
        .unwrap();
    assert_eq!(initialized.status.code(), Some(0), "{initialized:?}");
    let (reader, writer, filled) = filled_pipe();
    let mut child = fixture
        .hook()
        .stdout(Stdio::from(writer.try_clone().unwrap()))
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&fixture.hook_payload("hook-stalled"))
        .unwrap();
    assert_eq!(
        wait_bounded(&mut child).code(),
        Some(0),
        "hook failures remain nonblocking"
    );
    assert_eq!(drain(reader, writer), vec![b'x'; filled]);
    assert_eq!(
        fixture.hook_exposure("hook-stalled"),
        ("explicit".into(), "prepared".into())
    );

    let mut child = fixture.hook().spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&fixture.hook_payload("hook-delivered"))
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let text = envelope["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("output-review"));
    assert_eq!(output.stdout.last(), Some(&b'\n'));
    assert_eq!(
        fixture.hook_exposure("hook-delivered"),
        ("explicit".into(), "emitted".into())
    );
}

#[test]
fn a_hook_diagnostic_cannot_block_on_a_full_stderr_pipe() {
    let fixture = Fixture::new();
    let (reader, writer, filled) = filled_pipe();
    let mut child = fixture
        .hook()
        .stderr(Stdio::from(writer.try_clone().unwrap()))
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{").unwrap();
    assert_eq!(wait_bounded(&mut child).code(), Some(0));
    assert_eq!(drain(reader, writer), vec![b'x'; filled]);
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    assert!(stdout.is_empty());
}

#[test]
fn a_clamp_warning_uses_the_installed_budget_before_stdin_or_ranking() {
    let fixture = Fixture::new();
    let settings_dir = fixture.root.join("home/.claude");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&settings_dir)
        .unwrap();
    // This could have been installed under an earlier <=1,000 ms policy.
    // Raising today's configured deadline cannot enlarge that outer timeout.
    let managed = skillranker::installer::make_managed_entry(
        &skillranker::installer::make_command_string(std::path::Path::new(env!(
            "CARGO_BIN_EXE_sr"
        ))),
        2,
    );
    fs::write(
        settings_dir.join("settings.json"),
        serde_json::json!({"hooks": {"UserPromptSubmit": [managed]}}).to_string(),
    )
    .unwrap();

    // Prove this fixture is recognized, rather than falling back to 3,000 ms.
    let mut positive = fixture.hook().spawn().unwrap();
    positive.stdin.take().unwrap().write_all(b"{").unwrap();
    let positive = positive.wait_with_output().unwrap();
    assert_eq!(positive.status.code(), Some(0));
    assert!(positive.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&positive.stderr)
            .contains("installed hook budget (1000ms); clamped")
    );

    let (reader, writer, filled) = filled_pipe();
    let started = Instant::now();
    let mut child = fixture
        .hook()
        .stderr(Stdio::from(writer.try_clone().unwrap()))
        .spawn()
        .unwrap();
    // A live input writer makes a nonexistent EOF unable to explain an exit.
    let held_stdin = child.stdin.take().unwrap();
    assert_eq!(wait_bounded(&mut child).code(), Some(0));
    let elapsed = started.elapsed();
    drop(held_stdin);
    assert!(
        elapsed < Duration::from_millis(2_500),
        "the clamp diagnostic consumed the default clock: {elapsed:?}"
    );
    assert_eq!(drain(reader, writer), vec![b'x'; filled]);
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    assert!(stdout.is_empty());
}
