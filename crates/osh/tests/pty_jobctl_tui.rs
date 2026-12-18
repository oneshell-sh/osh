#![forbid(unsafe_code)]

//! Real Linux PTY end-to-end tests for `osh` interactive job control, full-screen
//! TUI handoff + `SIGWINCH`, `zsh/complist` completion menu, and `BANG_HIST` expansion.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

/// Shared Python helper driving `osh` inside a real controlling PTY (`pty.fork()`).
const PY_PTY_PREAMBLE: &str = r#"
import fcntl, os, pty, select, struct, sys, termios, time

def spawn_osh_pty(osh_bin, zdotdir, workdir, rows=24, cols=80):
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(workdir)
        os.environ["ZDOTDIR"] = zdotdir
        os.environ["TERM"] = "xterm-256color"
        os.environ.pop("ALACRITTY_SOCKET", None)
        os.execv(osh_bin, [osh_bin])
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    return pid, master

def read_until(master, buf, needle, timeout=5.0, start_pos=0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start_pos)
        if idx != -1:
            return idx + len(needle)
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.15, rem))
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(
        f"timeout waiting for {needle!r} from {start_pos}; tail={bytes(buf[-2000:])!r}"
    )

def wait_and_drain(pid, master, buf, timeout=5.0):
    deadline = time.monotonic() + timeout
    status = None
    while time.monotonic() < deadline:
        if status is None:
            wpid, st = os.waitpid(pid, os.WNOHANG)
            if wpid == pid:
                status = st
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 8192)
                if chunk:
                    buf.extend(chunk)
                elif status is not None:
                    break
            except OSError:
                if status is not None:
                    break
        elif status is not None:
            break
    if status is None:
        try:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        except OSError:
            pass
        raise AssertionError(f"timeout waiting for osh exit; tail={bytes(buf[-2000:])!r}")
    return os.waitstatus_to_exitcode(status)
"#;

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "osh-pty-jobctl-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn write_isolated_zshrc(zdotdir: &Path) {
    fs::write(zdotdir.join(".zshrc"), "PROMPT='OSH> '\n").expect("write .zshrc");
}

