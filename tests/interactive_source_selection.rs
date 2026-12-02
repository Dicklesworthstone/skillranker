#![cfg(unix)]
//! Real controlling-terminal input stays separate from source stdin and JSON
//! stdout. No provider credential or external service is involved.

mod support;

use std::process::{Command, Stdio};

#[test]
fn interactive_discovery_selects_exact_sessions_without_stealing_streams() {
    let directory = support::private_store_dir("interactive-source-choice");
    let output = Command::new("python3")
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .args([
            "-c",
            PTY_CHECK,
            env!("CARGO_BIN_EXE_sr"),
            directory.to_str().unwrap(),
        ])
        .output()
        .expect("run POSIX controlling-terminal integration cases");
    assert!(
        output.status.success(),
        "PTY source-choice check failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const PTY_CHECK: &str = r#"
import fcntl, json, os, select, signal, subprocess, sys, termios, time

binary, root = sys.argv[1:]
root = os.path.realpath(root)
workspace = os.path.join(root, 'workspace')
home = os.path.join(root, 'home')
config = os.path.join(root, 'config')
cache = os.path.join(root, 'cache')
data = os.path.join(root, 'data')
for path in (workspace, home, config, os.path.join(workspace, '.git')):
    os.makedirs(path, mode=0o700, exist_ok=True)
projects = os.path.join(home, '.claude', 'projects')
sessions = os.path.join(projects, workspace.replace('/', '-'))
os.makedirs(sessions, mode=0o700)
skill = os.path.join(workspace, '.claude', 'skills', 'test-review')
os.makedirs(skill, mode=0o700)
with open(os.path.join(skill, 'SKILL.md'), 'w') as handle:
    handle.write('---\nname: test-review\ndescription: Review code carefully\n---\nInspect code.\n')

def write_session(number, identity=None):
    session = 'session-%02d' % number
    record = {
        'type': 'user', 'uuid': session + '-turn', 'parentUuid': None,
        'sessionId': identity or session, 'cwd': workspace,
        'timestamp': '2026-10-01T12:00:00Z' if number == 1 else '2026-09-01T12:00:00Z',
        'message': {'role': 'user', 'content': 'Review the implementation carefully.'},
    }
    with open(os.path.join(sessions, session + '.jsonl'), 'w') as handle:
        handle.write(json.dumps(record) + '\n')

for number in range(1, 19):
    write_session(number)

environment = {
    'PATH': '/usr/local/bin:/usr/bin:/bin', 'TERM': 'xterm-256color',
    'HOME': home, 'XDG_CONFIG_HOME': config, 'XDG_CACHE_HOME': cache,
    'XDG_DATA_HOME': data,
}
base = [
    binary, 'rank', '--offline', '--no-persist', '--json',
    '--require-skill', 'test-review',
]
plain = subprocess.run(
    base, cwd=workspace, env=environment, stdin=subprocess.DEVNULL,
    stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=8,
    start_new_session=True,
)
assert plain.returncode == 3, (plain.returncode, plain.stdout, plain.stderr)
assert json.loads(plain.stdout)['error']['kind'] == 'ambiguous-session'
assert b'Selection (no default' not in plain.stdout + plain.stderr

def run_case(mode):
    master, slave = os.openpty()
    original = termios.tcgetattr(slave)
    out_r, out_w = os.pipe()
    err_r, err_w = os.pipe()
    input_pipe = os.pipe() if mode == 'normalized-stdin' else None
    command = (base[:1] if mode == 'bare' else base) + [
        '--timeout-ms', '2500' if mode == 'timeout' else '10000',
    ]
    if mode == 'bare':
        command += base[2:]
    if mode == 'explicit':
        command += ['--transcript', os.path.join(sessions, 'session-03.jsonl'),
                    '--harness', 'claude_code']
    elif mode == 'latest':
        command += ['--latest']
    elif mode == 'normalized-stdin':
        command += ['--context', '-']
    pid = os.fork()
    if pid == 0:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        os.dup2(input_pipe[0] if input_pipe else slave, 0)
        os.dup2(out_w, 1)
        os.dup2(err_w, 2)
        for fd in set((master, slave, out_r, out_w, err_r, err_w)
                      + (input_pipe or ())):
            if fd > 2:
                os.close(fd)
        os.chdir(workspace)
        os.execve(binary, command, environment)
    os.close(out_w)
    os.close(err_w)
    if input_pipe:
        os.close(input_pipe[0])
        normalized = {
            'schema_version': 1, 'harness': 'claude_code',
            'producer_id': 'chooser-fixture', 'workspace_root': workspace,
            'session_id': 'normalized-input', 'agent_id': None,
            'branch_id': None, 'context_epoch': None,
            'current_request': {
                'event_id': 'normalized-turn', 'text': 'Review code carefully.',
                'attachments_omitted': False, 'essential_attachment_missing': False,
            },
            'events': [], 'explicit_skill_references': [], 'supplied_loads': [],
        }
        os.write(input_pipe[1], json.dumps(normalized).encode())
        os.close(input_pipe[1])
    buffers = {master: bytearray(), out_r: bytearray(), err_r: bytearray()}
    for fd in buffers:
        os.set_blocking(fd, False)
    status = None
    started = time.monotonic()

    def pump():
        nonlocal status
        ready, _, _ = select.select(list(buffers), [], [], 0.02)
        for fd in ready:
            try:
                data = os.read(fd, 65536)
            except (BlockingIOError, OSError):
                continue
            buffers[fd].extend(data)
            assert len(buffers[fd]) <= 2 * 1024 * 1024, 'unbounded output'
        if status is None:
            found, value = os.waitpid(pid, os.WNOHANG)
            if found:
                status = value

    def wait_for(predicate, seconds=8):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            pump()
            if predicate():
                return
            if status is not None:
                break
        raise AssertionError((mode, 'condition not reached', status,
                              bytes(buffers[master]), bytes(buffers[out_r]),
                              bytes(buffers[err_r])))

    try:
        if mode not in ('explicit', 'latest', 'normalized-stdin'):
            wait_for(lambda: b'Selection (no default' in buffers[master])
            # Every presented page belongs to an immutable inventory; no
            # selection occurs simply because one candidate is most recent.
            assert not buffers[out_r], 'chooser contaminated JSON stdout'
            assert not buffers[err_r], 'chooser leaked into diagnostic stderr'
            if mode in ('select', 'bare'):
                os.write(master, b'2\n')
            elif mode == 'invalid-then-select':
                os.write(master, b'0\n')
                wait_for(lambda: b'Nothing is selected.' in buffers[master])
                os.write(master, b'2\n')
            elif mode == 'oversized-then-select':
                os.write(master, b'1' * 64 + b'2\n')
                wait_for(lambda: b'Nothing is selected.' in buffers[master])
                os.write(master, b'2\n')
            elif mode == 'page':
                os.write(master, b'n\n')
                wait_for(lambda: b'Page 2/2.' in buffers[master])
                os.write(master, b'18\n')
            elif mode == 'cancel':
                os.write(master, b'q\n')
            elif mode == 'eof':
                os.write(master, b'\x04')
            elif mode == 'signal':
                os.kill(pid, signal.SIGINT)
            elif mode == 'replacement':
                write_session(2, identity='another-session')
                os.write(master, b'2\n')
            elif mode != 'timeout':
                raise AssertionError(mode)

        wait_for(lambda: status is not None, seconds=12)
        for _ in range(5):
            pump()
        code = os.waitstatus_to_exitcode(status)
        value = json.loads(bytes(buffers[out_r]))
        assert b'Selection (no default' not in buffers[out_r] + buffers[err_r]
        assert termios.tcgetattr(slave) == original, 'chooser changed terminal modes'
        if mode in ('select', 'bare', 'invalid-then-select',
                    'oversized-then-select', 'page', 'explicit', 'latest',
                    'normalized-stdin'):
            assert code == 0, (mode, code, value, bytes(buffers[err_r]))
            assert value['decision'] == 'explicit', (mode, value)
            expected = {
                'select': 'session-02-turn',
                'bare': 'session-02-turn',
                'invalid-then-select': 'session-02-turn',
                'oversized-then-select': 'session-02-turn',
                'page': 'session-18-turn',
                'explicit': 'session-03-turn',
                'latest': 'session-01-turn',
                'normalized-stdin': 'normalized-turn',
            }[mode]
            assert value['event_id'] == expected, (mode, value)
            assert value['usage']['http_attempts'] == 0
            if mode in ('explicit', 'latest', 'normalized-stdin'):
                assert b'Selection (no default' not in buffers[master]
            else:
                assert any(w['kind'] == 'selected-session' and w['count'] == 18
                           for w in value['warnings']), value
        elif mode == 'timeout':
            assert code == 6 and value['error']['kind'] == 'timeout', value
            assert time.monotonic() - started < 8, 'selection ignored its deadline'
        elif mode == 'replacement':
            assert code == 3 and value['error']['kind'] == 'missing-session', value
        else:
            assert code == 3 and value['error']['kind'] == 'ambiguous-session', value
            assert 'cancelled' in value['error']['message']
        assert not os.path.exists(cache), 'selection wrote cache state'
        assert not os.path.exists(data), 'selection wrote ledger state'
    finally:
        if status is None:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
        for fd in (master, slave, out_r, err_r):
            os.close(fd)
        if mode == 'replacement':
            write_session(2)

for mode in (
    'select', 'bare', 'invalid-then-select', 'oversized-then-select',
    'page', 'cancel', 'eof', 'signal',
    'timeout', 'explicit', 'latest', 'normalized-stdin', 'replacement',
):
    run_case(mode)
"#;
