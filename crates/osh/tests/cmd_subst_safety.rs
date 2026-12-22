#![forbid(unsafe_code)]

//! Regression tests for command-substitution fast paths and `posix_spawn` signal handling:
//! - Finding #3: large `printf` / builtin output never deadlocks on single-threaded OS pipes.
//! - Finding #4: `printf %n` (and positional/flag/length variants) never mutates parent state.
//! - Finding #6: interactive shells reset ignored job-control signals via `posix_spawn`
//!   while preserving explicit user `trap '' SIG`.
//! - Finding #10: env-assignment expansion errors (`nounset`) never leak pipe FDs.
//! - Finding #11: closed stdio FDs (`<= 2`) never collide with capture pipes.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd};
#[cfg(target_os = "linux")]
use osh_core::{NulFreeBytes, Signal};
#[cfg(target_os = "linux")]
use osh_sys::{
    FdAction, ProcessOps, SigDisp, SignalOps, SignalSet, SpawnSpec, UnixWorld, WaitOpts,
};
use osh_sys::{FdIo, MockWorld};

#[cfg(target_os = "linux")]
use common::run_cmd;
use common::{OSH_BIN, assert_batched_parity, assert_single_parity};

#[cfg(target_os = "linux")]
fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-safety-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn printf_large_output_no_pipe_deadlock() {
    assert_single_parity(
        "printf_2000_args_99s_brace_array",
        r#"args=({1..2000}); r=$(printf '%99s' "${args[@]}"); print -r -- "${#args}:${#r}""#,
    );
    let start = Instant::now();
    assert_single_parity(
        "printf_99s_2000_args",
        r#"args=(); i=1; while (( i <= 2000 )); do args+=($i); (( i++ )); done; r=$(printf '%99s' "${args[@]}"); print ${#r}"#,
    );
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "large printf command substitution took too long ({:?})",
        start.elapsed()
    );

    assert_batched_parity(
        "large_builtin_cmd_subst_no_deadlock",
        &[
            (
                "printf_dynamic_width",
                r#"r=$(printf '%*s' 70000 x); print ${#r}"#,
            ),
            (
                "printf_float_many",
                r#"args=(); i=1; while (( i <= 400 )); do args+=($i); (( i++ )); done; r=$(printf '%f' "${args[@]}"); print $(( ${#r} > 2000 ))"#,
            ),
            (
                "echo_many_empty_args",
                r#"args=(); repeat 9000 args+=(''); r=$(echo "${args[@]}"); print ${#r}"#,
            ),
            (
                "pipeline_large_echo",
                r#"args=(); i=1; while (( i <= 15000 )); do args+=($i); (( i++ )); done; r=$(echo "${args[@]}" | cat); print $(( ${#r} > 70000 ))"#,
            ),
        ],
    );
}

