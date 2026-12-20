#![forbid(unsafe_code)]

//! Real Linux PTY end-to-end integration tests for interactive `osh` + `osh-zle`.
//!
//! Drives the compiled `osh` binary through a real kernel PTY (`python3` `pty.openpty()`)
//! with explicit wall-clock deadlines so no test can ever hang.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-pty-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp ZDOTDIR");
    dir
}

#[test]
fn pty_isolated_interactive_lifecycle() {
    let zdotdir = make_temp_dir("lifecycle");
    let zshrc = zdotdir.join(".zshrc");
    fs::write(
        &zshrc,
        r#"
PROMPT='OSH> '
_osh_precmd() { print -r -- "PRECMD"; }
_osh_preexec() { print -r -- "PREEXEC:$1"; }
_osh_chpwd() { print -r -- "CHPWD:$PWD"; }
precmd_functions+=(_osh_precmd)
preexec_functions+=(_osh_preexec)
chpwd_functions+=(_osh_chpwd)

_osh_line_init() { print -r -- "ZLE_INIT"; }
_osh_line_redraw() {
    if [[ -n "$BUFFER" ]]; then
        region_highlight=("0 4 fg=green,bold")
        POSTDISPLAY=" hint"
        if [[ -z "$_osh_saw_redraw" ]]; then
            _osh_saw_redraw=1
            print -r -- "ZLE_REDRAW"
        fi
    fi
}
_osh_line_finish() { print -r -- "ZLE_FINISH"; }
zle -N zle-line-init _osh_line_init
zle -N zle-line-pre-redraw _osh_line_redraw
zle -N zle-line-finish _osh_line_finish
"#,
    )
    .expect("write isolated .zshrc");

    let py_driver = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin = sys.argv[1]
zdotdir = sys.argv[2]

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))

env = os.environ.copy()
env["ZDOTDIR"] = zdotdir
env["TERM"] = "xterm-256color"

proc = subprocess.Popen(
    [osh_bin],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=env,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)

buf = bytearray()

def read_until(needle: bytes, timeout: float = 5.0, start_pos: int = 0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start_pos)
        if idx != -1:
            return idx + len(needle)
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.2, rem))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(
        f"timeout waiting for {needle!r} from offset {start_pos}; transcript={bytes(buf)!r}"
    )

def send(data: bytes):
    os.write(master, data)

try:
    # 1. Wait for initial prompt OSH> (proves bare `osh` auto-detected TTY interactive mode)
    pos = read_until(b"OSH> ")

    # 2. Type command and press Enter
    send(b"echo hello_pty\r")
    pos = read_until(b"OSH> ", start_pos=pos)

    # 3. Change directory and verify chpwd hook
    send(b"cd /tmp\r")
    pos = read_until(b"OSH> ", start_pos=pos)

    # 4. Type partial command and press Ctrl-C; verify shell survives and reprompts
    send(b"partial_cmd")
    time.sleep(0.08)
    send(b"\x03")
    pos = read_until(b"OSH> ", start_pos=pos)

    # 5. Check open FD count in child
    send(b"print -r -- \"FD_COUNT:$(ls /proc/self/fd | wc -l)\"\r")
    pos = read_until(b"OSH> ", start_pos=pos)

    # 6. Exit cleanly with status 0
    send(b"exit 0\r")
    rc = proc.wait(timeout=5.0)
    # Drain remaining bytes
    for _ in range(10):
        r, _, _ = select.select([master], [], [], 0.05)
        if not r:
            break
        try:
            chunk = os.read(master, 4096)
            if not chunk:
                break
            buf.extend(chunk)
        except OSError:
            break
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()

sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let output = Command::new("timeout")
        .args(["15s", "python3", "-c", py_driver, OSH_BIN])
        .arg(&zdotdir)
        .output()
        .expect("run PTY isolated lifecycle driver");

    let _ = fs::remove_dir_all(&zdotdir);

    let stderr = String::from_utf8_lossy(&output.stderr);
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "PTY lifecycle failed (status={:?})\nstderr:\n{stderr}\ntranscript:\n{transcript:?}",
        output.status
    );

    assert!(
        transcript.contains("OSH> "),
        "missing prompt: {transcript:?}"
    );
    assert!(
        transcript.contains("hello_pty"),
        "missing command output: {transcript:?}"
    );
    assert!(
        transcript.contains("PRECMD"),
        "missing PRECMD: {transcript:?}"
    );
    assert!(
        transcript.contains("PREEXEC:echo hello_pty"),
        "missing PREEXEC: {transcript:?}"
    );
    assert!(
        transcript.contains("ZLE_INIT"),
        "missing ZLE_INIT: {transcript:?}"
    );
    assert!(
        transcript.contains("ZLE_REDRAW"),
        "missing ZLE_REDRAW: {transcript:?}"
    );
    assert!(
        transcript.contains("ZLE_FINISH"),
        "missing ZLE_FINISH: {transcript:?}"
    );
    assert!(
        transcript.contains("CHPWD:/tmp"),
        "missing CHPWD:/tmp: {transcript:?}"
    );
    assert!(
        transcript.contains("\x1b[1;32m") || transcript.contains("\x1b[32m"),
        "missing green/bold ANSI highlight escape: {transcript:?}"
    );
    assert!(
        transcript.contains(" hint"),
        "missing POSTDISPLAY hint: {transcript:?}"
    );

    // Verify no leaked FDs (expect small FD count <= 10).
    let fd_line = transcript
        .lines()
        .filter_map(|line| {
            let clean = strip_ansi(line);
            let rest = clean.trim_end_matches('\r').strip_prefix("FD_COUNT:")?;
            rest.trim().parse::<usize>().ok()
        })
        .next();
    assert!(
        fd_line.is_some_and(|n| (3..=10).contains(&n)),
        "unexpected FD_COUNT={fd_line:?} in transcript={transcript:?}"
    );
}

