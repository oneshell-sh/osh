//! Live PTY parity tests for interactive Bash (`bash -i`) and POSIX `sh`/`dash` (`sh -i`, `dash -i`):
//! - Bash `PS1` `promptvars` untrapped `SIGINT` cancellation, explicit `exit 130` preservation,
//!   `shopt -u promptvars` literal `$(...)`, and `PROMPT`/`RPROMPT` isolation.
//! - POSIX `sh`/`dash` `PS1` `$VAR`/`$(...)` expansion, literal `%n` (no Zsh `%` escapes),
//!   `PROMPT`/`RPROMPT`/`PROMPT2`/`precmd` isolation, and untrapped `SIGINT` cancellation.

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
fn bash_interactive_promptvars_sigint_and_isolation() {
    let diag_path = std::env::temp_dir().join(format!(
        "osh-pty-bash-parity-{}.diag.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&diag_path);
    let script = r#"
import errno, fcntl, os, pty, select, struct, subprocess, sys, tempfile, termios, time

osh_bin = sys.argv[1]
diag_path = sys.argv[2]

def log(msg):
    with open(diag_path, "a") as df:
        df.write(f"{time.monotonic():.3f} {msg}\n")
        df.flush()

def make_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

def spawn(argv, cwd, env):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    proc = subprocess.Popen(
        argv,
        executable=osh_bin,
        cwd=cwd,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        preexec_fn=make_ctty,
        env=env,
    )
    os.close(slave)
    fl = fcntl.fcntl(master, fcntl.F_GETFL)
    fcntl.fcntl(master, fcntl.F_SETFL, fl | os.O_NONBLOCK)
    return master, proc

def read_until(master, needle, timeout=4.0):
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

def shutdown(master, proc):
    try:
        os.write(master, b"exit\r")
    except OSError:
        pass
    deadline = time.monotonic() + 2.0
    while proc.poll() is None and time.monotonic() < deadline:
        try:
            r, _, _ = select.select([master], [], [], 0.05)
            if r:
                os.read(master, 4096)
        except OSError:
            break
    if proc.poll() is None:
        proc.kill()
        proc.wait(timeout=1.0)
    try:
        os.close(master)
    except OSError:
        pass

with tempfile.TemporaryDirectory(prefix="osh-bash-parity-") as home:
    with open(os.path.join(home, "prompt"), "w") as f:
        f.write(
            "if test -f armed; then\n"
            "  rm armed\n"
            "  touch check_later\n"
            "  echo INTERRUPT_HERE >&2\n"
            "  exec sleep 4\n"
            "fi\n"
            "rm -f check_later\n"
            "printf READY\n"
        )
    with open(os.path.join(home, "later"), "w") as f:
        f.write("test -f check_later && echo called >> calls\n")
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "TERM": "xterm-256color",
        "HOME": home,
        "PROMPT": "ZSH_PROMPT_LEAK",
        "RPROMPT": "ZSH_RPROMPT_LEAK",
    }

    # 1. Default promptvars ON: Ctrl-C cancels ./prompt, skips ./later, ignores PROMPT/RPROMPT.
    log("bash-case-1")
    master, proc = spawn(["bash", "--norc", "-i"], home, env)
    try:
        os.write(master, b"PS1='$(sh ./prompt)$(sh ./later)> '\r")
        out = read_until(master, b"READY>", timeout=4.0)
        assert b"READY>" in out, f"missing READY>: {out!r}"
        assert b"ZSH_PROMPT_LEAK" not in out and b"ZSH_RPROMPT_LEAK" not in out, f"zsh leak: {out!r}"
        open(os.path.join(home, "calls"), "w").close()
        os.write(master, b"touch armed; false\r")
        sig = read_until(master, b"INTERRUPT_HERE", timeout=4.0)
        assert b"INTERRUPT_HERE" in sig, f"missing INTERRUPT_HERE: {sig!r}"
        fallback = b"\x23 " if os.geteuid() == 0 else b"$ "
        t0 = time.monotonic()
        os.write(master, b"\x03")
        fb_out = read_until(master, fallback, timeout=2.5)
        dt = time.monotonic() - t0
        assert fallback in fb_out, f"expected fallback {fallback!r} after SIGINT, got: {fb_out!r}"
        assert b"READY>" not in fb_out, f"aborted prompt re-ran READY> instead of fallback: {fb_out!r}"
        assert dt < 2.5, f"SIGINT took too long: {dt:.2f}s"
        with open(os.path.join(home, "calls")) as cf:
            assert cf.read() == "", "trailing $(sh ./later) ran after SIGINT!"
        os.write(master, b"echo STATUS=$?\r")
        after = read_until(master, b"STATUS=1\r", timeout=4.0)
        assert b"STATUS=1\r" in after, f"expected $? preserved as 1 after Ctrl-C, got: {after!r}"
    finally:
        shutdown(master, proc)

    # 2. Explicit exit 130 inside Bash PS1 must NOT abort prompt expansion.
    log("bash-case-2")
    master, proc = spawn(["bash", "--norc", "-i"], home, env)
    try:
        os.write(master, b"PS1='$(exit 130)E130> '\r")
        out = read_until(master, b"E130>", timeout=4.0)
        assert b"E130>" in out, f"explicit exit 130 aborted bash PS1: {out!r}"
    finally:
        shutdown(master, proc)

    # 3. shopt -u promptvars leaves $(...) literal and does NOT run ./later.
    log("bash-case-3")
    with open(os.path.join(home, "later"), "w") as f:
        f.write("echo called >> calls\n")
    master, proc = spawn(["bash", "--norc", "-i"], home, env)
    try:
        open(os.path.join(home, "calls"), "w").close()
        os.write(master, b"shopt -u promptvars; PS1='$(sh ./later)LIT> '\r")
        out = read_until(master, b"LIT>", timeout=4.0)
        assert b"LIT>" in out, f"missing LIT>: {out!r}"
        with open(os.path.join(home, "calls")) as cf:
            assert cf.read() == "", "promptvars-off still executed $(sh ./later)!"
    finally:
        shutdown(master, proc)
log("done")
"#;
    let diag_str = diag_path.to_string_lossy().into_owned();
    run_py_with_timeout(script, &[osh_bin(), &diag_str], &diag_path);
}

#[cfg(unix)]
#[test]
fn posix_sh_interactive_prompt_sigint_and_isolation() {
    let diag_path =
        std::env::temp_dir().join(format!("osh-pty-sh-parity-{}.diag.log", std::process::id()));
    let _ = std::fs::remove_file(&diag_path);
    let script = r#"
import errno, fcntl, os, pty, select, struct, subprocess, sys, tempfile, termios, time

osh_bin = sys.argv[1]
diag_path = sys.argv[2]

def log(msg):
    with open(diag_path, "a") as df:
        df.write(f"{time.monotonic():.3f} {msg}\n")
        df.flush()

def make_ctty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

def spawn(argv, cwd, env):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    proc = subprocess.Popen(
        argv,
        executable=osh_bin,
        cwd=cwd,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
        preexec_fn=make_ctty,
        env=env,
    )
    os.close(slave)
    fl = fcntl.fcntl(master, fcntl.F_GETFL)
    fcntl.fcntl(master, fcntl.F_SETFL, fl | os.O_NONBLOCK)
    return master, proc

def read_until(master, needle, timeout=4.0):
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

def shutdown(master, proc):
    try:
        os.write(master, b"exit\r")
    except OSError:
        pass
    deadline = time.monotonic() + 2.0
    while proc.poll() is None and time.monotonic() < deadline:
        try:
            r, _, _ = select.select([master], [], [], 0.05)
            if r:
                os.read(master, 4096)
        except OSError:
            break
    if proc.poll() is None:
        proc.kill()
        proc.wait(timeout=1.0)
    try:
        os.close(master)
    except OSError:
        pass

with tempfile.TemporaryDirectory(prefix="osh-sh-parity-") as home:
    with open(os.path.join(home, "prompt"), "w") as f:
        f.write(
            "if test -f armed; then\n"
            "  rm armed\n"
            "  touch check_later\n"
            "  echo INTERRUPT_HERE >&2\n"
            "  exec sleep 4\n"
            "fi\n"
            "rm -f check_later\n"
            "printf READY\n"
        )
    with open(os.path.join(home, "later"), "w") as f:
        f.write("test -f check_later && echo called >> calls\n")
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "TERM": "xterm-256color",
        "HOME": home,
        "TAG": "POSIXTAG",
        "PROMPT": "ZSH_PROMPT_LEAK",
        "RPROMPT": "ZSH_RPROMPT_LEAK",
        "PROMPT2": "ZSH_PROMPT2_LEAK",
    }

    for mode in ("sh", "dash"):
        log(f"{mode}-isolation")
        master, proc = spawn([mode, "-i"], home, env)
        try:
            # Must not leak Zsh PROMPT/RPROMPT on initial prompt
            init = read_until(master, b"$ ", timeout=3.0)
            assert b"ZSH_PROMPT_LEAK" not in init and b"ZSH_RPROMPT_LEAK" not in init, f"{mode} zsh leak: {init!r}"
            # ZSH_VERSION must be unset
            os.write(master, b"echo ZV=${ZSH_VERSION:-unset}\r")
            zv = read_until(master, b"ZV=unset", timeout=4.0)
            assert b"ZV=unset" in zv, f"{mode} leaked ZSH_VERSION: {zv!r}"
            # precmd must not fire, %n must remain literal, $TAG must expand
            precmd_probe = os.path.join(home, "precmd_ran")
            if os.path.exists(precmd_probe):
                os.remove(precmd_probe)
            os.write(master, b"precmd() { touch precmd_ran; }; PS1='$TAG %n> '\r")
            out = read_until(master, b"POSIXTAG %n> ", timeout=4.0)
            assert b"POSIXTAG %n> " in out, f"{mode} missing literal %n expanded prompt: {out!r}"
            assert not os.path.exists(precmd_probe), f"{mode} precmd leaked!"
            # SIGINT cancels $(sh ./prompt) and skips $(sh ./later)
            log(f"{mode}-sigint")
            os.write(master, b"PS1='$(sh ./prompt)$(sh ./later)> '\r")
            rdy = read_until(master, b"READY>", timeout=4.0)
            assert b"READY>" in rdy, f"{mode} missing READY>: {rdy!r}"
            open(os.path.join(home, "calls"), "w").close()
            os.write(master, b"touch armed; false\r")
            sig = read_until(master, b"INTERRUPT_HERE", timeout=4.0)
            assert b"INTERRUPT_HERE" in sig, f"{mode} missing INTERRUPT_HERE: {sig!r}"
            fallback = b"\x23 " if os.geteuid() == 0 else b"$ "
            t0 = time.monotonic()
            os.write(master, b"\x03")
            fb_out = read_until(master, fallback, timeout=2.5)
            assert fallback in fb_out, f"{mode} expected fallback {fallback!r}, got: {fb_out!r}"
            assert b"READY>" not in fb_out, f"{mode} aborted prompt re-ran READY>: {fb_out!r}"
            assert time.monotonic() - t0 < 2.5, f"{mode} SIGINT too slow"
            with open(os.path.join(home, "calls")) as cf:
                assert cf.read() == "", f"{mode} trailing $(sh ./later) ran after SIGINT!"
            os.write(master, b"echo STATUS=$?\r")
            after = read_until(master, b"STATUS=1\r", timeout=4.0)
            assert b"STATUS=1\r" in after, f"{mode} expected $? preserved as 1, got: {after!r}"
        finally:
            shutdown(master, proc)
log("done")
"#;
    let diag_str = diag_path.to_string_lossy().into_owned();
    run_py_with_timeout(script, &[osh_bin(), &diag_str], &diag_path);
}
