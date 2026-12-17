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

    let output = Command::new("timeout")
        .args(["15s", "python3", "-c", py_driver, OSH_BIN])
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
