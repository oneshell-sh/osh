#![forbid(unsafe_code)]

//! PTY regression tests for interactive multi-column completion menus after
//! `compinit` (`WidgetKind::Completion`), including groups/descriptions/messages,
//! `setopt noalwayslastprompt` (`comptest`) parity, and in-place `zle redisplay`.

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
    let dir = std::env::temp_dir().join(format!(
        "osh-compinit-menu-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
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

fn run_pty(
    zdotdir: &std::path::Path,
    workdir: &std::path::Path,
    script_body: &str,
) -> (bool, String, String) {
    let driver = format!(
        r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin, zdotdir, workdir = sys.argv[1], sys.argv[2], sys.argv[3]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
env = os.environ.copy()
env["ZDOTDIR"] = zdotdir
env["TERM"] = "xterm-256color"
env["OSH_TERM_INTEGRATION"] = "0"

proc = subprocess.Popen(
    [osh_bin, "zsh", "-i"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    cwd=workdir,
    env=env,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)
buf = bytearray()

def read_until(needle: bytes, timeout: float = 10.0, start_pos: int = 0) -> int:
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
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(f"timeout waiting for {{needle!r}} from {{start_pos}}; tail={{bytes(buf[start_pos:])!r}}")

def drain(timeout: float = 0.25) -> bytes:
    start = len(buf)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.05, rem))
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    return bytes(buf[start:])

def wait_and_exit() -> int:
    os.write(master, b"exit 0\r")
    deadline = time.monotonic() + 5.0
    while proc.poll() is None and time.monotonic() < deadline:
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                chunk = os.read(master, 8192)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    rc = proc.wait(timeout=2.0)
    drain(0.2)
    return rc

try:
{script_body}
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()

sys.stdout.buffer.write(buf)
sys.exit(rc)
"#
    );

    let out = Command::new("python3")
        .args(["-c", &driver, OSH_BIN])
        .arg(zdotdir)
        .arg(workdir)
        .output()
        .expect("run python pty driver");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn pty_compinit_tab_renders_multicol_menu_and_navigates() {
    let root = make_temp_dir("multicol");
    let zdotdir = root.join("zdot");
    let workdir = root.join("work");
    fs::create_dir_all(&zdotdir).expect("create zdotdir");
    fs::create_dir_all(&workdir).expect("create workdir");
    for d in ["alpha", "beta", "delta", "epsilon", "gamma"] {
        fs::create_dir_all(workdir.join(d)).expect("create subdir");
    }
    fs::write(
        zdotdir.join(".zshrc"),
        r#"
PROMPT='CM> '
autoload -Uz compinit
compinit -u -D
_show() { compadd -f -- alpha beta delta epsilon gamma; }
compdef _show show
show() { print -r -- "GOT:$1"; }
"#,
    )
    .expect("write .zshrc");

    let body = r#"
    pos = read_until(b"CM> ")
    os.write(master, b"show ")
    drain(0.15)
    tab1_start = len(buf)
    os.write(master, b"\t")
    pos = read_until(b"gamma/", start_pos=tab1_start)
    drain(0.15)
    tab1 = bytes(buf[tab1_start:]).decode("utf-8", "replace")

    # Second Tab selects first item with reverse-video highlight.
    tab2_start = len(buf)
    os.write(master, b"\t")
    pos = read_until(b"\x1b[7malpha/\x1b[0m", start_pos=tab2_start)
    drain(0.1)

    # Right arrow moves selection to beta/.
    os.write(master, b"\x1b[C")
    pos = read_until(b"\x1b[7mbeta/\x1b[0m", start_pos=pos)
    drain(0.1)

    # First Enter accepts menu selection without executing; second Enter executes.
    os.write(master, b"\r")
    pos = read_until(b"\x1b[J", start_pos=pos)
    drain(0.1)
    os.write(master, b"\r")
    pos = read_until(b"GOT:beta/", start_pos=pos)
    pos = read_until(b"CM> ", start_pos=pos)

    # Esc cancels menu selection and restores original buffer `show `.
    os.write(master, b"show ")
    drain(0.1)
    os.write(master, b"\t")
    read_until(b"gamma/", start_pos=pos)
    os.write(master, b"\t")
    pos_sel = read_until(b"\x1b[7malpha/\x1b[0m", start_pos=pos)
    os.write(master, b"\x1b")
    read_until(b"\x1b[J", start_pos=pos_sel)
    os.write(master, b"CANCELED\r")
    pos = read_until(b"GOT:CANCELED", start_pos=pos_sel)
    read_until(b"CM> ", start_pos=pos)

    rc = wait_and_exit()
    # Emit tab1 marker for Rust assertions via stderr.
    sys.stderr.write("TAB1=" + repr(tab1))
"#;

    let (ok, transcript, stderr) = run_pty(&zdotdir, &workdir, body);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY compinit multi-column menu failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    assert!(
        clean
            .lines()
            .any(|l| { l.contains("alpha/") && l.contains("beta/") && l.contains("gamma/") }),
        "expected multi-column row containing alpha/, beta/, gamma/ on one line; stderr={stderr}\nclean={clean:?}"
    );
    assert!(
        clean.contains("GOT:beta/"),
        "expected Right arrow selection beta/ to execute; clean={clean:?}"
    );
    assert!(
        clean.contains("GOT:CANCELED"),
        "expected Esc cancel to restore buffer before CANCELED; clean={clean:?}"
    );
}

#[test]
fn pty_compinit_unambiguous_prefix_shows_multicol_list() {
    let root = make_temp_dir("unambig");
    let zdotdir = root.join("zdot");
    let workdir = root.join("work");
    fs::create_dir_all(&zdotdir).expect("create zdotdir");
    fs::create_dir_all(&workdir).expect("create workdir");
    fs::create_dir_all(workdir.join("osh")).expect("create osh");
    fs::create_dir_all(workdir.join("osh-blood")).expect("create osh-blood");
    fs::write(
        zdotdir.join(".zshrc"),
        r#"
PROMPT='CM> '
autoload -Uz compinit
compinit -u -D
"#,
    )
    .expect("write .zshrc");

    let body = r#"
    read_until(b"CM> ")
    os.write(master, b"echo o")
    drain(0.15)
    t1 = len(buf)
    os.write(master, b"\t")
    read_until(b"osh-blood/", start_pos=t1)
    drain(0.15)
    os.write(master, b"\x03")
    drain(0.1)
    rc = wait_and_exit()
"#;

    let (ok, transcript, stderr) = run_pty(&zdotdir, &workdir, body);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY unambiguous prefix menu failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    assert!(
        clean
            .lines()
            .any(|l| l.contains("osh/") && l.contains("osh-blood/")),
        "expected osh/ and osh-blood/ on one multi-column line; clean={clean:?}"
    );
    assert!(
        clean.contains("echo osh"),
        "expected unambiguous prefix echo osh inserted; clean={clean:?}"
    );
}

#[test]
fn pty_compinit_groups_descriptions_and_messages() {
    let root = make_temp_dir("groups");
    let zdotdir = root.join("zdot");
    let workdir = root.join("work");
    fs::create_dir_all(&zdotdir).expect("create zdotdir");
    fs::create_dir_all(&workdir).expect("create workdir");
    fs::write(
        zdotdir.join(".zshrc"),
        r#"
PROMPT='CM> '
autoload -Uz compinit
compinit -u -D
_mycmd() {
    local -a d=('run  -- run task' 'rm   -- remove')
    compadd -X 'commands' -l -d d -- run rm
}
compdef _mycmd mycmd
mycmd() { print -r -- "CMD:$1"; }
_emptycmd() { compadd -x 'nothing here'; }
compdef _emptycmd emptycmd
emptycmd() { print -r -- "EMPTY:$1"; }
"#,
    )
    .expect("write .zshrc");

    let body = r#"
    pos = read_until(b"CM> ")
    os.write(master, b"mycmd ")
    drain(0.15)
    os.write(master, b"\t")
    # Wait for initial multi-column list.
    pos = read_until(b"commands", start_pos=pos)
    pos = read_until(b"run  -- run task", start_pos=pos)
    # Down selects first item (sorted: `rm   -- remove`), then Down selects `run  -- run task`.
    os.write(master, b"\x1b[B")
    pos = read_until(b"\x1b[7mrm   -- remove\x1b[0m", start_pos=pos)
    os.write(master, b"\x1b[B")
    pos = read_until(b"\x1b[7mrun  -- run task\x1b[0m", start_pos=pos)
    os.write(master, b"\r")
    pos = read_until(b"\x1b[J", start_pos=pos)
    os.write(master, b"\r")
    pos = read_until(b"CMD:run", start_pos=pos)
    pos = read_until(b"CM> ", start_pos=pos)

    # Message-only overlay: next typed key must still insert normally.
    os.write(master, b"emptycmd ")
    drain(0.15)
    os.write(master, b"\t")
    pos = read_until(b"nothing here", start_pos=pos)
    os.write(master, b"ok\r")
    pos = read_until(b"EMPTY:ok", start_pos=pos)
    read_until(b"CM> ", start_pos=pos)

    rc = wait_and_exit()
"#;

    let (ok, transcript, stderr) = run_pty(&zdotdir, &workdir, body);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY groups/descriptions/messages failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    let clean = strip_ansi(&transcript);
    assert!(
        clean.contains("commands"),
        "missing group header: {clean:?}"
    );
    assert!(
        clean.contains("CMD:run"),
        "missing selected execution: {clean:?}"
    );
    assert!(
        clean.contains("nothing here"),
        "missing -x message: {clean:?}"
    );
    assert!(
        clean.contains("EMPTY:ok"),
        "next key after -x message was swallowed: {clean:?}"
    );
}

#[test]
fn pty_compinit_noalwayslastprompt_keeps_direct_stdout() {
    let root = make_temp_dir("noalp");
    let zdotdir = root.join("zdot");
    let workdir = root.join("work");
    fs::create_dir_all(&zdotdir).expect("create zdotdir");
    fs::create_dir_all(&workdir).expect("create workdir");
    fs::create_dir_all(workdir.join("alpha")).expect("create alpha");
    fs::create_dir_all(workdir.join("beta")).expect("create beta");
    fs::write(
        zdotdir.join(".zshrc"),
        r#"
PROMPT='CM> '
setopt noalwayslastprompt
autoload -Uz compinit
compinit -u -D
"#,
    )
    .expect("write .zshrc");

    let body = r#"
    read_until(b"CM> ")
    os.write(master, b"ls ")
    drain(0.15)
    t1 = len(buf)
    os.write(master, b"\t")
    read_until(b"beta", start_pos=t1)
    drain(0.15)
    tab1 = bytes(buf[t1:]).decode("utf-8", "replace")
    os.write(master, b"\x03")
    drain(0.1)
    rc = wait_and_exit()
    sys.stderr.write("TAB1=" + repr(tab1))
"#;

    let (ok, transcript, stderr) = run_pty(&zdotdir, &workdir, body);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY noalwayslastprompt failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
    assert!(
        stderr.contains("alpha") && stderr.contains("beta") && stderr.contains("\\r\\n"),
        "expected direct stdout list under noalwayslastprompt; stderr={stderr}"
    );
    assert!(
        !transcript.contains("\x1b[7malpha"),
        "noalwayslastprompt should not emit menu-select highlight on first Tab: {transcript:?}"
    );
}

#[test]
fn pty_zle_redisplay_does_not_clear_screen() {
    let root = make_temp_dir("redisplay");
    let zdotdir = root.join("zdot");
    let workdir = root.join("work");
    fs::create_dir_all(&zdotdir).expect("create zdotdir");
    fs::create_dir_all(&workdir).expect("create workdir");
    fs::write(
        zdotdir.join(".zshrc"),
        r#"
PROMPT='CM> '
my_refresh() { zle redisplay; }
zle -N my_refresh
bindkey '^X' my_refresh
"#,
    )
    .expect("write .zshrc");

    let body = r#"
    pos = read_until(b"CM> ")
    os.write(master, b"hello")
    drain(0.15)
    start = len(buf)
    os.write(master, b"\x18")
    read_until(b"CM> hello", start_pos=start)
    drain(0.15)
    chunk = bytes(buf[start:])
    if b"\x1b[2J\x1b[H" in chunk:
        raise AssertionError(f"zle redisplay emitted full screen clear: {chunk!r}")
    os.write(master, b"\x03")
    drain(0.1)
    rc = wait_and_exit()
"#;

    let (ok, transcript, stderr) = run_pty(&zdotdir, &workdir, body);
    let _ = fs::remove_dir_all(&root);

    assert!(
        ok,
        "PTY zle redisplay failed\nstderr={stderr}\ntranscript={transcript:?}"
    );
}
