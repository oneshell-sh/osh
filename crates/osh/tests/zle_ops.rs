#![forbid(unsafe_code)]

//! End-to-end PTY integration tests for Zsh `zle -F`, `zle -I`, `zle -R`,
//! `zle -M`, and `zle -U` runtime support in interactive `osh`.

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
    let dir =
        std::env::temp_dir().join(format!("osh-zle-ops-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp ZDOTDIR");
    dir
}

#[test]
fn pty_zle_f_u_m_r_i_end_to_end() {
    let zdotdir = make_temp_dir("e2e");
    let fifo_path = zdotdir.join("async.fifo");
    let zshrc = zdotdir.join(".zshrc");

    fs::write(
        &zshrc,
        r#"
PROMPT='ZOPS> '

# Verify -I/-R/-M/-U fail when ZLE is inactive.
zle -I; print -r -- "INACTIVE_I:$?"
zle -R; print -r -- "INACTIVE_R:$?"
zle -M hi; print -r -- "INACTIVE_M:$?"
zle -U x; print -r -- "INACTIVE_U:$?"

_on_async_fd() {
    local fd="$1"
    local line=""
    if read -r -u "$fd" line; then
        BUFFER="print -r -- FD_GOT:$line"
        CURSOR=${#BUFFER}
        POSTDISPLAY=" [hint:$line]"
        zle -M "ASYNC_MSG:$line"
    fi
}

_inject_keys_widget() {
    zle -U "world"
    zle -U "print -r -- UNGET:hello "
}
zle -N inject-keys _inject_keys_widget
bindkey '^X' inject-keys

_invalidate_and_redisplay_widget() {
    zle -I
    print -r -- "TUI_EXTERNAL_OUTPUT"
    zle -R -c "REDISPLAY_STATUS_OK"
}
zle -N inv-redisp _invalidate_and_redisplay_widget
bindkey '^Y' inv-redisp
"#,
    )
    .expect("write .zshrc");

    let py_driver = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin = sys.argv[1]
zdotdir = sys.argv[2]
fifo_path = sys.argv[3]

os.mkfifo(fifo_path)

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))

env = os.environ.copy()
env["ZDOTDIR"] = zdotdir
env["TERM"] = "xterm-256color"

proc = subprocess.Popen(
    [osh_bin, "zsh"],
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
        r, _, _ = select.select([master], [], [], min(0.15, rem))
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
    # 1. Wait for first prompt.
    pos = read_until(b"ZOPS> ")

    # 2. Open FIFO read-write on fd 7 and register `zle -F 7 _on_async_fd`, then list via -F and -F -L.
    send(f'exec 7<>"{fifo_path}" && zle -F 7 _on_async_fd && print -r -- "LIST_PLAIN:$(zle -F)" && print -r -- "LIST_CMD:$(zle -F -L)"\r'.encode())
    pos = read_until(b"ZOPS> ", start_pos=pos)

    # 3. While ZLE is idle at the prompt, write to the FIFO from outside the shell.
    #    Verify `_on_async_fd` fires asynchronously and redraws POSTDISPLAY + zle -M status BEFORE any keypress!
    with open(fifo_path, "wb", buffering=0) as f:
        f.write(b"ping42\n")
    pos = read_until(b"ASYNC_MSG:ping42", start_pos=pos)

    # 4. Press Enter to execute the BUFFER populated by `_on_async_fd`.
    send(b"\r")
    pos = read_until(b"FD_GOT:ping42", start_pos=pos)
    pos = read_until(b"ZOPS> ", start_pos=pos)

    # 5. Unregister fd 7 and verify `zle -F` is now empty.
    send(b'zle -F 7 && exec 7<&- && print -r -- "AFTER_UNREG:[$(zle -F)]"\r')
    pos = read_until(b"AFTER_UNREG:[]", start_pos=pos)
    pos = read_until(b"ZOPS> ", start_pos=pos)

    # 6. Trigger `zle -U` widget via ^X then press Enter.
    send(b"\x18\r")
    pos = read_until(b"UNGET:hello world", start_pos=pos)
    pos = read_until(b"ZOPS> ", start_pos=pos)

    # 7. Trigger `zle -I` + `zle -R -c "REDISPLAY_STATUS_OK"` widget via ^Y.
    send(b"\x19")
    pos = read_until(b"TUI_EXTERNAL_OUTPUT", start_pos=pos)
    pos = read_until(b"REDISPLAY_STATUS_OK", start_pos=pos)
    send(b"\r")
    pos = read_until(b"ZOPS> ", start_pos=pos)

    # 8. Exit cleanly.
    send(b"exit 0\r")
    rc = proc.wait(timeout=5.0)
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()

sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let output = Command::new("python3")
        .args(["-c", py_driver, OSH_BIN])
        .arg(&zdotdir)
        .arg(&fifo_path)
        .output()
        .expect("run PTY zle_ops driver");

    let _ = fs::remove_dir_all(&zdotdir);

    let stderr = String::from_utf8_lossy(&output.stderr);
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "PTY zle_ops test failed (status={:?})\nstderr:\n{stderr}\ntranscript:\n{transcript:?}",
        output.status
    );

    for expected in [
        "INACTIVE_I:1",
        "INACTIVE_R:1",
        "INACTIVE_M:1",
        "INACTIVE_U:1",
        "LIST_PLAIN:7 _on_async_fd",
        "LIST_CMD:zle -F 7 _on_async_fd",
        "[hint:ping42]",
        "ASYNC_MSG:ping42",
        "FD_GOT:ping42",
        "AFTER_UNREG:[]",
        "UNGET:hello world",
        "TUI_EXTERNAL_OUTPUT",
        "REDISPLAY_STATUS_OK",
    ] {
        assert!(
            transcript.contains(expected),
            "missing {expected:?} in transcript:\n{transcript:?}"
        );
    }
}

