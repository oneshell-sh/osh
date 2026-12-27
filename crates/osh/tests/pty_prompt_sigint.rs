//! Tests for interactive Zsh `prompt_subst` cancellation on untrapped `SIGINT`
//! (and preserving normal expansion for explicit `exit 130`).

use std::process::{Command, Stdio};

fn osh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_osh")
}

#[cfg(unix)]
#[test]
fn explicit_exit_130_in_prompt_subst_does_not_abort_prompt() {
    let script = r#"
import errno, fcntl, os, pty, select, signal, struct, sys, termios, time, traceback

osh_bin = sys.argv[1]
phase = "fork"
last_buf = bytearray()
pid, master = pty.fork()
if pid == 0:
    try:
        os.execve(
            osh_bin,
            ["zsh", "-i", "--no-rcs"],
            {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "TERM": "xterm-256color",
                "HOME": "/tmp",
            },
        )
    finally:
        os._exit(127)

def on_alarm(signum, frame):
    sys.stderr.write(f"TIMEOUT phase={phase} buf={bytes(last_buf)!r}\n")
    traceback.print_stack(frame, file=sys.stderr)
    sys.stderr.flush()
    try:
        os.killpg(pid, signal.SIGKILL)
    except OSError:
        pass
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass
    os._exit(2)

signal.signal(signal.SIGALRM, on_alarm)
signal.alarm(15)
fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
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
            last_buf[:] = buf
            if needle in buf:
                return bytes(buf)
    return bytes(buf)

try:
    phase = "prompt_exit_130"
    os.write(master, b"setopt prompt_subst; PROMPT='$(exit 130)EXIT130_OK> '\n")
    out = read_until(b"EXIT130_OK> ", timeout=4.0)
    assert b"EXIT130_OK> " in out, f"expected EXIT130_OK> prompt, got: {out!r}"
    phase = "exit"
    os.write(master, b"exit\n")
    deadline = time.monotonic() + 4.0
    while time.monotonic() < deadline:
        wpid, _ = os.waitpid(pid, os.WNOHANG)
        if wpid == pid:
            pid = 0
            break
        time.sleep(0.02)
finally:
    signal.alarm(0)
    if pid:
        try:
            os.killpg(pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
        os.waitpid(pid, 0)
    os.close(master)
"#;
    let out = Command::new("python3")
        .args(["-c", script, osh_bin()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run python3 pty test");
    assert!(
        out.status.success(),
        "exit130 prompt test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn interactive_zsh_prompt_subst_cancels_on_ctrl_c() {
    let script = r#"
import errno, fcntl, os, pty, select, signal, struct, sys, tempfile, termios, time, traceback

osh_bin = sys.argv[1]
phase = "setup"
last_buf = bytearray()
with tempfile.TemporaryDirectory(prefix="osh-prompt-sigint-") as home:
    with open(os.path.join(home, "prompt"), "w") as f:
        f.write(
            "if test -f armed; then\n"
            "  rm armed\n"
            "  touch check_later\n"
            "  printf PARTIAL_MARK\n"
            "  echo INTERRUPT_HERE >&2\n"
            "  exec sleep 10\n"
            "fi\n"
            "rm -f check_later\n"
            "printf READY_MARK\n"
        )
    with open(os.path.join(home, "later"), "w") as f:
        f.write("test -f check_later && echo called >> calls\n")

    pid, master = pty.fork()
    if pid == 0:
        try:
            os.chdir(home)
            os.execve(
                osh_bin,
                ["zsh", "-i", "--no-rcs"],
                {
                    "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                    "TERM": "xterm-256color",
                    "HOME": home,
                    "ZDOTDIR": home,
                },
            )
        finally:
            os._exit(127)

    def on_alarm(signum, frame):
        sys.stderr.write(f"TIMEOUT phase={phase} buf={bytes(last_buf)!r}\n")
        traceback.print_stack(frame, file=sys.stderr)
        sys.stderr.flush()
        try:
            os.killpg(pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
        os._exit(2)

    signal.signal(signal.SIGALRM, on_alarm)
    signal.alarm(15)
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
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
                last_buf[:] = buf
                if needle in buf:
                    return bytes(buf), True
        return bytes(buf), False

    try:
        phase = "init"
        os.write(master, b"echo INIT_OK\n")
        out, ok = read_until(b"INIT_OK", timeout=4.0)
        assert ok, f"shell did not start cleanly: {out!r}"

        phase = "set_prompt"
        os.write(master, b"setopt prompt_subst; PROMPT='$(sh ./prompt)$(sh ./later)'; RPROMPT=''\n")
        out, ok = read_until(b"READY_MARK", timeout=4.0)
        assert ok, f"missing initial READY_MARK prompt: {out!r}"

        phase = "arm_prompt"
        calls_path = os.path.join(home, "calls")
        open(calls_path, "w").close()
        os.write(master, b"touch armed; true\n")
        out, ok = read_until(b"INTERRUPT_HERE", timeout=4.0)
        assert ok, f"prompt substitution did not start: {out!r}"

        phase = "ctrl_c"
        t0 = time.monotonic()
        os.write(master, b"\x03")
        after, ok = read_until(b"READY_MARK", timeout=2.5)
        elapsed = time.monotonic() - t0
        assert ok, f"prompt did not recover after ctrl-c ({elapsed:.2f}s): {after!r}"
        assert b"PARTIAL_MARK" not in after, f"aborted prompt leaked partial output: {after!r}"
        assert os.stat(calls_path).st_size == 0, "later command substitution ran after SIGINT"

        phase = "recover"
        os.write(master, b"echo OK > proof\n")
        proof_path = os.path.join(home, "proof")
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and not os.path.exists(proof_path):
            time.sleep(0.05)
        assert os.path.exists(proof_path), "shell did not execute command after recovery"
        with open(proof_path) as f:
            assert f.read().strip() == "OK"

        phase = "exit"
        os.write(master, b"exit\n")
        deadline = time.monotonic() + 4.0
        while time.monotonic() < deadline:
            wpid, _ = os.waitpid(pid, os.WNOHANG)
            if wpid == pid:
                pid = 0
                break
            time.sleep(0.02)
        assert pid == 0, "shell did not exit cleanly"
    finally:
        signal.alarm(0)
        if pid:
            try:
                os.killpg(pid, signal.SIGKILL)
            except OSError:
                pass
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
            os.waitpid(pid, 0)
        os.close(master)
"#;
    let out = Command::new("python3")
        .args(["-c", script, osh_bin()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run python3 pty test");
    assert!(
        out.status.success(),
        "promptsubst SIGINT PTY test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