#[test]
fn pty_real_zshrc_smoke() {
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let zshrc = PathBuf::from(&home).join(".zshrc");
    if !zshrc.is_file() {
        return;
    }

    let py_driver = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin = sys.argv[1]

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))

env = os.environ.copy()
env["TERM"] = "xterm-256color"
# Ensure auto-attach multiplexers do not hijack the PTY test
env.pop("ALACRITTY_SOCKET", None)
# Oh My Zsh asks about updates every two weeks and would read the first key of the test
env["DISABLE_AUTO_UPDATE"] = "true"

proc = subprocess.Popen(
    [osh_bin, "-i"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=env,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)

buf = bytearray()

def drain_until_quiet(max_wait: float = 8.0, quiet_window: float = 0.35):
    deadline = time.monotonic() + max_wait
    last_rx = None
    while time.monotonic() < deadline:
        wait_slice = 0.1
        if last_rx is not None:
            elapsed_quiet = time.monotonic() - last_rx
            if elapsed_quiet >= quiet_window:
                return
            wait_slice = min(wait_slice, quiet_window - elapsed_quiet)
        r, _, _ = select.select([master], [], [], max(0.01, wait_slice))
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                return
            if not chunk:
                return
            buf.extend(chunk)
            last_rx = time.monotonic()

def read_until(needle: bytes, timeout: float = 6.0, start_pos: int = 0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start_pos)
        if idx != -1:
            return idx + len(needle)
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.2, rem))
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(
        f"timeout waiting for {needle!r}; transcript_tail={bytes(buf[-2000:])!r}"
    )

try:
    # Wait for ~/.zshrc + first prompt render to settle
    drain_until_quiet(max_wait=8.0, quiet_window=0.35)
    pos = len(buf)

    cmd = b'print -r -- "PTY_REAL_ZSHRC_OK:${#aliases}:${+functions[_zsh_highlight]}:${+functions[compdef]}"\r'
    os.write(master, cmd)
    # Wait until the executed output line (with numeric alias count) appears
    deadline = time.monotonic() + 8.0
    found_output = False
    while time.monotonic() < deadline:
        r, _, _ = select.select([master], [], [], 0.1)
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
        tail = bytes(buf[pos:])
        for line in tail.splitlines():
            idx = line.rfind(b"PTY_REAL_ZSHRC_OK:")
            if idx != -1:
                after = line[idx + len(b"PTY_REAL_ZSHRC_OK:"):]
                if after and after[0:1].isdigit():
                    found_output = True
                    break
        if found_output:
            break
    if not found_output:
        raise AssertionError(
            f"timeout waiting for numeric PTY_REAL_ZSHRC_OK; tail={bytes(buf[pos:])[-2000:]!r}"
        )

    # Wait for prompt after command to settle, then send exit 0
    drain_until_quiet(max_wait=3.0, quiet_window=0.25)
    os.write(master, b"exit 0\r")

    # Drain PTY master while waiting for process exit so output never blocks on PTY buffer
    exit_deadline = time.monotonic() + 5.0
    rc = None
    while time.monotonic() < exit_deadline:
        rc = proc.poll()
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 8192)
                if chunk:
                    buf.extend(chunk)
            except OSError:
                pass
        if rc is not None:
            break
    if rc is None:
        raise AssertionError(
            f"timeout waiting for exit 0; tail={bytes(buf)[-2000:]!r}"
        )
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()

sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let output = Command::new("timeout")
        .args(["15s", "python3", "-c", py_driver, OSH_BIN])
        .output()
        .expect("run PTY real zshrc smoke driver");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "PTY real zshrc smoke failed (status={:?})\nstderr:\n{stderr}\ntranscript_tail:\n{:?}",
        output.status,
        &transcript[transcript.len().saturating_sub(1500)..]
    );

    // Find the actual output line (not the echoed input line containing ${#aliases}).
    let marker = transcript
        .lines()
        .filter_map(|line| {
            let clean = strip_ansi(line);
            let idx = clean.find("PTY_REAL_ZSHRC_OK:")?;
            let rest = &clean[idx + "PTY_REAL_ZSHRC_OK:".len()..];
            let rest = rest.trim_end_matches('\r').trim();
            let parts: Vec<&str> = rest.split(':').collect();
            if parts.len() == 3
                && parts[0].chars().all(|c| c.is_ascii_digit())
                && !parts[0].is_empty()
            {
                Some((
                    parts[0].parse::<usize>().ok()?,
                    parts[1].parse::<usize>().ok()?,
                    parts[2].parse::<usize>().ok()?,
                ))
            } else {
                None
            }
        })
        .next();

    let Some((alias_count, has_highlight, has_compdef)) = marker else {
        panic!(
            "missing parsed PTY_REAL_ZSHRC_OK:<n>:<h>:<c> in transcript_tail={:?}",
            &transcript[transcript.len().saturating_sub(1500)..]
        );
    };
    assert!(
        alias_count > 300,
        "expected >300 aliases from ~/.zshrc, got {alias_count}"
    );
    assert_eq!(
        has_highlight, 1,
        "expected _zsh_highlight function to be loaded"
    );
    assert_eq!(has_compdef, 1, "expected compdef function to be loaded");
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            } else if chars.peek() == Some(&']') {
                chars.next();
                while let Some(ch) = chars.next() {
                    if ch == '\x07' {
                        break;
                    }
                    if ch == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}
