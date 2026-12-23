#![forbid(unsafe_code)]

//! Wave 4 integration tests for Bash programmable Tab completion (`complete -F`/`-W`/`-G`/
//! `-A`/`-P`/`-S`/`-D`/`-o`/rc=124) and `read -e -i` TTY line prefill.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-wave4-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_pty_py(script: &str, args: &[&str]) -> String {
    let mut cmd = Command::new("python3");
    cmd.arg("-c").arg(script).arg(OSH_BIN);
    for arg in args {
        cmd.arg(arg);
    }
    let out = cmd.output().expect("spawn python3 PTY driver");
    assert!(
        out.status.success(),
        "pty test failed (rc={:?})\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn pty_helper_header() -> &'static str {
    r#"
import errno, fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time

def spawn_pty(argv, env=None, cwd=None):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
    proc = subprocess.Popen(
        argv,
        stdin=slave, stdout=slave, stderr=slave,
        env=env, cwd=cwd,
        close_fds=True, start_new_session=True,
    )
    os.close(slave)
    return master, proc

def read_until(master, buf, needle, timeout=5.0, start=0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start)
        if idx != -1:
            return idx + len(needle)
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.15, rem))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError as e:
                if e.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(f"timeout waiting for {needle!r} from {start}; buf={bytes(buf)!r}")

def drain_and_close(master, proc):
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        r, _, _ = select.select([master], [], [], 0.1)
        if r:
            try:
                if not os.read(master, 4096):
                    break
            except OSError:
                break
        if proc.poll() is not None and not r:
            break
    try:
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            try:
                proc.kill()
            except OSError:
                pass
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
    os.close(master)
"#
}

