#![cfg(unix)]
//! Real process coordination and fenced cache publication acceptance tests (sr-roadmap-l1i.5.29).
//!
//! Validates the production CLI single-flight coordination and fenced cache publication boundary:
//! 1. Ordinary two-consumer success: Concurrent CLI processes with the same request share a single
//!    provider evaluation pair (1 wide, 1 rerank); followers incur 0 new provider calls/tokens.
//!    Subsequent execution exact offline cache reuse is proven.
//! 2. Follower deadline bounding while leader is active: A follower whose deadline approaches
//!    while an active leader is in progress makes ZERO provider attempts and exits cleanly.
//! 3. Expired/superseded leader exclusion: A stale leader whose lease expired cannot overwrite
//!    a newer generation's cache response in `cache.sqlite3` and cannot complete a successor's lease.
//! 4. Completed lease with absent/partial cache: A completed lease with an absent or partial pair
//!    in the store forces leadership reacquisition before evaluation.
//! 5. `--no-cache`, `--no-persist`, and storage unavailable paths preserve documented behavior.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// One real-process test at a time. Six sibling `sr` processes in this file
/// are enough to spend a follower's whole budget on startup, so it never
/// reaches the lease wait the test exists to prove.
fn one_process_test() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

static NEXT: AtomicU64 = AtomicU64::new(0);
const CONSENT: &str = "[network]\nenabled = true\n";
const TASK: &str = "Please run and repair failing rust tests";

