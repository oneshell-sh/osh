#![forbid(unsafe_code)]

//! Wave 1 Zsh Core & Completion audit regression tests:
//! 1. Interactive `<TAB>` completion routing for `WidgetKind::Completion` via PTY (`compinit -u -D`).
//! 2. Zsh glob qualifiers (`p`, `=`, `L`, `a`/`m`/`c`, `l`, `d`, `+func`) matching `/usr/bin/zsh`.
//! 3. Gating `stat`/`zstat` on `zsh/stat` and `zsh/system` builtins on `zsh/system`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const ZSH_BIN: &str = "/usr/bin/zsh";

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-w1-{tag}-{}-{nanos}", std::process::id()));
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

#[test]
fn pty_compinit_tab_completes_widget_kind_completion_without_errors() {
    let zdotdir = make_temp_dir("compinit-tab");
    fs::write(
        zdotdir.join(".zshrc"),
        r#"
PROMPT='W1> '
autoload -Uz compinit
compinit -u -D
_mytool() { compadd -- alpha beta; }
compdef _mytool mytool
mytool() { print -r -- "CALLED:$1:"; }
"#,
    )
    .expect("write .zshrc");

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
    [osh_bin, "zsh", "-i"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=env,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)

buf = bytearray()

def read_until(needle: bytes, timeout: float = 30.0, start_pos: int = 0) -> int:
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
        f"timeout waiting for {needle!r} from offset {start_pos}; transcript={bytes(buf)!r}"
    )

try:
    pos = read_until(b"W1> ")
    # Type `mytool a`, press <TAB>, then press <CR>.
    os.write(master, b"mytool a")
    time.sleep(0.15)
    os.write(master, b"\t")
    time.sleep(0.4)
    os.write(master, b"\r")
    pos = read_until(b"CALLED:", start_pos=pos)
    pos = read_until(b"W1> ", start_pos=pos)

    os.write(master, b"exit 0\r")
    rc = proc.wait(timeout=5.0)
    for _ in range(10):
        r, _, _ = select.select([master], [], [], 0.05)
        if not r:
            break
        try:
            chunk = os.read(master, 8192)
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

    let output = Command::new("python3")
        .args(["-c", py_driver, OSH_BIN])
        .arg(&zdotdir)
        .output()
        .expect("run PTY compinit tab driver");
    let _ = fs::remove_dir_all(&zdotdir);

    let transcript = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let clean = strip_ansi(&transcript);
    assert!(
        output.status.success(),
        "PTY tab completion failed (status={:?})\nstderr:\n{stderr}\ntranscript:\n{clean:?}",
        output.status
    );
    assert!(
        !clean.contains("_main_complete"),
        "unexpected _main_complete error in PTY transcript:\n{clean}"
    );
    assert!(
        clean.contains("CALLED:alpha:"),
        "expected TAB completion to complete `mytool a` -> `mytool alpha `, got:\n{clean}"
    );
    assert!(
        clean.contains("mytool alpha "),
        "expected trailing space inserted after unique match `mytool alpha `, got:\n{clean}"
    );
}

