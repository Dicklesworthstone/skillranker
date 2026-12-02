#![cfg(all(feature = "tui", unix))]
//! Live refresh and selection exercise the real CLI, controlling terminal and
//! pipeline. The provider fixtures use only synthetic input over loopback TLS.

mod support;

use std::fs;
use std::process::{Command, Stdio};

fn run_pty_cases(mode: &str) {
    let root = support::private_store_dir("tui-live-terminal");
    let provider = root.join("provider");
    fs::create_dir(&provider).unwrap();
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
        ("ca.pem", &include_bytes!("fixtures/jev-tls/ca.pem")[..]),
    ] {
        fs::write(provider.join(name), bytes).unwrap();
    }
    let output = Command::new("python3")
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .args([
            "-c",
            PTY_CHECK,
            env!("CARGO_BIN_EXE_sr"),
            root.to_str().unwrap(),
            mode,
        ])
        .output()
        .expect("run controlling-terminal live ranking cases");
    assert!(
        output.status.success(),
        "live TUI {mode} cases failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn live_terminal_selection_refresh_watch_and_staleness_use_real_scoped_sources() {
    run_pty_cases("local");
}

#[test]
fn live_terminal_cancellation_drains_real_provider_work_and_preserves_paid_usage() {
    run_pty_cases("provider");
}

const PTY_CHECK: &str = r#"
import fcntl, json, os, select, signal, socket, struct, subprocess, sys, termios, time

binary, root, suite = sys.argv[1:]
root = os.path.realpath(root)
provider_files = os.path.join(root, 'provider')

class Fixture:
    def __init__(self, name, normalized=False, explicit=True):
        self.root = os.path.join(root, name)
        self.workspace = os.path.join(self.root, 'workspace')
        self.home = os.path.join(self.root, 'home')
        self.config = os.path.join(self.root, 'config')
        self.cache = os.path.join(self.root, 'cache')
        self.data = os.path.join(self.root, 'data')
        for path in (self.workspace, self.home, os.path.join(self.config, 'sr'),
                     os.path.join(self.workspace, '.git')):
            os.makedirs(path, mode=0o700)
        self.skills = {}
        for name in ('alpha', 'beta'):
            directory = os.path.join(self.workspace, '.claude', 'skills', name)
            os.makedirs(directory, mode=0o700)
            path = os.path.join(directory, 'SKILL.md')
            with open(path, 'w') as handle:
                handle.write('---\nname: ' + name + '\ndescription: Diagnose Rust test failures\n---\nInspect the test failure.\n')
            self.skills[name] = path
        self.normalized = normalized
        self.source = os.path.join(self.workspace, 'context.json' if normalized else 'session.jsonl')
        self.write_source('alpha' if explicit else None)
        self.environment = {
            'PATH': '/usr/local/bin:/usr/bin:/bin', 'TERM': 'xterm-256color',
            'HOME': self.home, 'XDG_CONFIG_HOME': self.config,
            'XDG_CACHE_HOME': self.cache, 'XDG_DATA_HOME': self.data,
        }

    def write_source(self, name, session='live-session', append=False, prompt=None):
        text = prompt if prompt is not None else (
            '/use-skill ' + name if name else 'Find and repair the Rust test failure.')
        event = 'turn-2' if append else 'turn-1'
        if self.normalized:
            value = {
                'schema_version': 1, 'harness': 'claude_code',
                'producer_id': 'live-tui-fixture', 'workspace_root': self.workspace,
                'session_id': session, 'agent_id': None, 'branch_id': None,
                'context_epoch': None,
                'current_request': {
                    'event_id': event, 'text': text,
                    'attachments_omitted': False, 'essential_attachment_missing': False,
                },
                'events': [], 'explicit_skill_references': [], 'supplied_loads': [],
            }
        else:
            value = {
                'type': 'user', 'uuid': event,
                'parentUuid': 'turn-1' if append else None,
                'sessionId': session, 'cwd': self.workspace,
                'message': {'role': 'user', 'content': text},
            }
        with open(self.source, 'a' if append and not self.normalized else 'w') as handle:
            handle.write(json.dumps(value) + '\n')

    def command(self, online=False):
        source = ['--context', self.source] if self.normalized else [
            '--transcript', self.source, '--harness', 'claude_code',
        ]
        return [binary, 'tui', '--live', '--no-persist', '--json', '--timeout-ms', '10000',
                '--allow-network' if online else '--offline'] + source