#[test]
fn pty_atuin_protocol_multiline_bracketed_paste_and_up_down_line() {
    let zdotdir = make_temp_dir("atuin-proto");
    let ml_report = zdotdir.join("ml_report.txt");
    let zshrc = zdotdir.join(".zshrc");

    fs::write(
        &zshrc,
        format!(
            r#"
PROMPT=$'\nMP_LINE1\n> '
ML_REPORT="{}"

_pick_accept() {{
    zle -I
    printf 'TUI_START\r\n' >/dev/tty
    zle reset-prompt
    RBUFFER=""
    LBUFFER="__atuin_accept__:echo PROTO_ACCEPT_OK"
    LBUFFER="${{LBUFFER#__atuin_accept__:}}"
    printf '%s' "${{zle_bracketed_paste[1]}}" >/dev/tty
    zle accept-line
}}
zle -N pick-accept _pick_accept
bindkey '^R' pick-accept

_quiet_finish() {{
    zle -I
    printf 'QUIET_END' >/dev/tty
    BUFFER=""
    zle accept-line
}}
zle -N quiet-finish _quiet_finish
bindkey '^Y' quiet-finish

_ml_setup() {{
    BUFFER=$'echo L1\necho L2'
    CURSOR=12
}}
_ml_report() {{
    print -r -- "ML:[$BUFFER]|C=[$CURSOR]" > "$ML_REPORT"
    BUFFER=""
    zle accept-line
}}
zle -N ml-setup _ml_setup
zle -N ml-report _ml_report
bindkey '^G' ml-setup
bindkey '^P' up-line
bindkey '^N' down-line
bindkey '^T' ml-report
"#,
            ml_report.display()
        ),
    )
    .expect("write .zshrc");

    let py_driver = r#"
import errno, faulthandler, fcntl, os, pty, select, signal, struct, sys, termios, time

faulthandler.dump_traceback_later(25, exit=True)

osh_bin, zdotdir, ml_report = sys.argv[1], sys.argv[2], sys.argv[3]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))

env = os.environ.copy()
env["ZDOTDIR"] = zdotdir
env["HOME"] = zdotdir
env["TERM"] = "xterm-256color"
env.pop("OSH_TERM_INTEGRATION", None)

pid = os.fork()
if pid == 0:
    try:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        os.dup2(slave, 0)
        os.dup2(slave, 1)
        os.dup2(slave, 2)
        os.close(master)
        os.close(slave)
        os.execve(osh_bin, [osh_bin, "zsh", "-o", "NO_GLOBAL_RCS", "-i"], env)
    except BaseException:
        os._exit(127)
os.close(slave)
os.set_blocking(master, False)

buf = bytearray()
reaped = False

def write_all(data: bytes, timeout: float = 5.0):
    view = memoryview(data)
    written = 0
    deadline = time.monotonic() + timeout
    while written < len(view):
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise AssertionError(f"timeout writing {data!r} to PTY after {written} bytes")
        _, w, _ = select.select([], [master], [], min(0.1, rem))
        if not w:
            continue
        try:
            n = os.write(master, view[written:])
            written += n
        except BlockingIOError:
            continue
        except OSError as e:
            if e.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                continue
            raise

def drain(dur: float):
    end = time.monotonic() + dur
    while time.monotonic() < end:
        rem = max(0.01, end - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.03, rem))
        if r:
            try:
                chunk = os.read(master, 8192)
            except BlockingIOError:
                continue
            except OSError as e:
                if e.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                    continue
                if e.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            buf.extend(chunk)

def read_until(needle: bytes, start_pos: int = 0, timeout: float = 5.0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start_pos)
        if idx != -1:
            return idx + len(needle)
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.1, rem))
        if r:
            try:
                chunk = os.read(master, 8192)
            except BlockingIOError:
                continue
            except OSError as e:
                if e.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                    continue
                if e.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(
        f"timeout waiting for {needle!r} from {start_pos}; tail={bytes(buf[-1400:])!r}"
    )

def wait_exit(timeout: float = 5.0) -> int:
    global reaped
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done == pid:
            reaped = True
            if os.WIFEXITED(status):
                return os.WEXITSTATUS(status)
            return -os.WTERMSIG(status) if os.WIFSIGNALED(status) else 1
        drain(0.03)
    raise AssertionError(f"timeout waiting for osh exit; tail={bytes(buf[-1200:])!r}")