#[test]
fn printf_percent_n_no_parent_state_leak() {
    assert_batched_parity(
        "printf_percent_n_subshell_isolation",
        &[
            (
                "basic_percent_n",
                r#"x=42; r=$(printf 'abc%n' x); print "$x|$r""#,
            ),
            (
                "positional_percent_n",
                r#"x=42; r=$(printf 'abc%1$n' x); print "$x|$r""#,
            ),
            (
                "length_mod_percent_n",
                r#"x=42; r=$(printf 'abc%ln' x); print "$x|$r""#,
            ),
            (
                "flags_width_percent_n",
                r#"x=42; r=$(printf 'abc%-5n' x); print "$x|$r""#,
            ),
            (
                "printf_dash_v_in_cmdsubst",
                r#"x=42; r=$(printf -v x 'leaked'); print "$x|$r""#,
            ),
            (
                "printf_percent_n_current_shell_still_works",
                r#"x=42; printf 'abc%n' x >/dev/null; print "$x""#,
            ),
        ],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cmd_subst_env_expand_error_no_fd_leak() {
    // Run in an isolated single-threaded `osh` subprocess so `/proc/$$/fd` cannot observe
    // FDs opened concurrently by other Rust test threads.
    let script = r#"
setopt nounset
unset missing
# Warm up once so any one-time caches are settled before measuring FD count.
{ r=$(FOO=$missing /usr/bin/env); } always { TRY_BLOCK_ERROR=0; } 2>/dev/null
fds=(/proc/$$/fd/*)
before=${#fds}
i=0
while (( i < 24 )); do
    { r=$(FOO=$missing /usr/bin/env); } always { TRY_BLOCK_ERROR=0; } 2>/dev/null
    { r=$(/usr/bin/env < $missing); } always { TRY_BLOCK_ERROR=0; } 2>/dev/null
    (( i++ ))
done
fds=(/proc/$$/fd/*)
after=${#fds}
print -r -- "$before|$after"
"#;
    let (stdout, stderr, code) = run_cmd(OSH_BIN, &["zsh", "-fc", script]);
    assert_eq!(
        code,
        0,
        "FD leak probe script failed (rc={code}): stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    let out = String::from_utf8_lossy(&stdout);
    let (before_s, after_s) = out
        .trim()
        .split_once('|')
        .unwrap_or_else(|| panic!("unexpected probe output: {out:?}"));
    let before: usize = before_s.trim().parse().expect("parse before fd count");
    let after: usize = after_s.trim().parse().expect("parse after fd count");
    assert_eq!(
        after, before,
        "FD count grew from {before} to {after} after repeated failed command-subst expansions"
    );
}

#[test]
fn cmd_subst_closed_stdout_no_fd_clobber() {
    assert_batched_parity(
        "closed_stdout_cmd_subst",
        &[
            (
                "closed_stdout_builtin_external_pipeline",
                r#"exec 3>&1 >&-; r1=$(echo hi); r2=$(/bin/echo ext_hi); r3=$(echo pipe_hi | cat); exec 1>&3 3>&-; print -r -- "$r1|$r2|$r3""#,
            ),
            (
                "closed_stderr_builtin_redir",
                r#"exec 3>&2 2>&-; r=$(echo ok 2>/dev/null); exec 2>&3 3>&-; print -r -- "$r""#,
            ),
        ],
    );

    // Also exercise MockWorld directly with FD 1 closed so pipe_above_stdio is tested on MockWorld.
    let mut world = MockWorld::new();
    let saved_out = world
        .dup_high_cloexec(Fd::STDOUT, Fd::new(10).expect("fd 10"))
        .expect("save mock stdout");
    world.close_fd(Fd::STDOUT).expect("close mock stdout");

    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, false);
    let script = format!(
        "r=$(echo mock_hi); print -u{} -- \"$r\"\n",
        saved_out.as_raw()
    );
    assert_eq!(sess.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(sess.world.stdout_bytes(), b"mock_hi\n");
}

#[cfg(target_os = "linux")]
#[test]
fn posix_spawn_resets_ignored_signals_and_interactive_pty_clears_sigign() {
    // 1. Direct `UnixWorld::spawn_external` check: `reset_signals` with `cwd: None, pgid: None`
    //    takes the `posix_spawn` + `POSIX_SPAWN_SETSIGDEF` fast path.
    let mut world = UnixWorld::new();
    let sig_usr2 = Signal::USR2;
    world
        .set_signal_disposition(sig_usr2, SigDisp::Ignore)
        .expect("ignore SIGUSR2");

    let (rfd, wfd) = world.pipe_cloexec().expect("pipe");
    let mut reset = SignalSet::EMPTY;
    reset.insert(sig_usr2);
    let spec = SpawnSpec {
        program: NulFreeBytes::new("/bin/grep").expect("nfb"),
        argv: vec![
            NulFreeBytes::new("/bin/grep").expect("nfb"),
            NulFreeBytes::new("^SigIgn:").expect("nfb"),
            NulFreeBytes::new("/proc/self/status").expect("nfb"),
        ],
        envp: Vec::new(),
        cwd: None,
        fd_actions: vec![
            FdAction::Dup2 {
                from: wfd,
                to: Fd::STDOUT,
            },
            FdAction::Close(rfd),
            FdAction::Close(wfd),
        ],
        pgid: None,
        reset_signals: reset,
        script_shell: None,
    };
    let pid = world.spawn_external(&spec).expect("posix_spawn grep");
    let _ = world.close_fd(wfd);
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        match world.read_fd(rfd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(e) => panic!("read_fd failed: {e}"),
        }
    }
    let _ = world.close_fd(rfd);
    let _ = world.wait_pid(pid, WaitOpts::default());
    let _ = world.set_signal_disposition(sig_usr2, SigDisp::Default);

    let line = String::from_utf8_lossy(&out);
    let mask = parse_sigign_hex(&line).expect("parse SigIgn hex from posix_spawn child");
    let usr2_bit = 1u64 << (12 - 1);
    assert_eq!(
        mask & usr2_bit,
        0,
        "SIGUSR2 should be reset to SIG_DFL by posix_spawn; got {line:?}"
    );

    // 2. End-to-end interactive `osh` PTY test verifying `SIGQUIT`, `SIGTSTP`, `SIGTTIN`,
    //    and `SIGTTOU` are reset in direct external commands (`exec.rs`), `$(...)`
    //    (`cmd_subst_fast.rs`), and pipelines (`pipeline_fast.rs`), while explicit user
    //    `trap '' QUIT` stays ignored in children.
    let zdotdir = make_temp_dir("sigign");
    fs::write(zdotdir.join(".zshrc"), "PROMPT='OSH> '\n").expect("write .zshrc");

    let py_driver = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin, zdotdir = sys.argv[1], sys.argv[2]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

env = os.environ.copy()
env["ZDOTDIR"] = zdotdir
env["TERM"] = "xterm-256color"
env["OSH_TERM_INTEGRATION"] = "0"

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
        r, _, _ = select.select([master], [], [], min(0.2, rem))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(f"timeout waiting for {needle!r}; transcript={bytes(buf)!r}")

def run_line(cmd: bytes, marker: bytes, pos: int) -> int:
    os.write(master, cmd + b"; print -r -- " + marker + b"\r")
    pos = read_until(b"\r\n" + marker + b"\r\n", start_pos=pos)
    return read_until(b"OSH> ", start_pos=pos)

try:
    pos = read_until(b"OSH> ")
    pos = run_line(b"/bin/grep '^SigIgn:' /proc/self/status > \"$ZDOTDIR/exec.txt\"", b"__M1__", pos)
    pos = run_line(b"r=$(/bin/grep '^SigIgn:' /proc/self/status); print -r -- \"$r\" > \"$ZDOTDIR/cmdsub.txt\"", b"__M2__", pos)
    pos = run_line(b"r=$(echo x | /bin/grep '^SigIgn:' /proc/self/status); print -r -- \"$r\" > \"$ZDOTDIR/pipe.txt\"", b"__M3__", pos)
    pos = run_line(b"trap '' QUIT", b"__M4__", pos)
    pos = run_line(b"/bin/grep '^SigIgn:' /proc/self/status > \"$ZDOTDIR/trapped.txt\"", b"__M5__", pos)
    os.write(master, b"exit 0\r")
    rc = proc.wait(timeout=5.0)
    assert rc == 0, f"expected exit 0, got {rc}"
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()
"#;

    let output = Command::new("python3")
        .args(["-c", py_driver, OSH_BIN, zdotdir.to_str().expect("utf8")])
        .output()
        .expect("run python3 PTY driver");

    assert!(
        output.status.success(),
        "PTY driver failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let read_mask = |name: &str| -> u64 {
        let text =
            fs::read_to_string(zdotdir.join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"));
        parse_sigign_hex(&text).unwrap_or_else(|| panic!("parse SigIgn from {name}: {text:?}"))
    };

    let bit_quit = 1u64 << (3 - 1);
    let bit_tstp = 1u64 << (20 - 1);
    let bit_ttin = 1u64 << (21 - 1);
    let bit_ttou = 1u64 << (22 - 1);
    let jobctl_mask = bit_quit | bit_tstp | bit_ttin | bit_ttou;

    let exec_mask = read_mask("exec.txt");
    let cmdsub_mask = read_mask("cmdsub.txt");
    let pipe_mask = read_mask("pipe.txt");
    let trapped_mask = read_mask("trapped.txt");
    let _ = fs::remove_dir_all(&zdotdir);

    assert_eq!(
        exec_mask & jobctl_mask,
        0,
        "interactive direct external child must not inherit ignored job-control signals; SigIgn={exec_mask:#x}"
    );
    assert_eq!(
        cmdsub_mask & jobctl_mask,
        0,
        "interactive cmdsubst child must not inherit ignored job-control signals; SigIgn={cmdsub_mask:#x}"
    );
    assert_eq!(
        pipe_mask & jobctl_mask,
        0,
        "interactive pipeline child must not inherit ignored job-control signals; SigIgn={pipe_mask:#x}"
    );
    assert_ne!(
        trapped_mask & bit_quit,
        0,
        "explicit `trap '' QUIT` must stay ignored in child; SigIgn={trapped_mask:#x}"
    );
    assert_eq!(
        trapped_mask & (bit_tstp | bit_ttin | bit_ttou),
        0,
        "untrapped SIGTSTP/SIGTTIN/SIGTTOU must still reset to SIG_DFL; SigIgn={trapped_mask:#x}"
    );
}

#[cfg(target_os = "linux")]
fn parse_sigign_hex(s: &str) -> Option<u64> {
    let rest = s.split("SigIgn:").nth(1)?.trim();
    let hex = rest.split_whitespace().next()?;
    u64::from_str_radix(hex, 16).ok()
}

#[test]
fn printf_merge_stderr_large_diag_no_pipe_deadlock() {
    // H1: `printf` with `2>&1` can emit >200 KB of repeated diagnostics for a tiny 4 KB input;
    // must bypass the in-process single-threaded pipe capture and complete well within 5s.
    let script = r#"bad=$(printf 'a%.0s' {1..2000}); fmt=$(printf '%%1$d%.0s' {1..100}); r=$(printf "$fmt" "$bad" 2>&1); print -r -- $(( ${#r} > 100000 ))"#;
    let mut child = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn osh for H1 printf 2>&1 test");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(_status) = child.try_wait().expect("try_wait osh") {
            let output = child.wait_with_output().expect("collect osh output");
            assert!(
                output.status.success(),
                "osh failed (rc={:?}): stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "1",
                "expected >100000 captured bytes from printf 2>&1"
            );
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("H1 regression: printf 2>&1 command substitution deadlocked (>5s)");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn cmd_subst_fallback_closed_stdin_and_stdout_no_fd_clobber() {
    // M2: `%*s` forces the fallback forked `exec_cmd_subst_raw` path; closing BOTH FD 0 and FD 1
    // must not let pipe descriptors collide with stdio (`<= 2`).
    assert_single_parity(
        "closed_stdin_stdout_fallback_cmd_subst",
        r#"exec 3>&1 <&- >&-; x=$(printf '%*s' 3 a); exec 1>&3 3>&-; print -r -- "[$x]""#,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn interactive_pty_ctrl_z_suspends_foreground_cmd_and_pipeline() {
    // H2: `osh -fi` on a real PTY must put foreground commands & pipelines in their own pgrp,
    // wait with WUNTRACED, reclaim TTY on Ctrl-Z (`\x1a`), register the stopped job in `jobs`,
    // and allow clean resume/termination.
    let py_driver = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin = sys.argv[1]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

env = os.environ.copy()
env["TERM"] = "xterm-256color"
env["OSH_TERM_INTEGRATION"] = "0"
env["PROMPT"] = "OSH> "

def attach_ctty():
    os.setsid()
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

proc = subprocess.Popen(
    [osh_bin, "zsh", "-fi"],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=env,
    close_fds=True,
    preexec_fn=attach_ctty,
)
os.close(slave)
buf = bytearray()

def read_until(needle: bytes, timeout: float = 2.0, start_pos: int = 0) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        idx = buf.find(needle, start_pos)
        if idx != -1:
            return idx + len(needle)
        rem = max(0.01, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], min(0.1, rem))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(f"timeout waiting for {needle!r}; transcript={bytes(buf)!r}")

try:
    pos = read_until(b"OSH> ", timeout=5.0)

    # 1. Single foreground external command: `sleep 30` -> Ctrl-Z -> returns to prompt within 2s.
    os.write(master, b"sleep 30\r")
    time.sleep(0.2)
    t0 = time.monotonic()
    os.write(master, b"\x1a")
    pos = read_until(b"suspended", timeout=2.0, start_pos=pos)
    pos = read_until(b"OSH> ", timeout=2.0, start_pos=pos)
    assert time.monotonic() - t0 < 2.0, "Ctrl-Z did not return to prompt within 2s"

    # Verify `jobs` lists the stopped job and clean it up via kill + wait.
    jobs_start = pos
    os.write(master, b"jobs; print -r -- __JOBS1__\r")
    pos = read_until(b"\r\n__JOBS1__\r\n", timeout=2.0, start_pos=pos)
    jobs_out = bytes(buf[jobs_start:pos])
    pos = read_until(b"OSH> ", timeout=2.0, start_pos=pos)
    assert b"suspended" in jobs_out and b"sleep 30" in jobs_out, f"unexpected jobs output: {jobs_out!r}"

    os.write(master, b"kill -KILL %1 && wait %1; print -r -- __CLEAN1__\r")
    pos = read_until(b"\r\n__CLEAN1__\r\n", timeout=2.0, start_pos=pos)
    pos = read_until(b"OSH> ", timeout=2.0, start_pos=pos)

    # 2. Multi-stage foreground pipeline: `sleep 30 | cat` -> Ctrl-Z -> returns to prompt within 2s.
    os.write(master, b"sleep 30 | cat\r")
    time.sleep(0.2)
    os.write(master, b"\x1a")
    pos = read_until(b"suspended", timeout=2.0, start_pos=pos)
    pos = read_until(b"OSH> ", timeout=2.0, start_pos=pos)

    jobs_start = pos
    os.write(master, b"jobs; print -r -- __JOBS2__\r")
    pos = read_until(b"\r\n__JOBS2__\r\n", timeout=2.0, start_pos=pos)
    jobs_out = bytes(buf[jobs_start:pos])
    pos = read_until(b"OSH> ", timeout=2.0, start_pos=pos)
    assert b"suspended" in jobs_out and b"sleep 30" in jobs_out, f"unexpected pipeline jobs: {jobs_out!r}"

    os.write(master, b"kill -KILL %1 && wait %1; print -r -- __CLEAN2__\r")
    pos = read_until(b"\r\n__CLEAN2__\r\n", timeout=2.0, start_pos=pos)
    pos = read_until(b"OSH> ", timeout=2.0, start_pos=pos)

    os.write(master, b"exit 0\r")
    rc = proc.wait(timeout=5.0)
    assert rc == 0, f"expected exit 0, got {rc}"
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()
"#;

    let output = Command::new("python3")
        .args(["-c", py_driver, OSH_BIN])
        .output()
        .expect("run python3 PTY driver for H2");
    assert!(
        output.status.success(),
        "H2 PTY Ctrl-Z test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn interactive_pty_exec_and_readnullcmd_reset_sigign() {
    // M3: Interactive `osh` executing `exec /bin/grep ^SigIgn /proc/self/status` and external
    // `READNULLCMD` must reset shell-ignored SIGQUIT/SIGTSTP/SIGTTIN/SIGTTOU to SIG_DFL.
    use std::os::unix::fs::PermissionsExt;

    let zdotdir = make_temp_dir("exec_sigign");
    fs::write(zdotdir.join(".zshrc"), "PROMPT='OSH> '\n").expect("write .zshrc");
    let probe = zdotdir.join("probe.sh");
    fs::write(
        &probe,
        "#!/bin/sh\n/bin/grep '^SigIgn:' /proc/self/status\n",
    )
    .expect("write probe.sh");
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).expect("chmod probe.sh");

    let py_driver = r#"
import fcntl, os, pty, select, struct, subprocess, sys, termios, time

osh_bin, zdotdir = sys.argv[1], sys.argv[2]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

env = os.environ.copy()
env["ZDOTDIR"] = zdotdir
env["TERM"] = "xterm-256color"
env["OSH_TERM_INTEGRATION"] = "0"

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
        r, _, _ = select.select([master], [], [], min(0.2, rem))
        if r:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
    raise AssertionError(f"timeout waiting for {needle!r}; transcript={bytes(buf)!r}")

try:
    pos = read_until(b"OSH> ")
    os.write(master, b'READNULLCMD="$ZDOTDIR/probe.sh"; { < /dev/null; } > "$ZDOTDIR/nullcmd.txt"; print -r -- __M1__\r')
    pos = read_until(b"\r\n__M1__\r\n", start_pos=pos)
    pos = read_until(b"OSH> ", start_pos=pos)
    os.write(master, b'exec /bin/grep "^SigIgn:" /proc/self/status > "$ZDOTDIR/exec_replace.txt"\r')
    rc = proc.wait(timeout=5.0)
    assert rc == 0, f"expected exec exit 0, got {rc}; transcript={bytes(buf)!r}"
finally:
    os.close(master)
    if proc.poll() is None:
        proc.kill()
        proc.wait()
"#;

    let output = Command::new("python3")
        .args(["-c", py_driver, OSH_BIN, zdotdir.to_str().expect("utf8")])
        .output()
        .expect("run python3 PTY driver for M3");
    assert!(
        output.status.success(),
        "M3 PTY test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let bit_quit = 1u64 << (3 - 1);
    let bit_tstp = 1u64 << (20 - 1);
    let bit_ttin = 1u64 << (21 - 1);
    let bit_ttou = 1u64 << (22 - 1);
    let jobctl_mask = bit_quit | bit_tstp | bit_ttin | bit_ttou;

    let exec_text =
        fs::read_to_string(zdotdir.join("exec_replace.txt")).expect("read exec_replace");
    let null_text = fs::read_to_string(zdotdir.join("nullcmd.txt")).expect("read nullcmd");
    let _ = fs::remove_dir_all(&zdotdir);

    let exec_mask = parse_sigign_hex(&exec_text).expect("parse exec SigIgn");
    let null_mask = parse_sigign_hex(&null_text).expect("parse nullcmd SigIgn");
    assert_eq!(
        exec_mask & jobctl_mask,
        0,
        "interactive `exec` must reset SIGQUIT/SIGTSTP/SIGTTIN/SIGTTOU; SigIgn={exec_mask:#x}"
    );
    assert_eq!(
        null_mask & jobctl_mask,
        0,
        "interactive `READNULLCMD` must reset SIGQUIT/SIGTSTP/SIGTTIN/SIGTTOU; SigIgn={null_mask:#x}"
    );
}