class TerminalRun:
    def __init__(self, fixture, online=False):
        self.fixture = fixture
        self.master, self.slave = os.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack('HHHH', 14, 120, 0, 0))
        self.before = termios.tcgetattr(self.slave)
        self.out_r, out_w = os.pipe()
        self.err_r, err_w = os.pipe()
        self.started = time.monotonic()
        self.pid = os.fork()
        if self.pid == 0:
            os.setsid()
            fcntl.ioctl(self.slave, termios.TIOCSCTTY, 0)
            os.dup2(self.slave, 0)
            os.dup2(out_w, 1)
            os.dup2(err_w, 2)
            for fd in (self.master, self.slave, self.out_r, out_w, self.err_r, err_w):
                if fd > 2:
                    os.close(fd)
            os.chdir(fixture.workspace)
            os.execve(binary, fixture.command(online), fixture.environment)
        os.close(out_w)
        os.close(err_w)
        self.buffers = {self.master: bytearray(), self.out_r: bytearray(), self.err_r: bytearray()}
        self.active_fds = set(self.buffers)
        for fd in self.active_fds:
            os.set_blocking(fd, False)
        self.status = None

    def pump(self, timeout=0.02):
        ready, _, _ = select.select(list(self.active_fds), [], [], timeout)
        for fd in ready:
            try:
                data = os.read(fd, 65536)
            except BlockingIOError:
                continue
            except OSError:
                self.active_fds.discard(fd)
                continue
            if not data:
                self.active_fds.discard(fd)
                continue
            self.buffers[fd].extend(data)
            assert len(self.buffers[fd]) <= 2 * 1024 * 1024, 'unbounded terminal/output stream'
        if self.status is None:
            found, status = os.waitpid(self.pid, os.WNOHANG)
            if found:
                self.status = status

    def wait_for(self, predicate, seconds=12):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.pump()
            if predicate():
                return
            assert self.status is None, ('unexpected exit', self.status,
                bytes(self.buffers[self.out_r]), bytes(self.buffers[self.err_r]))
        raise AssertionError(('terminal wait expired', self.fixture.root,
            bytes(self.buffers[self.master]), bytes(self.buffers[self.err_r])))

    def wait_ready(self, name='alpha'):
        self.wait_for(lambda: b'SkillRanker live' in self.buffers[self.master]
                      and b'decision=explicit' in self.buffers[self.master]
                      and name.encode() in self.buffers[self.master])
        assert not termios.tcgetattr(self.slave)[3] & termios.ICANON, 'live session never entered raw mode'
        assert not self.buffers[self.out_r], 'rendering contaminated JSON stdout'

    def send(self, keys):
        os.write(self.master, keys)

    def finished(self, seconds=5, expected_exit=0):
        self.wait_for(lambda: self.status is not None, seconds)
        for _ in range(5):
            self.pump(0)
        assert termios.tcgetattr(self.slave) == self.before, 'real terminal modes were not restored'
        assert b'\x1b' not in self.buffers[self.out_r], 'terminal escapes reached JSON stdout'
        assert os.WIFEXITED(self.status), self.status
        assert os.WEXITSTATUS(self.status) == expected_exit, (
            self.status, bytes(self.buffers[self.out_r]), bytes(self.buffers[self.err_r]))
        return json.loads(self.buffers[self.out_r])

    def close(self):
        if self.status is None:
            try:
                os.kill(self.pid, signal.SIGKILL)
                os.waitpid(self.pid, 0)
            except ProcessLookupError:
                pass
        for fd in (self.master, self.slave, self.out_r, self.err_r):
            os.close(fd)

def assert_live(value):
    assert value['schema'] == 'sr.tui.v1', value
    assert value['mode'] == 'interactive-live', value
    assert value['historical'] is False, value
    assert value['terminal_state_restored'] is True, value
    assert value['loader_executed'] is False, value