try:
    pos = read_until(b"MP_LINE1")
    pos = read_until(b"> ", start_pos=pos)
    drain(0.1)

    # 1. Immediate zle -I + multiline reset-prompt reclaim + bracketed paste + visible accept-line.
    before = len(buf)
    write_all(b"\x12")
    pos = read_until(b"PROTO_ACCEPT_OK\r\n", start_pos=before)
    pos = read_until(b"> ", start_pos=pos)
    pick_out = bytes(buf[before:])
    assert b"TUI_START" in pick_out, f"missing TUI_START: {pick_out!r}"
    pre_tui, after_tui = pick_out.split(b"TUI_START", 1)
    assert b"\r\n" in pre_tui, f"zle -I did not emit newline before TUI output: {pre_tui!r}"
    assert b"\x1b[3A\r\x1b[J" in after_tui, f"reset-prompt did not reclaim 3 rows: {after_tui!r}"
    assert b"\x1b[?2004h" in after_tui, f"zle_bracketed_paste[1] missing ?2004h: {after_tui!r}"
    cmd_idx = pick_out.find(b"echo PROTO_ACCEPT_OK")
    osc_idx = pick_out.find(b"\x1b]133;C\x07")
    assert cmd_idx != -1 and osc_idx != -1 and cmd_idx < osc_idx, (
        f"selected cmd not visibly rendered before OSC 133;C: {pick_out!r}"
    )
    assert b"\x1b]133;C\x07PROTO_ACCEPT_OK\r\n" in pick_out, (
        f"accept-line did not execute PROTO_ACCEPT_OK: {pick_out!r}"
    )

    # 2. comptest-style empty BUFFER + zle -I + accept-line without reset-prompt stays quiet.
    before = len(buf)
    write_all(b"\x19")
    pos = read_until(b"QUIET_END", start_pos=before)
    pos = read_until(b"MP_LINE1", start_pos=pos)
    pos = read_until(b"> ", start_pos=pos)
    quiet_out = bytes(buf[before:])
    assert b"QUIET_END\x1b[?2004l" in quiet_out, (
        f"unexpected output between QUIET_END and raw restore: {quiet_out!r}"
    )

    # 3. Emacs multiline up-line / down-line.
    write_all(b"\x07")
    drain(0.15)
    write_all(b"\x10X")
    drain(0.1)
    write_all(b"\x0eY")
    drain(0.1)
    write_all(b"\x14")
    end = time.monotonic() + 4.0
    while (not os.path.exists(ml_report) or os.path.getsize(ml_report) == 0) and time.monotonic() < end:
        drain(0.05)
    assert os.path.exists(ml_report), f"ml_report not written; tail={bytes(buf[-1200:])!r}"
    pos = read_until(b"> ", start_pos=pos)

    # 4. unset zle_bracketed_paste suppresses ?2004h / ?2004l.
    write_all(b"unset zle_bracketed_paste\r")
    pos = read_until(b"> ", start_pos=pos)
    drain(0.1)
    before = len(buf)
    write_all(b"echo BP_OFF_OK\r")
    pos = read_until(b"BP_OFF_OK\r\n", start_pos=before)
    pos = read_until(b"> ", start_pos=pos)
    bp_off_out = bytes(buf[before:])
    assert b"BP_OFF_OK" in bp_off_out, f"missing BP_OFF_OK: {bp_off_out!r}"
    assert b"\x1b[?2004h" not in bp_off_out and b"\x1b[?2004l" not in bp_off_out, (
        f"unset zle_bracketed_paste still emitted ?2004h/?2004l: {bp_off_out!r}"
    )

    write_all(b"exit 0\r")
    rc = wait_exit(timeout=5.0)
    assert rc == 0, f"osh exited {rc}; tail={bytes(buf[-1200:])!r}"
finally:
    faulthandler.cancel_dump_traceback_later()
    try:
        os.close(master)
    except OSError:
        pass
    if not reaped:
        for fn in (os.killpg, os.kill):
            try:
                fn(pid, signal.SIGKILL)
            except OSError:
                pass
        reap_deadline = time.monotonic() + 5.0
        while time.monotonic() < reap_deadline:
            try:
                done, _ = os.waitpid(pid, os.WNOHANG)
                if done == pid:
                    reaped = True
                    break
            except ChildProcessError:
                reaped = True
                break
            time.sleep(0.02)
"#;

    let output = Command::new("python3")
        .args(["-c", py_driver, OSH_BIN])
        .arg(&zdotdir)
        .arg(&ml_report)
        .output()
        .expect("run PTY atuin protocol driver");

    let ml_got = fs::read_to_string(&ml_report).unwrap_or_default();
    let _ = fs::remove_dir_all(&zdotdir);

    assert!(
        output.status.success(),
        "PTY atuin protocol test failed (status={:?})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        ml_got, "ML:[echoX L1\necho YL2]|C=[15]\n",
        "unexpected emacs multiline up-line/down-line result"
    );
}