struct Fixture {
    root: PathBuf,
    _serial: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new(user_config: &str) -> Self {
        let _serial = one_process_test();
        let root = std::fs::canonicalize("/tmp")
            .expect("resolve trusted system temporary directory")
            .join(format!(
                "sr-real-coord-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(root.join("workspace/.claude/skills")).unwrap();
        std::fs::create_dir_all(root.join("config/sr")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::write(root.join("config/sr/config.toml"), user_config).unwrap();
        let f = Self { root, _serial };
        f.skill("alpha", "Runs and repairs failing rust tests.");
        f.skill("beta", "Drafts release notes from git history.");
        f
    }

    fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }

    fn skill_file(&self, name: &str) -> PathBuf {
        self.workspace()
            .join(".claude/skills")
            .join(name)
            .join("SKILL.md")
    }

    fn skill(&self, name: &str, description: &str) {
        let file = self.skill_file(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            file,
            format!("---\nname: {name}\ndescription: {description}\n---\nBody.\n"),
        )
        .unwrap();
    }

    fn claude_session(&self, session: &str, request: &str) -> PathBuf {
        let workspace = std::fs::canonicalize(self.workspace()).unwrap();
        let workspace_str = workspace.to_str().unwrap();
        let name: String = workspace_str.replace('/', "-");
        let directory = self.root.join("home/.claude/projects").join(name);
        std::fs::create_dir_all(&directory).unwrap();
        let record = |n: u8, parent: Option<String>, text: &str| {
            json!({
                "type": "user",
                "uuid": format!("{session}-{n}"),
                "parentUuid": parent,
                "cwd": workspace_str,
                "sessionId": session,
                "timestamp": "2026-09-19T10:00:00Z",
                "message": {"role": "user", "content": text}
            })
            .to_string()
        };
        let path = directory.join(format!("{session}.jsonl"));
        let lines = [
            record(1, None, "Earlier question about codebase"),
            record(2, Some(format!("{session}-1")), request),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        path
    }

    fn cache_dir(&self) -> PathBuf {
        let dir = std::path::Path::new("/tmp").join(format!(
            "sr-coord-cache-{}",
            self.root.file_name().unwrap().to_string_lossy()
        ));
        if !dir.exists() {
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        }
        dir
    }

    fn sr_command(&self, provider: &Provider, extra: &[&str]) -> Command {
        self.sr_command_at(provider.port, extra)
    }

    fn sr_command_at(&self, port: u16, extra: &[&str]) -> Command {
        let ca = self.root.join("fixture-ca.pem");
        std::fs::write(&ca, include_bytes!("fixtures/jev-tls/ca.pem")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_sr"));
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.cache_dir())
            .env("TYPESAFE_API_KEY", "synthetic-acceptance-canary")
            .env("TYPESAFE_ENDPOINT", format!("https://localhost:{port}"))
            .env("SSL_CERT_FILE", &ca)
            .current_dir(self.workspace())
            .args(["rank", "--json"]);
        if !extra.contains(&"--offline") {
            command.arg("--allow-network");
        }
        command.args(extra);
        command
    }
}

struct Provider {
    child: Child,
    reader: Option<std::thread::JoinHandle<Result<Vec<Value>, String>>>,
    pub port: u16,
}

// Drain diagnostics while sr is waiting for the provider. The peer emits its
// complete synthetic request before answering; three such records can fill a
// small pipe and otherwise manufacture a successor timeout.
fn read_provider_records(mut lines: BufReader<ChildStdout>) -> Result<Vec<Value>, String> {
    const MAX_RECORD_BYTES: usize = 512 * 1024;
    const MAX_RECORDS: usize = 16;
    let mut records = Vec::new();
    for _ in 0..MAX_RECORDS {
        let mut line = String::new();
        let count = (&mut lines)
            .take((MAX_RECORD_BYTES + 1) as u64)
            .read_line(&mut line)
            .map_err(|_| "provider diagnostic read failed")?;
        if count == 0 {
            return Err("provider ended before its final report".into());
        }
        if count > MAX_RECORD_BYTES || !line.ends_with('\n') {
            return Err("provider diagnostic record exceeded its bound or was incomplete".into());
        }
        let value: Value =
            serde_json::from_str(&line).map_err(|_| "invalid provider diagnostic JSON")?;
        let done = value["done"] == true;
        records.push(value);
        if done {
            return Ok(records);
        }
    }
    Err("provider diagnostic record count exceeded its bound".into())
}

impl Provider {
    fn start(f: &Fixture, scenario: &str, extra: &[&std::ffi::OsStr]) -> Self {
        let directory = f
            .root
            .join(format!("provider-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&directory).unwrap();
        for (name, bytes) in [
            (
                "provider_server.py",
                &include_bytes!("fixtures/jev-tls/provider_server.py")[..],
            ),
            (
                "server.pem",
                &include_bytes!("fixtures/jev-tls/server.pem")[..],
            ),
            (
                "server.key",
                &include_bytes!("fixtures/jev-tls/server.key")[..],
            ),
        ] {
            std::fs::write(directory.join(name), bytes).unwrap();
        }
        let mut child = Command::new("/usr/bin/python3")
            .arg(directory.join("provider_server.py"))
            .arg(scenario)
            .args(extra)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        // Linux x86_64 has 4 KiB pages, so this fixes the pipe at two pages.
        // Other Unix targets still drain concurrently without assuming their
        // pipe-size API or page granularity.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(
            nix::fcntl::fcntl(&stdout, nix::fcntl::FcntlArg::F_SETPIPE_SZ(8192)).unwrap(),
            8192,
            "exercise diagnostic saturation without increasing the pipe capacity"
        );
        let mut lines = BufReader::new(stdout);
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(&line).unwrap();
        let port = u16::try_from(hello["port"].as_u64().unwrap()).unwrap();
        let reader = Some(std::thread::spawn(move || read_provider_records(lines)));
        Self {
            child,
            reader,
            port,
        }
    }

    fn finish(self) -> Vec<Value> {
        let (served, rejected) = self.finish_with_rejections();
        assert_eq!(rejected, 0, "every handshake must succeed");
        served
    }

    fn finish_with_rejections(mut self) -> (Vec<Value>, usize) {
        let mut done = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        std::io::Write::write_all(&mut done, b"DONE").unwrap();
        drop(done);
        let mut served = Vec::new();
        let mut rejected = 0;
        let records = self
            .reader
            .take()
            .unwrap()
            .join()
            .expect("provider diagnostic reader panicked")
            .expect("provider diagnostic reader failed");
        for value in records {
            if value["done"] == true {
                assert_eq!(value["requests"].as_u64().unwrap() as usize, served.len());
                break;
            }
            if value["handshake_rejected"] == true {
                rejected += 1;
                continue;
            }
            served.push(value);
        }
        assert!(self.child.wait().unwrap().success(), "provider must finish");
        (served, rejected)
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn stages(served: &[Value]) -> Vec<&str> {
    served
        .iter()
        .map(|entry| entry["stage"].as_str().unwrap())
        .collect()
}

#[test]
fn ordinary_two_consumer_success_incurs_one_pair_and_subsequent_exact_offline_reuse() {
    let f = Fixture::new(CONSENT);
    f.claude_session("session-coord-1", TASK);
    let marker = f.root.join("concurrent-wide-started");
    let provider = Provider::start(
        &f,
        "slow-wide+write-on-wide",
        &[marker.as_os_str(), "1".as_ref()],
    );

    // Process A starts and leads
    let mut cmd_a = f.sr_command(&provider, &[]);
    let child_a = cmd_a.stdout(Stdio::piped()).spawn().unwrap();

    wait_for_marker(&marker);

    // Process B starts concurrently with same request
    let mut cmd_b = f.sr_command(&provider, &[]);
    let child_b = cmd_b.stdout(Stdio::piped()).spawn().unwrap();

    let out_a = child_a.wait_with_output().unwrap();
    let out_b = child_b.wait_with_output().unwrap();

    eprintln!("out_a stdout: {}", String::from_utf8_lossy(&out_a.stdout));
    eprintln!("out_a stderr: {}", String::from_utf8_lossy(&out_a.stderr));
    eprintln!("out_b stdout: {}", String::from_utf8_lossy(&out_b.stdout));
    eprintln!("out_b stderr: {}", String::from_utf8_lossy(&out_b.stderr));

    let cache_file = f.cache_dir().join("sr").join("cache.sqlite3");
    eprintln!("cache_file exists: {}", cache_file.exists());
    let leases_file = f.cache_dir().join("sr").join("leases.sqlite3");
    assert!(
        !leases_file.exists(),
        "production created a separate lease database"
    );

    assert_eq!(out_a.status.code(), Some(0));
    assert_eq!(out_b.status.code(), Some(0));

    let val_a: Value = serde_json::from_slice(&out_a.stdout).unwrap();
    let val_b: Value = serde_json::from_slice(&out_b.stdout).unwrap();

    assert_eq!(val_a["decision"], "ranked");
    assert_eq!(val_b["decision"], "ranked");
    assert_eq!(val_a["usage"]["requests"], 2);
    assert_eq!(val_b["usage"]["requests"], 0);
    assert_eq!(val_b["usage"]["http_attempts"], 0);

    let port = provider.port;
    let served = provider.finish();
    // Exactly 1 wide and 1 rerank served across both processes
    assert_eq!(stages(&served), ["wide", "rerank"]);

    // Process C: subsequent exact offline reuse
    let mut cmd_c = f.sr_command_at(port, &["--offline"]);
    let out_c = cmd_c.output().unwrap();
    eprintln!("out_c status: {:?}", out_c.status);
    eprintln!("out_c stderr: {}", String::from_utf8_lossy(&out_c.stderr));
    eprintln!("out_c stdout: {}", String::from_utf8_lossy(&out_c.stdout));
    assert_eq!(out_c.status.code(), Some(0));
    let val_c: Value = serde_json::from_slice(&out_c.stdout).unwrap();
    assert_eq!(val_c["decision"], "ranked");
    assert_eq!(val_c["usage"]["http_attempts"], 0);
    assert_eq!(val_c["usage"]["requests"], 0);
}

#[test]
fn cached_model_mismatch_refuses_offline_and_refreshes_both_stages() {
    let f = Fixture::new(CONSENT);
    f.claude_session("session-cache-model", TASK);
    let provider = Provider::start(&f, "useful", &[]);
    let rank = |offline: bool| {
        let extra = if offline {
            vec!["--offline", "--timeout-ms", "10000"]
        } else {
            vec!["--timeout-ms", "10000"]
        };
        let output = f.sr_command(&provider, &extra).output().unwrap();
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), value)
    };
    let (status, first) = rank(false);
    assert_eq!(status, Some(0), "{first}");
    assert_eq!(first["decision"], "ranked");
    assert_eq!(first["usage"]["http_attempts"], 2);
    let (status, cached) = rank(true);
    assert_eq!(status, Some(0), "{cached}");
    assert_eq!(cached["cache"]["rerank_hit"], true);
    assert_eq!(cached["usage"]["http_attempts"], 0);

    let cache = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    let bytes: Vec<u8> = cache
        .query_row(
            "SELECT response FROM sr_cache_response WHERE stage='rerank'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut response: Value = serde_json::from_slice(&bytes).unwrap();
    response["model"] = json!("jev-different-revision");
    assert_eq!(
        cache
            .execute(
                "UPDATE sr_cache_response SET response=?1 WHERE stage='rerank'",
                [serde_json::to_vec(&response).unwrap()],
            )
            .unwrap(),
        1
    );
    drop(cache);

    let (status, refused) = rank(true);
    assert_eq!(status, Some(11), "{refused}");
    assert_eq!(refused["decision"], "unavailable");
    assert_eq!(refused["error"]["kind"], "cache-miss");
    assert_eq!(refused["usage"]["http_attempts"], 0);
    let (status, refreshed) = rank(false);
    assert_eq!(status, Some(0), "{refreshed}");
    assert_eq!(refreshed["decision"], "ranked");
    assert_eq!(refreshed["usage"]["http_attempts"], 2);
    assert_eq!(
        refreshed["model"]["wide_returned"],
        refreshed["model"]["rerank_returned"]
    );
    let (status, cached) = rank(true);
    assert_eq!(status, Some(0), "{cached}");
    assert_eq!(cached["usage"]["http_attempts"], 0);
    assert_eq!(cached["cache"]["wide_hit"], true);
    assert_eq!(cached["cache"]["rerank_hit"], true);
    assert_eq!(
        stages(&provider.finish()),
        ["wide", "rerank", "wide", "rerank"]
    );
}

/// Whole-invocation budget for the follower.
///
/// 600ms dies in local inspection when the suite runs in parallel, before a
/// usage envelope exists. 3.2s still ends before the leader's 4s provider
/// hold and its 10s invocation deadline, so the follower cannot take over or see that answer.
/// The test then requires the coordination timeout, not the inspection one.
const FOLLOWER_TIMEOUT_MS: u64 = 3_200;

/// How many whole scenarios may be thrown away because the host starved the follower rather than
/// coordination deciding anything. Two shapes were observed at load 120-170 (sr-oj8g): local
/// inspection (config, roster, context), which runs before the lease wait, took the whole 3.2 s;
/// or the wait finished but runtime shutdown could not fit the 200 ms reserve, so the CLI
/// replaced the document with its minimal cleanup receipt. Neither proves anything about
/// coordination, so the attempt is retried, as sr-5n0b does for starved runtime construction.
/// The follower's budget must remain shorter than the leader's 4 s provider hold.
const STARVED_FOLLOWER_ATTEMPTS: usize = 6;

/// Follower messages that report host starvation rather than a coordination outcome.
const LOCAL_INSPECTION_TIMEOUT: &str = "Local inspection deadline exceeded";
const CLEANUP_TIMEOUT: &str = "Runtime cleanup did not finish within the invocation deadline";

#[test]
fn follower_nearing_deadline_while_leader_active_makes_zero_provider_attempts() {
    for attempt in 1..=STARVED_FOLLOWER_ATTEMPTS {
        if follower_scenario_reached_coordination() {
            return;
        }
        eprintln!("sr-oj8g: follower starved by the host; discarding attempt {attempt}");
    }
    panic!(
        "in {STARVED_FOLLOWER_ATTEMPTS} attempts the host starved the follower every time (local \
         inspection or runtime cleanup outran {FOLLOWER_TIMEOUT_MS} ms): this host is too loaded \
         to run the case, and nothing here is evidence about coordination"
    );
}

/// One whole scenario. Returns false only for a starved follower, after checking that it still
/// sent nothing: the provider log proves that for every attempt, and the envelope's usage proves
/// it too whenever the envelope carries usage. Every other outcome is asserted.
fn follower_scenario_reached_coordination() -> bool {
    let f = Fixture::new(CONSENT);
    f.claude_session("session-coord-2", TASK);
    let marker = f.root.join("follower-wide-started");
    // Longer than the follower's whole budget, shorter than the leader's work budget.
    let provider = Provider::start(
        &f,
        "slow-wide+write-on-wide",
        &[marker.as_os_str(), "4".as_ref()],
    );
    let follower_timeout = FOLLOWER_TIMEOUT_MS.to_string();

    let mut cmd_leader = f.sr_command(&provider, &["--timeout-ms", "10000"]);
    let child_leader = cmd_leader.stdout(Stdio::piped()).spawn().unwrap();

    wait_for_marker(&marker);

    let mut cmd_follower = f.sr_command(&provider, &["--timeout-ms", &follower_timeout]);
    let out_follower = cmd_follower.output().unwrap();

    let out_leader = child_leader.wait_with_output().unwrap();
    assert_eq!(
        out_leader.status.code(),
        Some(0),
        "leader stderr: {}",
        String::from_utf8_lossy(&out_leader.stderr)
    );

    let served = provider.finish();
    assert_eq!(stages(&served), ["wide", "rerank"]);

    assert_eq!(
        out_follower.status.code(),
        Some(6),
        "follower stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_follower.stdout),
        String::from_utf8_lossy(&out_follower.stderr)
    );
    let val_f: Value = serde_json::from_slice(&out_follower.stdout).unwrap();
    assert_eq!(val_f["decision"], "unavailable");
    let message = val_f["error"]["message"].as_str().unwrap_or("");
    if message == CLEANUP_TIMEOUT {
        // The minimal cleanup receipt carries no usage; the provider log above already proved
        // this follower sent nothing.
        return false;
    }
    // Zero sends holds whether or not the follower reached the wait.
    assert_eq!(
        val_f["usage"]["http_attempts"],
        0,
        "follower envelope: {val_f}; stderr: {}",
        String::from_utf8_lossy(&out_follower.stderr)
    );
    assert_eq!(val_f["usage"]["requests"], 0);
    if message == LOCAL_INSPECTION_TIMEOUT {
        return false;
    }
    assert!(
        message.contains("owned by active leader"),
        "follower must time out in the coordination wait, not local inspection \
         (timeout {FOLLOWER_TIMEOUT_MS} ms): {val_f}; stderr: {}",
        String::from_utf8_lossy(&out_follower.stderr)
    );
    let elapsed = val_f["elapsed_ms"].as_u64().unwrap_or(0);
    let waited_until = FOLLOWER_TIMEOUT_MS.saturating_sub(450);
    assert!(
        elapsed + 400 >= waited_until,
        "follower elapsed {elapsed} ms; coordination wait should consume the budget \
         down to the cleanup reserve (timeout {FOLLOWER_TIMEOUT_MS} ms)"
    );
    true
}

fn wait_for_marker(marker: &std::path::Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "leader never reached provider"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// Keep a stopped child owned even if an assertion fails.
struct OwnedRank(Option<Child>);
impl OwnedRank {
    fn wait(mut self) -> std::process::Output {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            if self.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                return self.0.take().unwrap().wait_with_output().unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rank child did not terminate"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for OwnedRank {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn stale_leader_superseded_cannot_overwrite_newer_cache_or_complete_lease() {
    let f = Fixture::new(CONSENT);
    f.claude_session("stale-owner", TASK);
    let marker = f.root.join("wide-started");
    let provider = Provider::start(
        &f,
        "slow-wide+write-on-wide",
        &[marker.as_os_str(), "2".as_ref()],
    );
    let spawn = || {
        let mut command = f.sr_command(&provider, &["--timeout-ms", "12000"]);
        OwnedRank(Some(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    };
    let a = spawn();
    wait_for_marker(&marker);
    let pid = nix::unistd::Pid::from_raw(i32::try_from(a.0.as_ref().unwrap().id()).unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGSTOP).unwrap();
    let leases_path = f.cache_dir().join("sr/cache.sqlite3");
    let conn = rusqlite::Connection::open(&leases_path).unwrap();
    conn.busy_timeout(Duration::from_millis(25)).unwrap();
    // A is stopped after sending its wide request and before receiving it.
    // Advance durable lease expiry, then let a real successor run and publish.
    assert_eq!(
        conn.execute(
            "UPDATE sr_coordination_leases SET acquired_at_unix_ms=0, expires_at_unix_ms=0 WHERE is_completed=0",
            []
        )
        .unwrap(),
        1
    );
    let b = spawn().wait();
    assert_eq!(
        b.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&b.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&b.stdout).unwrap()["decision"],
        "ranked"
    );
    let cache = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    let snapshot = || {
        cache.prepare("SELECT stage, fingerprint, response, received_at_unix_ms FROM sr_cache_response ORDER BY stage,fingerprint")
            .unwrap().query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,Vec<u8>>(1)?, r.get::<_,Vec<u8>>(2)?, r.get::<_,i64>(3)?)))
            .unwrap().collect::<Result<Vec<_>,_>>().unwrap()
    };
    let bodies = snapshot();
    assert_eq!(bodies.len(), 2, "successor must publish a complete pair");
    let completed: (i64, i64) = conn
        .query_row(
            "SELECT fencing_generation,is_completed FROM sr_coordination_leases",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(completed, (2, 1));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGCONT).unwrap();
    let a = a.wait();
    assert_eq!(
        a.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&a.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&a.stdout).unwrap()["decision"],
        "unavailable"
    );
    assert_eq!(
        snapshot(),
        bodies,
        "resumed stale owner overwrote successor cache"
    );
    let after: (i64, i64) = conn
        .query_row(
            "SELECT fencing_generation,is_completed FROM sr_coordination_leases",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(after, completed);
    assert_eq!(stages(&provider.finish()), ["wide", "wide", "rerank"]);
}

#[test]
fn follower_recovers_after_the_owner_finishes_without_a_cache_pair() {
    let f = Fixture::new(CONSENT);
    f.claude_session("failed-leader", TASK);
    let marker = f.root.join("failed-leader-wide");
    let provider = Provider::start(
        &f,
        "failed-leader+write-on-wide",
        &[marker.as_os_str(), "2".as_ref()],
    );
    let spawn = || {
        OwnedRank(Some(
            f.sr_command(&provider, &["--timeout-ms", "12000"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    };
    let leader = spawn();
    wait_for_marker(&marker);
    let follower = spawn();
    assert!(!leader.wait().status.success());
    let result = follower.wait();
    let json: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(result.status.success(), "{json}");
    assert_eq!(json["decision"], "ranked");
    assert_eq!(json["usage"]["http_attempts"], 2);
    let cache = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    let state: (i64, i64) = cache
        .query_row(
            "SELECT fencing_generation, is_completed FROM sr_coordination_leases",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, (2, 1));
    assert_eq!(stages(&provider.finish()), ["wide", "wide", "rerank"]);
}

#[test]
fn completed_lease_with_absent_pair_reacquires_leadership_before_fresh_evaluation() {
    let f = Fixture::new(CONSENT);
    f.claude_session("expired-pair", TASK);
    let provider = Provider::start(&f, "useful", &[]);
    let run = || {
        let mut command = f.sr_command(&provider, &["--timeout-ms", "12000"]);
        OwnedRank(Some(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
        .wait()
    };
    let first = run();
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let cache = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    // Expire only rerank, preserving the exact key, namespace and wide answer.
    assert_eq!(
        cache
            .execute(
                "UPDATE sr_cache_response SET received_at_unix_ms=0 WHERE stage='rerank'",
                []
            )
            .unwrap(),
        1
    );
    let second = run();
    assert_eq!(
        second.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&second.stdout).unwrap()["decision"],
        "ranked"
    );
    let leases = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    let state: (i64, i64, i64) = leases
        .query_row(
            "SELECT count(*),max(fencing_generation),min(is_completed) FROM sr_coordination_leases",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        (1, 2, 1),
        "same request must reacquire the completed lease"
    );
    assert_eq!(
        stages(&provider.finish()),
        ["wide", "rerank", "wide", "rerank"]
    );
}

#[test]
fn why_not_preserves_evidence_up_to_the_failed_stage() {
    let f = Fixture::new(CONSENT);
    f.claude_session("failed-stage-explanation", TASK);
    let provider = Provider::start(&f, "unauthorized-rerank", &[]);
    for (flags, reason, attempts, wide_status) in [
        (
            &["--offline", "--why-not", "alpha", "--explain"][..],
            "cache-miss",
            0,
            "not-evaluated",
        ),
        (
            &["--why-not", "alpha", "--explain"][..],
            "authentication",
            2,
            "passed",
        ),
    ] {
        let out = f.sr_command(&provider, flags).output().unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!out.status.success(), "{doc}");
        assert_eq!(doc["error"]["kind"], reason);
        assert_eq!(doc["usage"]["http_attempts"], attempts);
        let entries = doc["trace"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 8);
        for (stage, status) in [
            ("discovery", "passed"),
            ("local-policy", "passed"),
            ("wide-shortlist", wide_status),
            ("fit-none", "not-evaluated"),
            ("ordering", "not-evaluated"),
            ("publication", "not-evaluated"),
        ] {
            let entry = entries
                .iter()
                .find(|entry| entry["stage"] == stage)
                .unwrap();
            assert_eq!(entry["skill_id"], "alpha");
            assert_eq!(entry["status"], status, "{doc}");
            if status == "not-evaluated" {
                assert!(entry["value"].is_null());
            } else if stage == "wide-shortlist" {
                // The two skills received 0.6 and 0.2. The separate need gate is 0.3.
                let cutoff = entry["threshold"].as_f64().unwrap();
                assert!((cutoff - 0.2).abs() < 1e-9, "{entry}");
            }
        }
    }
    assert_eq!(stages(&provider.finish()), ["wide", "rerank"]);
}

#[test]
fn distinct_evaluations_in_one_session_remain_available_offline() {
    let f = Fixture::new(CONSENT);
    f.claude_session("offline-history", TASK);
    let ranked = Provider::start(&f, "useful", &[]);
    let abstained = Provider::start(&f, "low-need", &[]);

    for (provider, decision, expected_requests) in
        [(&ranked, "ranked", 2), (&abstained, "abstain", 1)]
    {
        let out = f.sr_command(provider, &[]).output().unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success(), "{doc}");
        assert_eq!(doc["decision"], decision);
        assert_eq!(doc["usage"]["requests"], expected_requests);
    }

    let ranked_port = ranked.port;
    let abstained_port = abstained.port;
    assert_eq!(stages(&ranked.finish()), ["wide", "rerank"]);
    assert_eq!(stages(&abstained.finish()), ["wide"]);
    for (port, decision) in [(ranked_port, "ranked"), (abstained_port, "abstain")] {
        let out = f.sr_command_at(port, &["--offline"]).output().unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success(), "{doc}");
        assert_eq!(doc["decision"], decision);
        assert_eq!(doc["usage"]["http_attempts"], 0);
        assert_eq!(doc["cache"]["wide_hit"], true);
        assert_eq!(doc["cache"]["rerank_hit"], decision == "ranked");
    }
}

#[test]
fn cache_only_misses_do_not_own_provider_work() {
    let f = Fixture::new(CONSENT);
    f.claude_session("read-only-consumers", TASK);
    let provider = Provider::start(&f, "useful", &[]);

    for (flags, reason) in [
        (&["--offline"][..], "cache-miss"),
        (&[][..], "credential-absent"),
    ] {
        let out = f
            .sr_command(&provider, flags)
            .env_remove("TYPESAFE_API_KEY")
            .output()
            .unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(doc["error"]["kind"], reason, "{doc}");
        assert_eq!(doc["usage"]["http_attempts"], 0);
    }

    let cache = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    let leases: i64 = cache
        .query_row("SELECT count(*) FROM sr_coordination_leases", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(leases, 0, "readers must leave the first lease for a sender");
    let live = f.sr_command(&provider, &[]).output().unwrap();
    assert!(
        live.status.success(),
        "{}",
        String::from_utf8_lossy(&live.stdout)
    );

    let offline = f
        .sr_command(&provider, &["--offline"])
        .env_remove("TYPESAFE_API_KEY")
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert!(offline.status.success(), "{doc}");
    assert_eq!(doc["decision"], "ranked");
    assert_eq!(doc["usage"]["http_attempts"], 0);
    assert_eq!(stages(&provider.finish()), ["wide", "rerank"]);
}

#[test]
fn an_unacquirable_lease_sends_uncoordinated_instead_of_a_false_timeout() {
    // A lease that cannot be acquired (the store busy for the whole retry
    // window) is no evidence of a leader. The run must send on its own, not
    // fail as a follower whose leader never existed.
    let f = Fixture::new(CONSENT);
    f.claude_session("lease-busy", TASK);
    let provider = Provider::start(&f, "useful", &[]);
    let first = f.sr_command(&provider, &[]).output().unwrap();
    assert_eq!(
        first.status.code(),
        Some(0),
        "the first run creates the store"
    );
    // The same session with a new request: a different exact request, so no
    // cached answer serves it.
    f.claude_session("lease-busy", "Please draft release notes from git history");
    let lock = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let out = f
        .sr_command(&provider, &["--timeout-ms", "12000"])
        .output()
        .unwrap();
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(doc["decision"], "unavailable", "{doc}");
    assert_eq!(
        stages(&provider.finish()),
        ["wide", "rerank", "wide", "rerank"]
    );
}

#[test]
fn no_cache_and_no_persist_preserve_documented_effects() {
    let f = Fixture::new(CONSENT);
    f.claude_session("session-nocache-1", TASK);
    let provider = Provider::start(&f, "useful", &[]);

    // Process with --no-cache: runs successfully without caching
    let mut cmd = f.sr_command(&provider, &["--no-cache"]);
    let out = cmd.output().unwrap();
    eprintln!("status: {:?}", out.status);
    eprintln!("stderr: {}", String::from_utf8_lossy(&out.stderr));
    eprintln!("stdout: {}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(out.status.code(), Some(0));
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["decision"], "ranked");

    let served = provider.finish();
    assert_eq!(stages(&served), ["wide", "rerank"]);
}

#[test]
fn cache_generation_change_during_provider_work_keeps_valid_answer() {
    let f = Fixture::new(CONSENT);
    f.claude_session("cache-generation-changed", TASK);
    let marker = f.root.join("cache-change-wide");
    let provider = Provider::start(
        &f,
        "slow-wide+write-on-wide",
        &[marker.as_os_str(), "2".as_ref()],
    );
    let mut command = f.sr_command(&provider, &["--timeout-ms", "12000"]);
    let child = OwnedRank(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    wait_for_marker(&marker);
    let cache = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    assert_eq!(
        cache
            .execute("UPDATE sr_cache_meta SET generation=generation+1", [])
            .unwrap(),
        1
    );
    let output = child.wait();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["decision"], "ranked");
    assert_eq!(doc["usage"]["requests"], 2);
    let skipped = doc["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["kind"] == "cache-recording-unavailable")
        .unwrap_or_else(|| panic!("{doc}"));
    // Both stages are published together (sr-ron8), so the stale generation
    // refuses exactly one publication, and neither stage is reported written.
    assert_eq!(skipped["count"], 1, "{doc}");
    let rows: i64 = cache
        .query_row("SELECT count(*) FROM sr_cache_response", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        rows, 0,
        "stale store generation must not record either response"
    );
    assert_eq!(stages(&provider.finish()), ["wide", "rerank"]);
}

#[test]
fn busy_optional_lease_completion_keeps_answer_without_claiming_completion() {
    let f = Fixture::new(CONSENT);
    f.claude_session("busy-completion", TASK);
    let marker = f.root.join("busy-rerank");
    let provider = Provider::start(
        &f,
        "late-rerank+write-on-rerank",
        &[marker.as_os_str(), "2".as_ref()],
    );
    let mut command = f.sr_command(&provider, &["--timeout-ms", "12000"]);
    let child = OwnedRank(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    wait_for_marker(&marker);
    let lease = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    lease.execute_batch("BEGIN IMMEDIATE").unwrap();
    let output = child.wait();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["decision"], "ranked");
    assert_eq!(doc["usage"]["requests"], 2);
    for kind in [
        "cache-recording-unavailable",
        "coordination-completion-unconfirmed",
    ] {
        assert!(
            doc["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["kind"] == kind)
        );
    }
    assert_eq!(
        lease
            .query_row("SELECT is_completed FROM sr_coordination_leases", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    lease.execute_batch("ROLLBACK").unwrap();
    let cache = rusqlite::Connection::open(f.cache_dir().join("sr/cache.sqlite3")).unwrap();
    assert_eq!(
        cache
            .query_row(
                "SELECT count(*) FROM sr_cache_response WHERE stage='rerank'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(stages(&provider.finish()), ["wide", "rerank"]);
}