#[test]
fn bash_complete_function_sets_comp_vars_and_completes_reply() {
    let dir = make_temp_dir("compfn");
    let rc_file = dir.join("bashrc");
    fs::write(
        &rc_file,
        r#"
PS1='B> '
_my_tool() {
    printf '\nCTX cmd=%s cur=%s prev=%s cword=%s point=%s words=%s line=<%s>\n' \
        "$1" "$2" "$3" "$COMP_CWORD" "$COMP_POINT" "${COMP_WORDS[*]}" "$COMP_LINE" > "$STATE_FILE"
    COMPREPLY=(unique_target)
}
complete -F _my_tool mytool
"#,
    )
    .expect("write bashrc");
    let state_file = dir.join("ctx.txt");

    let py = format!(
        r#"{}
osh = sys.argv[1]
rcfile = sys.argv[2]
state_file = sys.argv[3]
env = os.environ.copy()
env["STATE_FILE"] = state_file
master, proc = spawn_pty([osh, "bash", "--rcfile", rcfile, "-i"], env=env)
buf = bytearray()
try:
    pos = read_until(master, buf, b"B> ")
    os.write(master, b"mytool un\t")
    time.sleep(0.35)
    os.write(master, b"\r")
    pos = read_until(master, buf, b"B> ", start=pos)
    os.write(master, b"exit 0\r")
    drain_and_close(master, proc)
except Exception:
    drain_and_close(master, proc)
    raise
transcript = buf.decode("utf-8", errors="replace")
assert "unique_target" in transcript, f"missing unique_target in {{transcript!r}}"
assert proc.returncode == 0, f"rc={{proc.returncode}}"
"#,
        pty_helper_header()
    );
    let _ = run_pty_py(
        &py,
        &[
            rc_file.to_str().expect("rcfile str"),
            state_file.to_str().expect("state str"),
        ],
    );

    let ctx = fs::read_to_string(&state_file).expect("read completion context");
    assert!(ctx.contains("cmd=mytool"), "ctx={ctx:?}");
    assert!(ctx.contains("cur=un"), "ctx={ctx:?}");
    assert!(ctx.contains("prev=mytool"), "ctx={ctx:?}");
    assert!(ctx.contains("cword=1"), "ctx={ctx:?}");
    assert!(ctx.contains("point=9"), "ctx={ctx:?}");
    assert!(ctx.contains("words=mytool un"), "ctx={ctx:?}");
    assert!(ctx.contains("line=<mytool un>"), "ctx={ctx:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bash_complete_wordlist_prefix_suffix_default_and_rc124_reload() {
    let dir = make_temp_dir("compspecs");
    fs::write(dir.join("alpha_file.txt"), "a").expect("write alpha_file");
    let rc_file = dir.join("bashrc");
    fs::write(
        &rc_file,
        r#"
PS1='B> '
svc() { printf "SVC:%s\n" "$*"; }
kvcmd() { printf "KV:%s\n" "$*"; }
defcmd() { printf "DEF:%s\n" "$*"; }
lazycmd() { printf "LAZY:%s\n" "$*"; }
complete -W "start status stop" -P "pre_" -S "_suf" svc
_nospace_fn() { COMPREPLY=(key=val); }
complete -F _nospace_fn -o nospace kvcmd
_empty_with_def() { COMPREPLY=(); }
complete -F _empty_with_def -o default defcmd
_loader() {
    complete -W "reloaded_once" "$1"
    return 124
}
complete -D -F _loader
"#,
    )
    .expect("write bashrc");

    let py = format!(
        r#"{}
osh = sys.argv[1]
rcfile = sys.argv[2]
workdir = sys.argv[3]
master, proc = spawn_pty([osh, "bash", "--rcfile", rcfile, "-i"], cwd=workdir)
buf = bytearray()
try:
    pos = read_until(master, buf, b"B> ")

    # 1. -W + -P + -S unique match
    os.write(master, b"svc stat\t")
    time.sleep(0.25)
    os.write(master, b"\r")
    pos = read_until(master, buf, b"B> ", start=pos)
    t1 = buf.decode("utf-8", errors="replace")
    assert "SVC:pre_status_suf" in t1, f"missing -W/-P/-S match in {{t1!r}}"

    # 2. -o nospace omits trailing space before typed 'X'
    os.write(master, b"kvcmd k\tX\r")
    time.sleep(0.1)
    pos = read_until(master, buf, b"B> ", start=pos)
    t2 = buf.decode("utf-8", errors="replace")
    assert "KV:key=valX" in t2, f"expected nospace 'KV:key=valX' in {{t2!r}}"

    # 3. -o default falls back to filesystem completion when COMPREPLY is empty
    os.write(master, b"defcmd alpha_\t\r")
    time.sleep(0.1)
    pos = read_until(master, buf, b"B> ", start=pos)
    t3 = buf.decode("utf-8", errors="replace")
    assert "DEF:alpha_file.txt" in t3, f"expected -o default fallback in {{t3!r}}"

    # 4. -D loader returning 124 installs spec and retries once
    os.write(master, b"lazycmd rel\t\r")
    time.sleep(0.1)
    pos = read_until(master, buf, b"B> ", start=pos)
    t4 = buf.decode("utf-8", errors="replace")
    assert "LAZY:reloaded_once" in t4, f"expected rc=124 reload completion in {{t4!r}}"

    os.write(master, b"exit 0\r")
    drain_and_close(master, proc)
except Exception:
    drain_and_close(master, proc)
    raise
assert proc.returncode == 0, f"rc={{proc.returncode}}"
"#,
        pty_helper_header()
    );
    let _ = run_pty_py(
        &py,
        &[
            rc_file.to_str().expect("rcfile str"),
            dir.to_str().expect("dir str"),
        ],
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bash_read_e_i_prefill_on_pty_and_nontty_fallback() {
    let py = format!(
        r#"{}
osh = sys.argv[1]

def run_case(script, keys):
    master, proc = spawn_pty([osh, "bash", "--norc", "-c", script])
    buf = bytearray()
    try:
        read_until(master, buf, b"P:")
        time.sleep(0.1)
        os.write(master, keys)
        read_until(master, buf, b"END", start=0)
        drain_and_close(master, proc)
    except Exception:
        drain_and_close(master, proc)
        raise
    assert proc.returncode == 0, f"rc={{proc.returncode}} buf={{bytes(buf)!r}}"
    return buf.decode("utf-8", errors="replace")

# Case 1: Enter accepts prefilled text "hello"
out1 = run_case('read -e -p "P:" -i "hello" val; printf "<%s>END\n" "$val"', b"\r")
assert "<hello>END" in out1, f"case1={{out1!r}}"

# Case 2: Backspace + "world" produces "hellworld"
out2 = run_case('read -e -p "P:" -i "hello" val; printf "<%s>END\n" "$val"', b"\x7fworld\r")
assert "<hellworld>END" in out2, f"case2={{out2!r}}"

# Case 3: Ctrl-A + "X" inserts at start -> "Xhello"
out3 = run_case('read -e -p "P:" -i "hello" val; printf "<%s>END\n" "$val"', b"\x01X\r")
assert "<Xhello>END" in out3, f"case3={{out3!r}}"

# Case 4: Left arrow + "Z" edits mid-line -> "hellZo"
out4 = run_case('read -e -p "P:" -i "hello" val; printf "<%s>END\n" "$val"', b"\x1b[DZ\r")
assert "<hellZo>END" in out4, f"case4={{out4!r}}"

# Case 5: Ctrl-U clears buffer, then Ctrl-D triggers EOF (rc=1)
master, proc = spawn_pty([osh, "bash", "--norc", "-c", 'read -e -p "P:" -i "hello" val; printf "RC=%dEND\n" "$?"'])
buf = bytearray()
try:
    read_until(master, buf, b"P:")
    time.sleep(0.1)
    os.write(master, b"\x15\x04")
    read_until(master, buf, b"END")
    drain_and_close(master, proc)
except Exception:
    drain_and_close(master, proc)
    raise
out5 = buf.decode("utf-8", errors="replace")
assert "RC=1END" in out5, f"case5={{out5!r}}"
"#,
        pty_helper_header()
    );
    let _ = run_pty_py(&py, &[]);

    // Non-TTY fallback: `-i` is ignored when stdin is a pipe.
    let mut child = Command::new(OSH_BIN)
        .args([
            "bash",
            "--norc",
            "-c",
            r#"read -e -i "ignored_prefill" val; printf "<%s>" "$val""#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh non-tty read");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().expect("child stdin");
        stdin.write_all(b"piped_line\n").expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait osh");
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "<piped_line>");
}

#[test]
fn bash_complete_glob_and_actions_smoke() {
    let dir = make_temp_dir("glob");
    fs::write(dir.join("one.log"), "1").expect("write one.log");
    fs::write(dir.join("two.log"), "2").expect("write two.log");
    fs::write(dir.join("other.txt"), "3").expect("write other.txt");
    let rc_file = dir.join("bashrc");
    fs::write(
        &rc_file,
        r#"
PS1='B> '
logcmd() { printf "LOG:%s\n" "$*"; }
xcmd() { printf "X:%s\n" "$*"; }
complete -G "*.log" logcmd
complete -W "alpha beta" -X "b*" xcmd
"#,
    )
    .expect("write bashrc");

    let py = format!(
        r#"{}
osh = sys.argv[1]
rcfile = sys.argv[2]
workdir = sys.argv[3]
master, proc = spawn_pty([osh, "bash", "--rcfile", rcfile, "-i"], cwd=workdir)
buf = bytearray()
try:
    pos = read_until(master, buf, b"B> ")
    os.write(master, b"logcmd o\t\r")
    time.sleep(0.1)
    pos = read_until(master, buf, b"B> ", start=pos)
    t1 = buf.decode("utf-8", errors="replace")
    assert "LOG:one.log" in t1, f"expected LOG:one.log from -G in {{t1!r}}"

    os.write(master, b"xcmd \t\r")
    time.sleep(0.1)
    pos = read_until(master, buf, b"B> ", start=pos)
    t2 = buf.decode("utf-8", errors="replace")
    assert "X:alpha" in t2 and "X:beta" not in t2, f"expected -X to filter beta in {{t2!r}}"

    os.write(master, b"exit 0\r")
    drain_and_close(master, proc)
except Exception:
    drain_and_close(master, proc)
    raise
assert proc.returncode == 0, f"rc={{proc.returncode}}"
"#,
        pty_helper_header()
    );
    let _ = run_pty_py(
        &py,
        &[
            rc_file.to_str().expect("rcfile str"),
            Path::new(&dir).to_str().expect("dir str"),
        ],
    );
    let _ = fs::remove_dir_all(&dir);
}
