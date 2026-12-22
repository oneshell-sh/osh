#![forbid(unsafe_code)]

//! Integration tests for Bash interactive `PS1`/`PS2` defaults, prompt expansion,
//! readline `\x01`/`\x02` ignore markers, and scalar/array `PROMPT_COMMAND`.

use std::io::Write;
use std::process::{Command, Stdio};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_bash_interactive(script: &[u8]) -> (Vec<u8>, Vec<u8>, i32) {
    let mut child = Command::new(OSH_BIN)
        .args(["bash", "--norc", "-i"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh bash --norc -i");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(script)
        .expect("write script");
    let out = child.wait_with_output().expect("wait osh bash");
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

#[test]
fn bash_default_ps1_interactive_vs_noninteractive() {
    let out = Command::new(OSH_BIN)
        .args(["bash", "--norc", "-c", "echo \"${PS1-UNSET}:${PS2-UNSET}\""])
        .output()
        .expect("spawn non-interactive bash");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "UNSET:UNSET\n");

    let (stdout, stderr, code) =
        run_bash_interactive(b"declare -p PS1 PS2\nunset PS1\necho after_unset\nexit\n");
    assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&stderr));
    let out_s = String::from_utf8_lossy(&stdout);
    let err_s = String::from_utf8_lossy(&stderr);
    assert!(
        err_s.starts_with("bash-5.3$ "),
        "expected default Bash prompt 'bash-5.3$ ', got stderr={err_s:?}"
    );
    assert!(
        out_s.contains(r#"PS1="\\s-\\v\\\$ ""#),
        "expected default PS1 declaration, got stdout={out_s:?}"
    );
    assert!(
        out_s.contains(r#"PS2="> ""#) || out_s.contains("PS2='> '"),
        "expected default PS2 declaration, got stdout={out_s:?}"
    );
    assert!(
        !err_s.contains("after_unset") || !err_s.contains("bash-5.3$ echo after_unset"),
        "expected unset PS1 to suppress prompt, got stderr={err_s:?}"
    );
    assert!(
        err_s.contains("\necho after_unset\n"),
        "expected no prompt before echoed line after unset PS1, got stderr={err_s:?}"
    );
}

#[test]
fn bash_scalar_prompt_command_updates_ps1() {
    let (stdout, stderr, code) =
        run_bash_interactive(b"n=0\nPROMPT_COMMAND='n=$((n+1)); PS1=\"P${n}> \"'\necho hi\nexit\n");
    assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&stderr));
    let err_s = String::from_utf8_lossy(&stderr);
    let out_s = String::from_utf8_lossy(&stdout);
    assert!(out_s.contains("hi\n"), "stdout={out_s:?}");
    assert!(err_s.contains("P1> "), "stderr={err_s:?}");
    assert!(err_s.contains("P2> "), "stderr={err_s:?}");
}

#[test]
fn bash_array_prompt_command_order_and_status_preservation() {
    let (stdout, stderr, code) = run_bash_interactive(
        b"PROMPT_COMMAND=('echo \"c0:$?\"' '(exit 7)' 'echo \"c2:$?\"')\n(exit 42)\necho \"after:$?\"\nexit\n",
    );
    assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&stderr));
    let out_s = String::from_utf8_lossy(&stdout);
    assert!(
        out_s.contains("c0:42\nc2:42\nafter:42\n"),
        "expected each PROMPT_COMMAND entry to see $?=42 and preserve $?=42, got stdout={out_s:?} stderr={:?}",
        String::from_utf8_lossy(&stderr)
    );
}

#[test]
fn bash_prompt_command_exit_terminates_session() {
    let (_stdout, stderr, code) =
        run_bash_interactive(b"PROMPT_COMMAND='exit 19'\necho unreachable\n");
    assert_eq!(code, 19, "stderr={}", String::from_utf8_lossy(&stderr));
    assert!(!String::from_utf8_lossy(&stderr).contains("unreachable"));
}

#[test]
fn bash_ps1_escapes_promptvars_and_strips_ignore_markers() {
    let (stdout, stderr, code) = run_bash_interactive(
        br#"TAG=OK
PS1='\[\e[32m\]\s-\v-$TAG\[\e[0m\]\$ '
echo done
exit
"#,
    );
    assert_eq!(code, 0, "stderr={}", String::from_utf8_lossy(&stderr));
    assert!(String::from_utf8_lossy(&stdout).contains("done\n"));
    assert!(
        !stderr.contains(&0x01) && !stderr.contains(&0x02),
        "raw readline ignore bytes leaked into stderr: {stderr:?}"
    );
    let err_s = String::from_utf8_lossy(&stderr);
    assert!(
        err_s.contains("\x1b[32mbash-5.3-OK\x1b[0m$ "),
        "expected expanded ANSI Bash prompt, got stderr={err_s:?}"
    );
}

#[test]
fn bash_pty_starship_style_prompt_renders_cleanly() {
    let py = r#"
import errno, os, pty, select, signal, subprocess, sys, time
osh = sys.argv[1]
master, slave = pty.openpty()
env = os.environ.copy()
env["TERM"] = "xterm-256color"
p = subprocess.Popen(
    [osh, "bash", "--norc", "-i"],
    stdin=slave, stdout=slave, stderr=slave,
    env=env, close_fds=True, start_new_session=True,
)
os.close(slave)
buf = bytearray()
t0 = time.monotonic()
sent_setup = False
sent_exit = False
while time.monotonic() - t0 < 8.0:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            d = os.read(master, 8192)
        except OSError as e:
            if e.errno == errno.EIO:
                break
            raise
        if not d:
            break
        buf.extend(d)
    if not sent_setup and b"bash-5.3$" in buf:
        os.write(master, b"PROMPT_COMMAND=(\"PS1='\\[\\e[36m\\]STAR\\[\\e[0m\\]\\$ '\")\n")
        sent_setup = True
    elif sent_setup and not sent_exit and b"STAR" in buf:
        os.write(master, b"echo PTY_OK; exit\n")
        sent_exit = True
    if p.poll() is not None:
        break
try:
    p.wait(timeout=2)
except subprocess.TimeoutExpired:
    try:
        os.killpg(p.pid, signal.SIGKILL)
    except OSError:
        try:
            p.kill()
        except OSError:
            pass
    try:
        p.wait(timeout=2)
    except subprocess.TimeoutExpired:
        pass
os.close(master)
assert p.returncode == 0, f"rc={p.returncode} buf={bytes(buf)!r}"
assert b"\x01" not in buf and b"\x02" not in buf, f"raw 0x01/0x02 leaked: {bytes(buf)!r}"
assert b"\x1b[36mSTAR\x1b[0m$ " in buf, f"missing ANSI prompt: {bytes(buf)!r}"
assert b"PTY_OK" in buf, f"missing command output: {bytes(buf)!r}"
"#;
    let out = Command::new("python3")
        .args(["-c", py, OSH_BIN])
        .output()
        .expect("run python3 pty test");
    assert!(
        out.status.success(),
        "pty test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
