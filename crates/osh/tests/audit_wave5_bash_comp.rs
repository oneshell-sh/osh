#![forbid(unsafe_code)]

//! Wave 5 integration tests for bare `compopt` inside/outside `-F`,
//! `CompletionItem::no_space`, and `complete -C` external command completion.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use osh_zle::CompletionItem;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-wave5-{tag}-{}-{nanos}", std::process::id()));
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
    try:
        os.close(master)
    except OSError:
        pass
"#
}

#[test]
fn completion_item_no_space_is_distinct_from_is_dir() {
    let plain = CompletionItem::new("alpha");
    assert!(!plain.is_dir);
    assert!(!plain.no_space);

    let ns = CompletionItem::new("key=").with_no_space(true);
    assert!(!ns.is_dir);
    assert!(ns.no_space);
    assert_eq!(ns.insertion.as_bytes(), b"key=");

    let toggled_off = ns.with_no_space(false);
    assert!(!toggled_off.is_dir);
    assert!(!toggled_off.no_space);

    let dir = CompletionItem::dir("sub");
    assert!(dir.is_dir);
    assert!(!dir.no_space);
    assert_eq!(dir.insertion.as_bytes(), b"sub/");
}

#[test]
fn bare_compopt_outside_completion_function_returns_failure() {
    let out = Command::new(OSH_BIN)
        .args(["bash", "--norc", "-c", "compopt -o nospace"])
        .output()
        .expect("spawn osh");
    assert_eq!(out.status.code(), Some(1), "stderr={:?}", out.stderr);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not currently executing completion function"),
        "unexpected stderr: {stderr:?}"
    );
}

#[test]
fn bare_compopt_inside_completion_function_is_per_invocation() {
    let dir = make_temp_dir("compopt");
    fs::write(dir.join("zebra_file.txt"), "z").expect("write zebra_file");
    let rc_file = dir.join("bashrc");
    fs::write(
        &rc_file,
        r#"
PS1='B> '
ns_cmd() { printf "NS:%s\n" "$*"; }
sp_cmd() { printf "SP:%s\n" "$*"; }
df_cmd() { printf "DF:%s\n" "$*"; }

_ns_fn() {
    if [[ "$2" == no* ]]; then
        compopt -o nospace
        COMPREPLY=(no_space_val)
    else
        COMPREPLY=(with_space_val)
    fi
}
complete -F _ns_fn ns_cmd

_sp_fn() {
    if [[ "$2" == ye* ]]; then
        compopt +o nospace
        COMPREPLY=(yes_space_val)
    else
        COMPREPLY=(keep_nospace)
    fi
}
complete -F _sp_fn -o nospace sp_cmd

_df_fn() {
    compopt -o default
    COMPREPLY=()
}
complete -F _df_fn df_cmd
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

    # 1. Bare `compopt -o nospace` suppresses trailing space for this completion.
    os.write(master, b"ns_cmd no\tX\r")
    time.sleep(0.15)
    pos = read_until(master, buf, b"B> ", start=pos)
    t = buf.decode("utf-8", errors="replace")
    assert "NS:no_space_valX" in t, f"expected nospace 'NS:no_space_valX' in {{t!r}}"

    # 2. Stored spec for `ns_cmd` was NOT mutated: next completion without compopt adds a space.
    os.write(master, b"ns_cmd wi\tX\r")
    time.sleep(0.15)
    pos = read_until(master, buf, b"B> ", start=pos)
    t = buf.decode("utf-8", errors="replace")
    assert "NS:with_space_val X" in t, f"expected space 'NS:with_space_val X' in {{t!r}}"

    # 3. Bare `compopt +o nospace` re-enables trailing space for this completion.
    os.write(master, b"sp_cmd ye\tX\r")
    time.sleep(0.15)
    pos = read_until(master, buf, b"B> ", start=pos)
    t = buf.decode("utf-8", errors="replace")
    assert "SP:yes_space_val X" in t, f"expected space 'SP:yes_space_val X' in {{t!r}}"

    # 4. Stored `-o nospace` on `sp_cmd` was NOT mutated: next completion omits the space.
    os.write(master, b"sp_cmd ke\tX\r")
    time.sleep(0.15)
    pos = read_until(master, buf, b"B> ", start=pos)
    t = buf.decode("utf-8", errors="replace")
    assert "SP:keep_nospaceX" in t, f"expected nospace 'SP:keep_nospaceX' in {{t!r}}"

    # 5. Bare `compopt -o default` falls back to filesystem completion when COMPREPLY is empty.
    os.write(master, b"df_cmd zebra_\t\r")
    time.sleep(0.15)
    pos = read_until(master, buf, b"B> ", start=pos)
    t = buf.decode("utf-8", errors="replace")
    assert "DF:zebra_file.txt" in t, f"expected -o default fallback in {{t!r}}"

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
fn complete_dash_c_executes_external_command_with_exported_env() {
    let dir = make_temp_dir("comp_c");
    let helper = dir.join("completer.sh");
    fs::write(
        &helper,
        r#"#!/bin/sh
printf 'cmd=%s\ncur=%s\nprev=%s\nline=<%s>\npoint=%s\ntype=%s\nkey=%s\n' \
    "$1" "$2" "$3" "$COMP_LINE" "$COMP_POINT" "$COMP_TYPE" "$COMP_KEY" > "$CC_STATE"
printf 'pick_one\r\npick_one\r\nskip_me\r\n'
"#,
    )
    .expect("write helper");
    let mut perms = fs::metadata(&helper).expect("stat helper").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&helper, perms).expect("chmod helper");

    let state_file = dir.join("cc_state.txt");
    let rc_file = dir.join("bashrc");
    fs::write(
        &rc_file,
        format!(
            r#"
PS1='B> '
cctool() {{ printf "CC:<%s>\n" "$*"; }}
complete -C '{}' -X 'skip_*' -P 'p_' -S '_s' cctool
"#,
            helper.display()
        ),
    )
    .expect("write bashrc");

    let py = format!(
        r#"{}
osh = sys.argv[1]
rcfile = sys.argv[2]
state_file = sys.argv[3]
env = os.environ.copy()
env["CC_STATE"] = state_file
master, proc = spawn_pty([osh, "bash", "--rcfile", rcfile, "-i"], env=env)
buf = bytearray()
try:
    pos = read_until(master, buf, b"B> ")
    os.write(master, b"cctool arg\t")
    time.sleep(0.35)
    os.write(master, b"\r")
    pos = read_until(master, buf, b"B> ", start=pos)
    os.write(master, b"exit 0\r")
finally:
    drain_and_close(master, proc)
transcript = buf.decode("utf-8", errors="replace")
assert "CC:<p_pick_one_s>" in transcript, f"missing CC:<p_pick_one_s> in {{transcript!r}}"
assert "skip_me" not in transcript, f"expected -X to filter skip_me in {{transcript!r}}"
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

    let ctx = fs::read_to_string(&state_file).expect("read complete -C state");
    assert!(ctx.contains("cmd=cctool"), "ctx={ctx:?}");
    assert!(ctx.contains("cur=arg"), "ctx={ctx:?}");
    assert!(ctx.contains("prev=cctool"), "ctx={ctx:?}");
    assert!(ctx.contains("line=<cctool arg>"), "ctx={ctx:?}");
    assert!(ctx.contains("point=10"), "ctx={ctx:?}");
    assert!(ctx.contains("type=9"), "ctx={ctx:?}");
    assert!(ctx.contains("key=9"), "ctx={ctx:?}");
    let _ = fs::remove_dir_all(&dir);
}