#[test]
fn glob_qualifiers_match_zsh_5_9() {
    if !Path::new(ZSH_BIN).is_file() {
        return;
    }
    let dir = make_temp_dir("glob-quals");
    let setup = r#"
import os, socket, subprocess, sys, time
d = sys.argv[1]
open(os.path.join(d, "empty"), "wb").close()
with open(os.path.join(d, "ten"), "wb") as f:
    f.write(b"1234567890")
os.link(os.path.join(d, "ten"), os.path.join(d, "ten_hl"))
with open(os.path.join(d, "p512"), "wb") as f:
    f.write(b"\0" * 512)
with open(os.path.join(d, "p513"), "wb") as f:
    f.write(b"\0" * 513)
with open(os.path.join(d, "k1024"), "wb") as f:
    f.write(b"\0" * 1024)
with open(os.path.join(d, "k1025"), "wb") as f:
    f.write(b"\0" * 1025)
os.mkfifo(os.path.join(d, "fifo"))
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.bind(os.path.join(d, "sock"))
sock.close()
now = time.time()
old15 = os.path.join(d, "old15")
old10 = os.path.join(d, "old10")
h2 = os.path.join(d, "h2")
s90 = os.path.join(d, "s90")
for p, age in [(old15, 15 * 86400 + 60), (old10, 10 * 86400 + 60), (h2, 2 * 3600 + 60), (s90, 90)]:
    open(p, "wb").close()
    os.utime(p, (now - age, now - age))
print(os.stat(d).st_dev)
"#;
    let setup_out = Command::new("python3")
        .args(["-c", setup])
        .arg(&dir)
        .output()
        .expect("setup glob qualifier fixture");
    assert!(
        setup_out.status.success(),
        "fixture setup failed: {}",
        String::from_utf8_lossy(&setup_out.stderr)
    );
    let dev = String::from_utf8_lossy(&setup_out.stdout)
        .trim()
        .parse::<u64>()
        .expect("parse st_dev");

    let script = format!(
        r#"
cd {d} || exit 1
myq() {{ [[ $REPLY == ten* ]] }}
print -r -- "m+10:" *(m+10N:t)
print -r -- "m10:" *(m10N:t)
print -r -- "m-1:" *(m-1N:t)
print -r -- "mh+1:" *(mh+1N:t)
print -r -- "mm+1:" *(mm+1N:t)
print -r -- "ms+60:" *(ms+60N:t)
print -r -- "a+10:" *(a+10N:t)
print -r -- "dot_L+0:" *(.L+0N:t)
print -r -- "L0:" *(L0N:t)
print -r -- "L10:" *(L10N:t)
print -r -- "L-11:" *(L-11N:t)
print -r -- "Lk1:" *(Lk1N:t)
print -r -- "Lk+1:" *(Lk+1N:t)
print -r -- "Lk-1:" *(Lk-1N:t)
print -r -- "Lp1:" *(Lp1N:t)
print -r -- "Lp+1:" *(Lp+1N:t)
print -r -- "l+1:" *(l+1N:t)
print -r -- "l1:" *(l1N:t)
print -r -- "p:" *(pN:t)
print -r -- "sock:" *(=N:t)
print -r -- "bdev:" *(%bN:t)
print -r -- "cdev:" *(%cN:t)
print -r -- "dev_eq:" *(d{dev}N:t)
print -r -- "dev_ne:" *(d{dev_ne}N:t)
print -r -- "plus_fn:" *(N+myq:t)
"#,
        d = dir.display(),
        dev = dev,
        dev_ne = dev + 1,
    );

    let zsh_out = Command::new(ZSH_BIN)
        .args(["-fc", &script])
        .output()
        .expect("run /usr/bin/zsh");
    let osh_out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .output()
        .expect("run osh zsh");
    let _ = fs::remove_dir_all(&dir);

    assert!(
        zsh_out.status.success(),
        "zsh failed: {}",
        String::from_utf8_lossy(&zsh_out.stderr)
    );
    assert!(
        osh_out.status.success(),
        "osh failed: {}",
        String::from_utf8_lossy(&osh_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&osh_out.stdout),
        String::from_utf8_lossy(&zsh_out.stdout),
        "glob qualifier output mismatch vs /usr/bin/zsh"
    );
}

#[test]
fn stat_and_zsh_system_builtins_are_gated_until_zmodload() {
    let stat_fmt = if cfg!(target_os = "macos") {
        "-f '%z'"
    } else {
        "-c '%s'"
    };
    let script = format!(
        r#"
whence -w stat zstat sysopen sysread syswrite zsystem
ext_sz=$(/usr/bin/stat {stat_fmt} /etc/hosts)
got_sz=$(stat {stat_fmt} /etc/hosts)
print -r -- "EXT_EQ:$(( got_sz == ext_sz ))"
zmodload zsh/stat
whence -w stat zstat
z_sz=$(zstat +size /etc/hosts)
print -r -- "ZSTAT_EQ:$(( z_sz == ext_sz ))"
zmodload zsh/system
whence -w sysopen sysread syswrite zsystem
"#
    );

    let osh_out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .output()
        .expect("run osh stat/system gating check");
    let stdout = String::from_utf8_lossy(&osh_out.stdout);
    let stderr = String::from_utf8_lossy(&osh_out.stderr);
    assert!(
        osh_out.status.success(),
        "gating script failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        osh_out.status
    );
    assert_eq!(
        stdout,
        "\
stat: command
zstat: none
sysopen: none
sysread: none
syswrite: none
zsystem: none
EXT_EQ:1
stat: builtin
zstat: builtin
ZSTAT_EQ:1
sysopen: builtin
sysread: builtin
syswrite: builtin
zsystem: builtin
"
    );
}