fn run_pty_script(body: &str, args: &[&str]) -> (bool, String, String) {
    let script = format!("{PY_PTY_PREAMBLE}\n{body}");
    let mut cmd = Command::new("timeout");
    cmd.args(["15s", "python3", "-c", &script, OSH_BIN]);
    cmd.args(args);
    let output = cmd.output().expect("execute python3 PTY harness");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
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

#[test]
fn pty_completion_menu_navigation() {
    let root = make_temp_dir("complist");
    let zdotdir = root.join("zdot");
    let workdir = root.join("work");
    fs::create_dir_all(&zdotdir).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    write_isolated_zshrc(&zdotdir);

    fs::write(workdir.join("alpha_one.txt"), b"1").unwrap();
    fs::write(workdir.join("alpha_two.txt"), b"2").unwrap();
    fs::write(workdir.join("alpha_three.txt"), b"3").unwrap();

    let body = r#"
osh_bin, zdotdir, workdir = sys.argv[1], sys.argv[2], sys.argv[3]
pid, master = spawn_osh_pty(osh_bin, zdotdir, workdir)
buf = bytearray()
try:
    pos = read_until(master, buf, b"OSH> ")
    # Type prefix already equal to LCP, then Tab -> menu appears with item 0 highlighted.
    os.write(master, b"echo alpha_\t")
    pos = read_until(master, buf, b"\x1b[7malpha_one.txt\x1b[0m", start_pos=pos)
    # Second Tab selects next candidate (alphabetically: alpha_three.txt).
    os.write(master, b"\t")
    pos = read_until(master, buf, b"\x1b[7malpha_three.txt\x1b[0m", start_pos=pos)
    # First Enter accepts menu selection without executing and clears menu (\x1b[J).
    os.write(master, b"\r")
    pos = read_until(master, buf, b"\x1b[J", start_pos=pos)
    # Second Enter executes `echo alpha_three.txt`.
    os.write(master, b"\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    # Verify Esc cancels menu selection and restores original pre-completion token.
    os.write(master, b"echo alpha_\t")
    pos = read_until(master, buf, b"\x1b[7malpha_one.txt\x1b[0m", start_pos=pos)
    os.write(master, b"\x1b")
    pos = read_until(master, buf, b"\x1b[J", start_pos=pos)
    os.write(master, b"CANCELED\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"exit 0\r")
    rc = wait_and_drain(pid, master, buf)
finally:
    os.close(master)
sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let (ok, transcript, stderr) = run_pty_script(
        body,
        &[zdotdir.to_str().unwrap(), workdir.to_str().unwrap()],
    );
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY completion menu failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    assert!(
        transcript.contains("\x1b[7malpha_one.txt\x1b[0m"),
        "expected reverse-video highlight for first candidate: {transcript:?}"
    );
    assert!(
        transcript.contains("\x1b[7malpha_three.txt\x1b[0m"),
        "expected reverse-video highlight for second candidate: {transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    assert!(
        clean.lines().any(|l| l.trim() == "alpha_three.txt"),
        "expected executed output line 'alpha_three.txt' in {clean:?}"
    );
    assert!(
        clean.lines().any(|l| l.trim() == "alpha_CANCELED"),
        "expected Esc-restored output 'alpha_CANCELED' in {clean:?}"
    );
}

#[test]
fn pty_history_bang_expansion() {
    let root = make_temp_dir("banghist");
    write_isolated_zshrc(&root);

    let body = r#"
osh_bin, zdotdir = sys.argv[1], sys.argv[2]
pid, master = spawn_osh_pty(osh_bin, zdotdir, zdotdir)
buf = bytearray()
try:
    pos = read_until(master, buf, b"OSH> ")
    os.write(master, b"echo first second third\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"echo !$\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"!!\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"echo '!!'\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"exit 0\r")
    rc = wait_and_drain(pid, master, buf)
finally:
    os.close(master)
sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let (ok, transcript, stderr) = run_pty_script(body, &[root.to_str().unwrap()]);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY history bang expansion failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    let lines: Vec<&str> = clean.lines().map(str::trim).collect();
    assert!(
        lines.contains(&"first second third"),
        "missing first command output: {lines:?}"
    );
    let third_count = lines.iter().filter(|&&l| l == "third").count();
    assert!(
        third_count >= 2,
        "expected 'third' output twice (from `echo !$` and `!!`), got {third_count} in {lines:?}"
    );
    assert!(
        lines.contains(&"!!"),
        "expected literal '!!' from single-quoted `echo '!!'`: {lines:?}"
    );
}

#[test]
fn pty_fullscreen_tui_and_sigwinch() {
    let root = make_temp_dir("tui");
    write_isolated_zshrc(&root);

    let tui_script = root.join("mini_tui.py");
    fs::write(
        &tui_script,
        r#"import select, sys, termios, tty
fd = sys.stdin.fileno()
saved = termios.tcgetattr(fd)
try:
    tty.setraw(fd)
    sys.stdout.write("\x1b[?1049h\x1b[2J\x1b[HTUI_READY\r\n")
    sys.stdout.flush()
    r, _, _ = select.select([fd], [], [], 5.0)
    if r:
        sys.stdin.read(1)
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, saved)
    sys.stdout.write("\x1b[?1049l")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    let body = r#"
osh_bin, zdotdir, tui_script = sys.argv[1], sys.argv[2], sys.argv[3]
pid, master = spawn_osh_pty(osh_bin, zdotdir, zdotdir, rows=24, cols=80)
buf = bytearray()
try:
    pos = read_until(master, buf, b"OSH> ")
    # Launch full-screen raw-mode alt-screen child inside interactive osh.
    os.write(master, f"python3 {tui_script}\r".encode())
    pos = read_until(master, buf, b"TUI_READY", start_pos=pos)

    # Resize PTY while child TUI is active (80x24 -> 120x30), then exit TUI.
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
    os.write(master, b"q")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    # Also deliver SIGWINCH directly while idle at the ZLE prompt.
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 100, 0, 0))
    time.sleep(0.08)
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
    time.sleep(0.08)

    os.write(master, b"echo AFTER_TUI_OK:$COLUMNS:$LINES\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"exit 0\r")
    rc = wait_and_drain(pid, master, buf)
finally:
    os.close(master)
sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let (ok, transcript, stderr) = run_pty_script(
        body,
        &[root.to_str().unwrap(), tui_script.to_str().unwrap()],
    );
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY fullscreen TUI/SIGWINCH failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    assert!(
        clean.lines().any(|l| l.trim() == "AFTER_TUI_OK:120:30"),
        "expected clean prompt restore and updated 120x30 size in {clean:?}"
    );
}

#[test]
fn pty_bg_jobs_and_wait() {
    let root = make_temp_dir("bgjobs");
    write_isolated_zshrc(&root);

    let body = r#"
osh_bin, zdotdir = sys.argv[1], sys.argv[2]
pid, master = spawn_osh_pty(osh_bin, zdotdir, zdotdir)
buf = bytearray()
try:
    pos = read_until(master, buf, b"OSH> ")
    os.write(master, b"sleep 0.2 &\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"jobs\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"wait\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"echo JOBS_DONE\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"exit 0\r")
    rc = wait_and_drain(pid, master, buf)
finally:
    os.close(master)
sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let (ok, transcript, stderr) = run_pty_script(body, &[root.to_str().unwrap()]);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY bg jobs/wait failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    assert!(
        clean.contains("[1]") && clean.contains("running"),
        "expected Zsh job table entry `[1]  + running` in {clean:?}"
    );
    assert!(
        clean.lines().any(|l| l.trim() == "JOBS_DONE"),
        "expected JOBS_DONE output after wait in {clean:?}"
    );
}

#[test]
fn pty_zshrc_pipeline_menuselect_and_dot_widget_regression() {
    let root = make_temp_dir("rc_tty_dot");
    fs::write(
        root.join(".zshrc"),
        r#"PROMPT='OSH> '
RPROMPT=''
HISTFILE=/dev/null
# Regression 1: foreground pipeline during `.zshrc` must reclaim TTY (`SIGTTOU` ignored early).
echo rc_pipe | cat >/dev/null
# Regression 2: `zmodload zsh/complist` registers the `menuselect` keymap (Oh-My-Zsh).
zmodload zsh/complist
bindkey -M menuselect '^I' complete-word
# Regression 3: dot-prefixed aliased widgets (`fzf-tab` / plugin wrappers) resolve before builtins.
_inner_dot_widget() { LBUFFER+='DOT_WIDGET_OK'; }
zle -N _inner_dot_widget
zle -A _inner_dot_widget .saved-dot-widget
_outer_dot_widget() { zle .saved-dot-widget; }
zle -N _outer_dot_widget
bindkey '^T' _outer_dot_widget
"#,
    )
    .unwrap();

    let body = r#"
osh_bin, zdotdir = sys.argv[1], sys.argv[2]
pid, master = spawn_osh_pty(osh_bin, zdotdir, zdotdir)
buf = bytearray()
try:
    pos = read_until(master, buf, b"OSH> ")
    # Trigger dot-prefixed aliased widget via Ctrl-T and echo its inserted text.
    os.write(master, b"echo \x14\r")
    pos = read_until(master, buf, b"OSH> ", start_pos=pos)

    os.write(master, b"exit 0\r")
    rc = wait_and_drain(pid, master, buf)
finally:
    os.close(master)
sys.stdout.buffer.write(buf)
sys.exit(rc)
"#;

    let (ok, transcript, stderr) = run_pty_script(body, &[root.to_str().unwrap()]);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY rc pipeline / menuselect / dot-widget failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    assert!(
        !clean.contains("no such keymap"),
        "menuselect keymap must exist after zmodload zsh/complist: {clean:?}"
    );
    assert!(
        clean.lines().any(|l| l.trim() == "DOT_WIDGET_OK"),
        "expected dot-prefixed aliased widget output DOT_WIDGET_OK in {clean:?}"
    );
}
