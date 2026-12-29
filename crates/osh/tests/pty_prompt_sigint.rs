//! Tests for interactive Zsh `prompt_subst` cancellation on untrapped `SIGINT`
//! (and preserving normal expansion for explicit `exit 130`).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn osh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_osh")
}

fn read_diag(diag_path: &Path) -> String {
    std::fs::read_to_string(diag_path).unwrap_or_default()
}

fn run_py_with_timeout(script: &str, args: &[&str], diag_path: &Path) {
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(script)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python3 PTY test");

    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(st) = child.try_wait().expect("poll python3 PTY test") {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let diag = read_diag(diag_path);
            let _ = std::fs::remove_file(diag_path);
            panic!("python3 PTY helper timed out after 20s\ndiag:\n{diag}");
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    let diag = read_diag(diag_path);
    let _ = std::fs::remove_file(diag_path);
    assert!(
        status.success(),
        "PTY test failed (status={status}):\ndiag:\n{diag}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn explicit_exit_130_in_prompt_subst_does_not_abort_prompt() {
    let diag_path =
        std::env::temp_dir().join(format!("osh-pty-exit130-{}.diag.log", std::process::id()));
    let _ = std::fs::remove_file(&diag_path);
    let script = r#"
import errno, fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time

osh_bin = sys.argv[1]
diag_path = sys.argv[2]

def log(msg):
    with open(diag_path, "a") as df:
        df.write(f"{time.monotonic():.3f} {msg}\n")
        df.flush()

def make_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

log("spawn")
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
proc = subprocess.Popen(
    ["zsh", "-i", "--no-rcs"],
    executable=osh_bin,
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
    preexec_fn=make_ctty,
    env={
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "TERM": "xterm-256color",
        "HOME": "/tmp",
    },
)
os.close(slave)
fl = fcntl.fcntl(master, fcntl.F_GETFL)
fcntl.fcntl(master, fcntl.F_SETFL, fl | os.O_NONBLOCK)

def read_until(needle, timeout=4.0):
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        rem = max(0.05, deadline - time.monotonic())
        r, _, _ = select.select([master], [], [], rem)
        if r:
            try:
                chunk = os.read(master, 4096)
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
            if needle in buf:
                return bytes(buf)
    return bytes(buf)

try:
    log("prompt_exit_130")
    os.write(master, b"setopt prompt_subst; PROMPT='$(exit 130)EXIT130_OK> '\n")
    out = read_until(b"EXIT130_OK> ", timeout=4.0)
    assert b"EXIT130_OK> " in out, f"expected EXIT130_OK> prompt, got: {out!r}"
    log("exit")
    os.write(master, b"exit\n")
    try:
        proc.wait(timeout=3.0)
    except subprocess.TimeoutExpired:
        log("exit_wait_timeout")
finally:
    log("cleanup_kill")
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            try:
                proc.kill()
            except OSError:
                pass
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass
    os.close(master)
    log("cleanup_done")
"#;
    run_py_with_timeout(
        script,
        &[osh_bin(), diag_path.to_str().expect("utf8")],
        &diag_path,
    );
}

#[cfg(unix)]
#[test]
fn interactive_zsh_prompt_subst_cancels_on_ctrl_c() {
    let diag_path =
        std::env::temp_dir().join(format!("osh-pty-sigint-{}.diag.log", std::process::id()));
    let _ = std::fs::remove_file(&diag_path);
    let script = r#"
import errno, fcntl, os, pty, select, signal, struct, subprocess, sys, tempfile, termios, time

osh_bin = sys.argv[1]
diag_path = sys.argv[2]

def log(msg):
    with open(diag_path, "a") as df:
        df.write(f"{time.monotonic():.3f} {msg}\n")
        df.flush()

def make_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

with tempfile.TemporaryDirectory(prefix="osh-prompt-sigint-") as home:
    with open(os.path.join(home, "prompt"), "w") as f:
        f.write(
            "if test -f armed; then\n"
            "  rm armed\n"
            "  touch check_later\n"
            "  printf PARTIAL_MARK\n"
            "  echo INTERRUPT_HERE >&2\n"
            "  exec sleep 4\n"
            "fi\n"
            "rm -f check_later\n"
            "printf READY_MARK\n"
        )
    with open(os.path.join(home, "later"), "w") as f:
        f.write("test -f check_later && echo called >> calls\n")

    log("spawn")
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    proc = subprocess.Popen(
        ["zsh", "-i", "--no-rcs"],
        executable=osh_bin,
        cwd=home,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        preexec_fn=make_ctty,
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "TERM": "xterm-256color",
            "HOME": home,
            "ZDOTDIR": home,
        },
    )
    os.close(slave)
    fl = fcntl.fcntl(master, fcntl.F_GETFL)
    fcntl.fcntl(master, fcntl.F_SETFL, fl | os.O_NONBLOCK)

    def read_until(needle, timeout=4.0):
        buf = bytearray()
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            rem = max(0.02, deadline - time.monotonic())
            r, _, _ = select.select([master], [], [], rem)
            if r:
                try:
                    chunk = os.read(master, 4096)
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
                if needle in buf:
                    return bytes(buf), True
        return bytes(buf), False

    try:
        log("init")
        os.write(master, b"echo INIT_OK\n")
        out, ok = read_until(b"INIT_OK", timeout=4.0)
        assert ok, f"shell did not start cleanly: {out!r}"

        log("set_prompt")
        os.write(master, b"setopt prompt_subst; PROMPT='$(sh ./prompt)$(sh ./later)'; RPROMPT=''\n")
        out, ok = read_until(b"READY_MARK", timeout=4.0)
        assert ok, f"missing initial READY_MARK prompt: {out!r}"

        log("arm_prompt")
        calls_path = os.path.join(home, "calls")
        open(calls_path, "w").close()
        os.write(master, b"touch armed; false\n")
        out, ok = read_until(b"INTERRUPT_HERE", timeout=4.0)
        assert ok, f"prompt substitution did not start: {out!r}"

        log("ctrl_c")
        fallback = b"\x23 " if os.geteuid() == 0 else b"$ "
        t0 = time.monotonic()
        os.write(master, b"\x03")
        after, ok = read_until(fallback, timeout=2.5)
        elapsed = time.monotonic() - t0
        assert ok, f"prompt did not fall back to {fallback!r} after ctrl-c ({elapsed:.2f}s): {after!r}"
        assert b"PARTIAL_MARK" not in after, f"aborted prompt leaked partial output: {after!r}"
        assert b"READY_MARK" not in after, f"aborted prompt re-ran READY_MARK instead of fallback: {after!r}"
        assert os.stat(calls_path).st_size == 0, "later command substitution ran after SIGINT"

        log("recover")
        os.write(master, b"echo STATUS=$? > proof\n")
        proof_path = os.path.join(home, "proof")
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and not os.path.exists(proof_path):
            time.sleep(0.05)
        assert os.path.exists(proof_path), "shell did not execute command after recovery"
        with open(proof_path) as f:
            assert f.read().strip() == "STATUS=1", f"previous command status not preserved"

        log("exit")
        os.write(master, b"exit\r")
        exit_deadline = time.monotonic() + 3.0
        while time.monotonic() < exit_deadline:
            r, _, _ = select.select([master], [], [], 0.05)
            if r:
                try:
                    if not os.read(master, 4096):
                        break
                except OSError:
                    break
            if proc.poll() is not None and not r:
                break
        if proc.poll() is None:
            log("exit_wait_fallback_kill")
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
            proc.wait(timeout=2.0)
    finally:
        log("cleanup_kill")
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                try:
                    proc.kill()
                except OSError:
                    pass
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                pass
        os.close(master)
        log("cleanup_done")
"#;
    run_py_with_timeout(
        script,
        &[osh_bin(), diag_path.to_str().expect("utf8")],
        &diag_path,
    );
}
