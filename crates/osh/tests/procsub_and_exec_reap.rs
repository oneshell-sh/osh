//! Regression tests for detached process-substitution reaping, `wait $!`, and
//! inherited-zombie cleanup across `exec zsh` / `exec osh` interactive startup.

use std::process::Command;

fn osh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_osh")
}

#[cfg(unix)]
#[test]
fn detached_procsub_reaped_and_wait_status_preserved() {
    let out = Command::new(osh_bin())
        .args([
            "zsh",
            "-fc",
            r#"
exec {fd}< <(echo hi; sleep 0.05)
read -r -u $fd line
exec {fd}<&-
sleep 0.15
true
ps -o stat= --ppid $$
"#,
        ])
        .output()
        .expect("run zsh detached procsub test");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.lines().any(|l| l.trim_start().starts_with('Z')),
        "found zombie child after exec {{fd}}<&-: {stdout:?}"
    );

    let bash_out = Command::new(osh_bin())
        .args([
            "bash",
            "-c",
            r#"
exec {fd}< <(echo hi; exit 7)
read -r -u $fd line
p=$!
exec {fd}<&-
wait $p
echo "wait_rc=$?"
ps -o stat= --ppid $$
"#,
        ])
        .output()
        .expect("run bash wait $! procsub test");
    assert!(
        bash_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&bash_out.stderr)
    );
    let bstdout = String::from_utf8_lossy(&bash_out.stdout);
    assert!(bstdout.contains("wait_rc=7"), "stdout={bstdout:?}");
    assert!(
        !bstdout.lines().any(|l| l.trim_start().starts_with('Z')),
        "found zombie child in bash procsub: {bstdout:?}"
    );
}

#[cfg(unix)]
#[test]
fn interactive_startup_reaps_inherited_zombies() {
    let script = r#"
import os, pty, select, subprocess, sys, time

osh_bin = sys.argv[1]
master, slave = pty.openpty()
pid = os.fork()
if pid == 0:
    os.setsid()
    os.dup2(slave, 0)
    os.dup2(slave, 1)
    os.dup2(slave, 2)
    os.close(master)
    os.close(slave)
    for _ in range(3):
        c = os.fork()
        if c == 0:
            os._exit(0)
    time.sleep(0.1)
    env = dict(os.environ, PS1="READY> ", TERM="dumb")
    os.execve(osh_bin, ["zsh", "-fi"], env)

os.close(slave)
buf = b""
deadline = time.time() + 4.0
while time.time() < deadline and b"READY> " not in buf:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            buf += os.read(master, 4096)
        except OSError:
            break
out = subprocess.run(["ps", "-o", "pid=,stat=", "--ppid", str(pid)], text=True, capture_output=True).stdout
z = sum(1 for l in out.splitlines() if l.split() and l.split()[1].startswith("Z"))
os.write(master, b"exit\n")
time.sleep(0.2)
os.waitpid(pid, 0)
os.close(master)
assert b"READY> " in buf, f"prompt missing: {buf!r}"
assert z == 0, f"expected 0 inherited zombies, got {z}: {out!r}"
"#;
    let status = Command::new("python3")
        .args(["-c", script, osh_bin()])
        .output()
        .expect("run inherited zombie PTY test");
    assert!(
        status.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
}

#[cfg(unix)]
#[test]
fn foreground_wait_reaps_exited_disowned_child() {
    let script = r#"
import os, pty, select, shutil, subprocess, sys, tempfile, time

osh_bin = sys.argv[1]
home = tempfile.mkdtemp(prefix="osh_fg_reap_")
m, s = pty.openpty()
p = subprocess.Popen(
    [osh_bin, "zsh", "-fi"],
    stdin=s, stdout=s, stderr=s,
    env=dict(os.environ, HOME=home, ZDOTDIR=home, TERM="xterm-256color"),
    close_fds=True,
    preexec_fn=lambda: (os.setsid(), __import__("fcntl").ioctl(s, __import__("termios").TIOCSCTTY, 0)),
)
os.close(s)
try:
    time.sleep(0.25)
    os.write(m, b'(sleep 0.05) &! sleep 1.2; echo FG_REAP"_"OK\r')
    time.sleep(0.35)
    zombies = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            st = open(f"/proc/{entry}/stat", "r", encoding="utf-8").read()
        except OSError:
            continue
        rest = st.rsplit(")", 1)[1].split()
        if rest[1] == str(p.pid) and rest[0] == "Z":
            zombies.append(entry)
    assert not zombies, f"found zombies during fg wait: {zombies}"
    buf = bytearray()
    deadline = time.monotonic() + 5.0
    while b"FG_REAP_OK" not in buf and time.monotonic() < deadline:
        r, _, _ = select.select([m], [], [], 0.1)
        if r:
            buf.extend(os.read(m, 4096))
    assert b"FG_REAP_OK" in buf, f"missing marker: {bytes(buf)!r}"
    os.write(m, b"exit 0\r")
    assert p.wait(timeout=4.0) == 0
finally:
    os.close(m)
    if p.poll() is None:
        p.kill()
        p.wait(timeout=2.0)
    shutil.rmtree(home, ignore_errors=True)
"#;
    let status = Command::new("python3")
        .args(["-c", script, osh_bin()])
        .output()
        .expect("run foreground_wait_reaps_exited_disowned_child");
    assert!(
        status.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
}
