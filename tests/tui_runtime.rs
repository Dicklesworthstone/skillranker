#![cfg(all(feature = "tui", unix))]
//! Exercise the real CLI in a controlling PTY, with stdout kept on a separate
//! pipe. The assertions observe termios and process lifetime rather than trusting
//! a reported cleanup flag or a scripted model transition.

mod support;

use skillranker::runtime::ProcessInvocation;
use skillranker::storage::ledger::*;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn controlling_terminal_keys_refresh_resize_and_signals_restore_real_modes() {
    let directory = support::private_store_dir("tui-real-terminal");
    let invocation = ProcessInvocation::enter().unwrap();
    let cx = invocation.request_cx().unwrap();
    let location = LedgerLocation::Directory(directory.clone());
    init_ledger(&invocation, &cx, location.clone()).unwrap();
    let LedgerOpen::Ready(mut store) =
        open_ledger(&invocation, &cx, LedgerAccess::ExistingOnly, location).unwrap()
    else {
        panic!("fixture ledger was not ready")
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let snapshot = NewRosterSnapshot {
        snapshot_id: "tui-recorded-snapshot".into(),
        workspace_root: "/synthetic/tui-workspace".into(),
        adapter: "normalized".into(),
        total_candidates: 1,
        eligible_candidates: 1,
        membership_coverage: MembershipCoverage::Complete,
        members_json: serde_json::to_string(&vec![SnapshotMember {
            aliases: Vec::new(),
            skill_id: "tui-recorded-skill".into(),
            invocation_name: Some("recorded-skill".into()),
            content_hash: Some("a".repeat(64)),
            source: "project".into(),
            eligible: true,
            exclusion_reason: None,
        }])
        .unwrap(),
        created_at_unix_ms: now,
    };
    let event = NewRankingEvent {
        event_id: "tui-recorded-event".into(),
        verified_delivery_key: None,
        workspace_root: snapshot.workspace_root.clone(),
        session_id: "tui-recorded-session".into(),
        agent_branch: "main".into(),
        mode_channel: "cli".into(),
        policy_version: "v1".into(),
        schema_version: 1,
        decision: DecisionKind::Ranked,
        reason: "eligible".into(),
        exposure_state: ExposureState::Emitted,
        elapsed_ms: 10,
        created_at_unix_ms: now,
        input_tokens: None,
        output_tokens: None,
        snapshot_id: Some(snapshot.snapshot_id.clone()),
    };
    let candidate = NewRankingCandidate {
        event_id: event.event_id.clone(),
        stage: CandidateStage::Rerank,
        skill_id: "tui-recorded-skill".into(),
        skill_version: "a".repeat(64),
        raw_probability: Some(0.8),
        normalized_probability: Some(0.8),
        fit_score: Some(0.9),
        rank_score: Some(1.0),
        rank_position: Some(1),
        excluded: false,
        exclusion_reason: None,
    };
    let stamp = store.stamp();
    store
        .record_ranking_event(
            invocation.clock(),
            &cx,
            &event,
            &[candidate],
            Some(&snapshot),
            stamp,
        )
        .unwrap();
    let database = store.database_path().to_path_buf();
    drop(store);
    assert!(invocation.shutdown());

    let output = Command::new("python3")
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .args([
            "-c",
            PTY_CHECK,
            env!("CARGO_BIN_EXE_sr"),
            directory.to_str().unwrap(),
            database.to_str().unwrap(),
        ])
        .output()
        .expect("run Python's POSIX PTY integration check");
    assert!(
        output.status.success(),
        "PTY check failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const PTY_CHECK: &str = r#"
import fcntl, json, os, select, signal, sqlite3, struct, sys, termios, time

binary, directory, database = sys.argv[1:]

def append_event(event_id, decision='ranked', branch='main', timestamp=None):
    if timestamp is None:
        timestamp = int(time.time() * 1000)
    with sqlite3.connect(database, timeout=0.1) as connection:
        connection.execute('PRAGMA foreign_keys = ON')
        inserted = connection.execute('''
            INSERT INTO ranking_events (
                event_id, workspace_root, session_id, agent_branch, mode_channel,
                policy_version, schema_version, decision, reason, exposure_state,
                elapsed_ms, created_at_unix_ms, snapshot_id
            ) SELECT ?, workspace_root, session_id, ?, mode_channel,
                     policy_version, schema_version, ?, 'refreshed-history', exposure_state,
                     elapsed_ms, ?, snapshot_id
              FROM ranking_events WHERE event_id = 'tui-recorded-event'
        ''', (event_id, branch, decision, timestamp))
        assert inserted.rowcount == 1, 'fixture event was not copied'
        connection.execute('''
            INSERT INTO ranking_candidates (
                event_id, stage, skill_id, skill_version, raw_probability,
                normalized_probability, fit_score, rank_score, rank_position,
                excluded, exclusion_reason
            ) SELECT ?, stage, skill_id, skill_version, raw_probability,
                     normalized_probability, fit_score, rank_score, rank_position,
                     excluded, exclusion_reason
              FROM ranking_candidates WHERE event_id = 'tui-recorded-event'
        ''', (event_id,))

def run_case(mode):
    master, slave = os.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 14, 100, 0, 0))
    before = termios.tcgetattr(slave)
    out_r, out_w = os.pipe()
    err_r, err_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        os.dup2(slave, 0)
        os.dup2(out_w, 1)
        os.dup2(err_w, 2)
        for fd in (master, slave, out_r, out_w, err_r, err_w):
            if fd > 2:
                os.close(fd)
        os.execv(binary, [binary, 'tui', '--dir', directory,
                         '--event', 'tui-recorded-event', '--json'])
    os.close(out_w)
    os.close(err_w)
    buffers = {master: bytearray(), out_r: bytearray(), err_r: bytearray()}
    for fd in buffers:
        os.set_blocking(fd, False)
    status = None
    def pump(timeout=0.05):
        ready, _, _ = select.select(list(buffers), [], [], timeout)
        for fd in ready:
            try:
                data = os.read(fd, 65536)
            except (BlockingIOError, OSError):
                continue
            buffers[fd].extend(data)
            assert len(buffers[fd]) <= 2 * 1024 * 1024, 'unbounded terminal output'
    def wait_until(predicate, seconds=8):
        end = time.monotonic() + seconds
        while not predicate():
            assert time.monotonic() < end, (mode, 'wait expired', bytes(buffers[err_r]))
            pump()
    try:
        wait_until(lambda: b'SkillRanker' in buffers[master])
        raw = termios.tcgetattr(slave)
        assert not raw[3] & termios.ICANON, 'real session never entered raw mode'
        assert not buffers[out_r], 'terminal rendering contaminated stdout'
        # These records must postdate the initial invocation's clock. A refresh
        # that reuses that old wall clock will incorrectly hide every update.
        time.sleep(0.02)
        if mode == 'watch':
            stamp = int(time.time() * 1000)
            append_event('watch-updated', timestamp=stamp)
            append_event('foreign-newer', branch='different-branch', timestamp=stamp + 1)
            os.write(master, b'w')
            start = time.monotonic()
            while time.monotonic() - start < 3.2:
                pump()
            assert os.waitpid(pid, os.WNOHANG) == (0, 0), 'TUI exited at the rank deadline'
            assert b'gen=2' not in buffers[master], 'watch refreshed before its five-second floor'
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 4, 23, 0, 0))
            os.write(master, b'e')
            while time.monotonic() - start < 5.4:
                pump()
            # Restore room for the footer, then acknowledge the watch refresh
            # and explicit reload separately. Arbitrary pending render bytes
            # cannot establish that the reload completed before quit.
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 14, 100, 0, 0))
            wait_until(lambda: b'[gen=2]' in buffers[master])
            os.write(master, b'r')
            wait_until(lambda: b'[gen=3]' in buffers[master])
            os.write(master, b'q')
        elif mode in ('select', 'coalesce'):
            append_event(mode + '-updated')
            os.write(master, b'r1' if mode == 'select' else b'rrr1')
        elif mode == 'abstain':
            append_event('abstain-updated', decision='abstain')
            os.write(master, b'r1')
            wait_until(lambda: b'abstain' in buffers[master])
            assert os.waitpid(pid, os.WNOHANG) == (0, 0), 'stale rank was selected after abstention'
            os.write(master, b'q')
        elif mode == 'escape':
            os.write(master, b'\x1b')
        elif mode == 'control-c':
            os.write(master, b'\x03')
        else:
            os.kill(pid, signal.SIGTERM)
        end = time.monotonic() + 8
        while status is None:
            pump()
            found, result = os.waitpid(pid, os.WNOHANG)
            if found:
                status = result
            assert time.monotonic() < end, (mode, 'did not exit', bytes(buffers[err_r]))
        for _ in range(5):
            pump(0)
        after = termios.tcgetattr(slave)
        assert after == before, (mode, 'terminal modes were not restored')
        assert b'\x1b' not in buffers[out_r], (mode, 'escapes reached stdout')
        assert os.WIFEXITED(status), (mode, status)
        value = json.loads(buffers[out_r])
        if mode in ('signal', 'control-c'):
            assert os.WEXITSTATUS(status) == 6, value
        else:
            assert os.WEXITSTATUS(status) == 0, value
            assert value['mode'] == 'interactive-inspection', value
            assert value['terminal_state_restored'] is True, value
            assert value['historical'] is True and value['actionable'] is False, value
            if mode in ('select', 'coalesce'):
                assert value['active_generation'] == 2, value
                assert value['event_id'] == mode + '-updated', value
                assert value['selected_skill']['invocation_name'] == 'recorded-skill', value
                assert value['selected_skill']['content_hash'] == 'a' * 64, value
            elif mode == 'watch':
                assert value['watch_enabled'] is True and value['show_evidence'] is True, value
                assert value['active_generation'] >= 3, value
                assert value['event_id'] == 'watch-updated', value
                assert value['candidates'][0]['invocation_name'] == 'recorded-skill', value
                assert value['selected_skill'] is None, value
            elif mode == 'abstain':
                assert value['decision'] == 'abstain', value
                assert value['event_id'] == 'abstain-updated', value
                assert value['candidates'] == [], value
                assert value['selected_skill'] is None, value
            else:
                assert value['selected_skill'] is None, value
    finally:
        if status is None:
            try:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
            except ProcessLookupError:
                pass
        for fd in (master, slave, out_r, err_r):
            os.close(fd)

for mode in ('watch', 'select', 'coalesce', 'abstain', 'escape', 'control-c', 'signal'):
    run_case(mode)
print('real controlling-PTY scope, refresh, watch, selection, resize, and signal cases passed')
"#;