def local_case(mode):
    fixture = Fixture(mode, normalized=(mode == 'normalized-select'))
    terminal = TerminalRun(fixture)
    try:
        terminal.wait_ready()
        if mode in ('select', 'normalized-select'):
            terminal.send(b'1')
        elif mode == 'same-session-change':
            # Selection is a newly validated manual reference. A new request
            # in the same session does not revoke an otherwise valid target.
            fixture.write_source(None, append=True)
            terminal.send(b'1')
        elif mode in ('body-changed', 'removed-skill', 'policy-changed', 'source-changed', 'request-exclusion'):
            if mode == 'body-changed':
                with open(fixture.skills['alpha'], 'a') as handle:
                    handle.write('\nA newly edited method.\n')
            elif mode == 'removed-skill':
                os.rename(fixture.skills['alpha'], fixture.skills['alpha'] + '.moved')
            elif mode == 'policy-changed':
                path = os.path.join(fixture.config, 'sr', 'config.toml')
                with open(path, 'w') as handle:
                    handle.write('[ranking]\nexclude_skills = ["alpha"]\n')
                os.chmod(path, 0o600)
            elif mode == 'request-exclusion':
                fixture.write_source(None, append=True, prompt='/exclude-skill alpha')
            else:
                fixture.write_source('alpha', session='foreign-session')
            offset = len(terminal.buffers[terminal.master])
            terminal.send(b'1')
            terminal.wait_for(lambda: b'decision=unavailable' in terminal.buffers[terminal.master][offset:])
            assert terminal.status is None, 'stale reference was selected'
            assert not terminal.buffers[terminal.out_r], 'stale reference was emitted'
            terminal.send(b'q')
        elif mode == 'refresh':
            fixture.write_source('beta', append=True)
            offset = len(terminal.buffers[terminal.master])
            terminal.send(b'rrr1')
            terminal.wait_for(lambda: b'refreshing' in terminal.buffers[terminal.master][offset:])
            assert terminal.status is None, 'queued refresh selected an old row'
            terminal.wait_for(lambda: b'beta' in terminal.buffers[terminal.master][offset:]
                              and b'decision=explicit' in terminal.buffers[terminal.master][offset:])
            terminal.send(b'1')
        elif mode == 'watch':
            fixture.write_source('beta', append=True)
            offset = len(terminal.buffers[terminal.master])
            terminal.send(b'we')
            watch_started = time.monotonic()
            while time.monotonic() - watch_started < 4.5:
                terminal.pump()
                assert terminal.status is None, 'live TUI expired at the one-shot rank deadline'
                assert b'beta' not in terminal.buffers[terminal.master][offset:], 'watch started before its five-second floor'
            terminal.wait_for(lambda: b'beta' in terminal.buffers[terminal.master][offset:]
                              and b'decision=explicit' in terminal.buffers[terminal.master][offset:])
            terminal.send(b'q')
        else:
            terminal.send(b'q')
        value = terminal.finished()
        assert_live(value)
        assert value['usage']['requests'] == 0 and value['usage']['http_attempts'] == 0, value
        assert value['usage']['complete'] is True, value
        if mode in ('select', 'normalized-select', 'same-session-change', 'refresh'):
            assert value['actionable'] is True, value
            assert value['selection_revalidated'] is True, value
            assert value['decision'] == 'explicit', value
            assert value['selected_skill']['invocation_name'] == ('beta' if mode == 'refresh' else 'alpha'), value
            assert len(value['selected_skill']['content_hash']) >= 64, value
            assert value['selected_skill']['rank_score'] is None and value['selected_skill']['fit'] is None, value
        else:
            assert value['selected_skill'] is None and value['actionable'] is False, value
        if mode == 'refresh':
            assert value['active_generation'] == 2, value
            assert value['refreshes_started'] == 2, value
            assert value['refreshes_completed'] == 2, value
        if mode == 'watch':
            assert value['watch_enabled'] is True and value['show_evidence'] is True, value
            assert value['refreshes_started'] == 2, value
            assert value['active_generation'] == 2, value
        if mode in ('body-changed', 'removed-skill', 'policy-changed', 'source-changed', 'request-exclusion'):
            assert value['decision'] == 'unavailable', value
        assert not os.path.exists(fixture.cache) and not os.path.exists(fixture.data), 'no-persist created runtime state'
    finally:
        terminal.close()

def provider_case(mode):
    fixture = Fixture('provider-' + mode, explicit=False)
    held = os.path.join(fixture.root, 'wide-held')
    server = subprocess.Popen(
        [sys.executable, os.path.join(provider_files, 'provider_server.py'),
         'useful' if mode == 'select' else 'hold-wide', held],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        env={'PATH': '/usr/local/bin:/usr/bin:/bin'},
    )
    terminal = None
    try:
        ready, _, _ = select.select([server.stdout], [], [], 8)
        assert ready, 'loopback provider did not start'
        port = json.loads(server.stdout.readline())['port']
        fixture.environment.update({
            'TYPESAFE_API_KEY': 'synthetic-live-tui-canary',
            'TYPESAFE_ENDPOINT': 'https://localhost:' + str(port),
            'SSL_CERT_FILE': os.path.join(provider_files, 'ca.pem'),
        })
        terminal = TerminalRun(fixture, online=True)
        if mode == 'select':
            terminal.wait_for(lambda: b'SkillRanker live' in terminal.buffers[terminal.master]
                              and b'decision=ranked' in terminal.buffers[terminal.master])
            assert not terminal.buffers[terminal.out_r], 'provider rendering contaminated stdout'
            terminal.send(b'1')
            value = terminal.finished()
            assert_live(value)
            assert value['actionable'] is True and value['selection_revalidated'] is True, value
            assert value['selected_skill'] is not None, value
            assert value['decision'] == 'explicit', value
            assert value['selected_skill']['rank_score'] is None and value['selected_skill']['fit'] is None, value
            assert value['needs_skill'] is None and value['choice_confidence'] is None, value
            assert value['usage']['requests'] == 2 and value['usage']['http_attempts'] == 2, value
            assert value['usage']['input_tokens'] == 220 and value['usage']['output_tokens'] == 55, value
            assert value['usage']['complete'] is True, value
        else:
            terminal.wait_for(lambda: os.path.exists(held))
            assert not termios.tcgetattr(terminal.slave)[3] & termios.ICANON, 'pending work did not own a live terminal'
            assert terminal.status is None and not terminal.buffers[terminal.out_r]
            terminal.send(b'q')
            # The server still holds the complete paid request. Restoration
            # must precede worker drain, not wait for that response to arrive.
            terminal.wait_for(lambda: termios.tcgetattr(terminal.slave) == terminal.before, 2)
            if mode == 'late-response':
                server.stdin.write(b'release\n')
                server.stdin.flush()
            value = terminal.finished(seconds=3)
            if mode != 'late-response':
                # Exiting while this response is still withheld demonstrates
                # cancellation during real HTTP work, not between refreshes.
                server.stdin.write(b'release\n')
                server.stdin.flush()
            assert_live(value)
            assert value['selected_skill'] is None and value['actionable'] is False, value
            assert value['termination_reason'] == 'quit', value
            usage = value['usage']
            if usage['complete']:
                assert usage['http_attempts'] == 1, value
                if mode != 'late-response':
                    assert usage['unknown_usage_attempts'] >= 1, value
            else:
                assert usage['missing_receipts'] >= 1 or usage['unknown_usage_attempts'] >= 1, value
        with socket.create_connection(('127.0.0.1', port), timeout=3) as done:
            done.sendall(b'DONE')
        server.stdin.close()
        server.stdin = None
        output, errors = server.communicate(timeout=5)
        assert server.returncode == 0, (output, errors)
        records = [json.loads(line) for line in output.splitlines() if line]
        complete = [record for record in records if record.get('done')]
        assert len(complete) == 1, records
        expected = 2 if mode == 'select' else 1
        assert complete[0]['requests'] == expected, (mode, records, value)
        assert b'synthetic-live-tui-canary' not in terminal.buffers[terminal.out_r], 'credential reached live output'
        assert b'synthetic-live-tui-canary' not in terminal.buffers[terminal.err_r], 'credential reached diagnostics'
    finally:
        if terminal is not None:
            terminal.close()
        if server.poll() is None:
            server.kill()
            server.wait(timeout=3)

if suite == 'local':
    for mode in ('select', 'normalized-select', 'same-session-change', 'body-changed',
                 'removed-skill', 'policy-changed', 'source-changed', 'request-exclusion',
                 'refresh', 'watch', 'quit'):
        local_case(mode)
else:
    for mode in ('select', 'cancel-pending', 'late-response'):
        provider_case(mode)
print('real live TUI ' + suite + ' cases passed')
"#;
