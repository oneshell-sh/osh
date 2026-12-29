//! UX tests for modern terminal integration (`DEC 2026`, `OSC 133`), `Shift+Enter`
//! multiline editing, `osh doctor`, and `osh cache [status|clear]`.

use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd};
use osh_sys::MockWorld;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-ux-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_tty_zle(setup: &str, keys: &[u8]) -> (String, String) {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_stdin(keys);

    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
    let _ = sess.run_interactive_zle();
    (
        String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned(),
        String::from_utf8_lossy(sess.world.stderr_bytes()).into_owned(),
    )
}

#[test]
fn dec2026_and_osc133_emit_on_modern_term_and_respect_opt_out() {
    let (_out, err) = run_tty_zle("TERM=xterm-256color; PS1='%# '", b"echo hi\r\x04");
    assert!(
        err.contains("\x1b[?2004h"),
        "missing bracketed paste enable: {err:?}"
    );
    assert!(
        err.contains("\x1b[?2004l"),
        "missing bracketed paste disable: {err:?}"
    );
    assert!(err.contains("\x1b[?2026h"), "missing sync start: {err:?}");
    assert!(err.contains("\x1b[?2026l"), "missing sync end: {err:?}");
    assert!(err.contains("\x1b]133;A\x07"), "missing OSC 133;A: {err:?}");
    assert!(err.contains("\x1b]133;B\x07"), "missing OSC 133;B: {err:?}");
    assert!(err.contains("\x1b]133;C\x07"), "missing OSC 133;C: {err:?}");
    assert!(
        err.contains("\x1b]133;D;0\x07"),
        "missing OSC 133;D;0: {err:?}"
    );

    for setup in [
        "TERM=vt100; PS1='%# '",
        "TERM=dumb; PS1='%# '",
        "TERM=screen; PS1='%# '",
        "TERM=screen-256color; PS1='%# '",
        "TERM=xterm-256color; OSH_TERM_INTEGRATION=0; PS1='%# '",
    ] {
        let (_o, e) = run_tty_zle(setup, b"echo hi\r\x04");
        assert!(
            !e.contains("\x1b[?2004h") && !e.contains("\x1b[?2026h") && !e.contains("\x1b]133;"),
            "unexpected modern sequences for {setup}: {e:?}"
        );
    }

    // Do not wrap with duplicate 133;A/B when PS1 already emits OSC 133 (2 prompts for `true\r\x04`).
    let (_o, custom_err) = run_tty_zle(
        "TERM=xterm-256color; PS1=$'\\e]133;A\\a%# \\e]133;B\\a'",
        b"true\r\x04",
    );
    assert_eq!(
        custom_err.matches("\x1b]133;A\x07").count(),
        2,
        "expected one OSC 133;A per prompt: {custom_err:?}"
    );
    assert_eq!(
        custom_err.matches("\x1b]133;B\x07").count(),
        2,
        "expected one OSC 133;B per prompt: {custom_err:?}"
    );
}

#[test]
fn shift_enter_inserts_newline_and_executes_multiline_on_enter() {
    for seq in [
        b"\x1b[13;2u".as_slice(),
        b"\x1b[27;2;13~".as_slice(),
        b"\x1b\r".as_slice(),
        b"\x1b\n".as_slice(),
    ] {
        let mut keys = Vec::new();
        keys.extend_from_slice(b"print L1");
        keys.extend_from_slice(seq);
        keys.extend_from_slice(b"print L2\r\x04");
        let (out, _err) = run_tty_zle("bindkey -e; TERM=xterm-256color; PS1='> '", &keys);
        assert_eq!(out, "L1\nL2\n", "unexpected output for {seq:?}: {out:?}");
    }
}

#[test]
fn doctor_and_cache_commands_report_and_clear_safely() {
    let dir = temp_dir("cli");
    let cache_dir = dir.join("bytecode");
    let script = dir.join("init.zsh");
    let mut src = String::from("echo cached\n");
    for i in 0..80 {
        src.push_str(&format!("# padding line {i:03} for cache test\n"));
    }
    fs::write(&script, &src).expect("write init.zsh");

    let bin = env!("CARGO_BIN_EXE_osh");
    let warm = Command::new(bin)
        .args(["zsh", "-fc", &format!("source '{}'", script.display())])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run warm osh");
    assert!(warm.status.success());
    assert!(cache_dir.join("CACHEDIR.TAG").is_file());

    let doctor = Command::new(bin)
        .arg("doctor")
        .env("OSH_CACHE_DIR", &cache_dir)
        .env("TERM", "xterm-256color")
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run osh doctor");
    assert!(doctor.status.success());
    let doc_out = String::from_utf8_lossy(&doctor.stdout);
    for section in ["version:", "shims:", "cache:", "mcp:", "terminal:", "next:"] {
        assert!(doc_out.contains(section), "missing {section}: {doc_out}");
    }
    assert!(doc_out.contains("live:"), "doctor: {doc_out}");
    assert!(doc_out.contains("audit_log: disabled"), "doctor: {doc_out}");
    assert!(doc_out.contains("1 .oshbc files"), "doctor: {doc_out}");

    let doctor_audit = Command::new(bin)
        .arg("doctor")
        .env("OSH_CACHE_DIR", &cache_dir)
        .env("OSH_MCP_AUDIT_LOG", "/tmp/osh-doctor-audit.jsonl")
        .output()
        .expect("run osh doctor with audit log");
    assert!(doctor_audit.status.success());
    let audit_out = String::from_utf8_lossy(&doctor_audit.stdout);
    assert!(
        audit_out.contains("audit_log: /tmp/osh-doctor-audit.jsonl"),
        "doctor audit: {audit_out}"
    );

    let status = Command::new(bin)
        .args(["cache", "status"])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run osh cache status");
    assert!(status.status.success());
    let st_out = String::from_utf8_lossy(&status.stdout);
    assert!(st_out.contains("1 .oshbc files"), "status: {st_out}");
    assert!(st_out.contains("CACHEDIR.TAG: present"), "status: {st_out}");

    let clear = Command::new(bin)
        .args(["cache", "clear"])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run osh cache clear");
    assert!(clear.status.success());
    let cl_out = String::from_utf8_lossy(&clear.stdout);
    assert!(
        cl_out.contains("Cleared 1 cache file(s)"),
        "clear: {cl_out}"
    );
    assert!(
        cache_dir.join("CACHEDIR.TAG").is_file(),
        "CACHEDIR.TAG must be preserved after cache clear"
    );

    let bad = Command::new(bin)
        .args(["cache", "bogus"])
        .output()
        .expect("run osh cache bogus");
    assert_eq!(bad.status.code(), Some(2));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn zsh_trap_honors_double_dash_end_of_options() {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let script = r#"
trap -- '' SIGINT
trap -- 'echo bye' EXIT
listed=$(trap --)
print -r -- "LISTED=$listed"
trap -- - SIGINT
print -r -- "AFTER_CLEAR=$(trap --)"
eval "$listed"
trap -- - EXIT
print -r -- "AFTER_EVAL_CLEAR=$(trap --)"
"#;
    assert_eq!(sess.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    let out = String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned();
    assert!(out.contains("trap -- '' INT"), "missing INT trap: {out:?}");
    assert!(
        out.contains("trap -- 'echo bye' EXIT"),
        "missing EXIT trap: {out:?}"
    );
    assert!(
        out.contains("AFTER_CLEAR=trap -- 'echo bye' EXIT"),
        "expected EXIT retained after clearing SIGINT: {out:?}"
    );
    assert!(
        out.contains("AFTER_EVAL_CLEAR=trap -- '' INT"),
        "expected INT restored after eval: {out:?}"
    );

    let mut bad = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    assert_ne!(bad.eval_source(b"trap -- -p"), ExitStatus::SUCCESS);
    let err = String::from_utf8_lossy(bad.world.stderr_bytes());
    assert!(
        err.contains("undefined signal: -p"),
        "unexpected stderr: {err:?}"
    );
}

#[test]
fn pty_multiline_prompt_reuses_header_and_normalizes_cr_paste() {
    let bin = env!("CARGO_BIN_EXE_osh");
    let script = r#"
import os, pty, select, subprocess, time, termios, struct, fcntl, tempfile, sys
shell = sys.argv[1]
with tempfile.TemporaryDirectory() as home:
    env = os.environ.copy()
    env["HOME"] = home
    env["ZDOTDIR"] = home
    env["TERM"] = "xterm-256color"
    env["PS1"] = "\nheader-line\n> "
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    p = subprocess.Popen([shell, "zsh", "-f", "-i"], stdin=slave, stdout=slave, stderr=slave, env=env, close_fds=True, start_new_session=True)
    os.close(slave)
    def drain(w=0.6):
        out = b""
        end = time.time() + w
        while time.time() < end:
            r, _, _ = select.select([master], [], [], max(0.01, end - time.time()))
            if not r: break
            try:
                c = os.read(master, 65536)
                if not c: break
                out += c
            except OSError: break
        return out
    try:
        init = drain(1.0)
        assert init.count(b"\x1b]133;A\x07") == 1, f"init OSC 133;A: {init!r}"
        os.write(master, b"\x1b[200~echo one\recho two\recho three\x1b[201~")
        p_out = drain(0.5)
        assert b"\x1b]133;A\x07" not in p_out and b"header-line" not in p_out, f"paste re-emitted prompt: {p_out!r}"
        os.write(master, b"\x1b[D" * 24)
        drain(0.4)
        os.write(master, b"\x7f\x7f")
        bs_out = drain(0.5)
        assert b"\x1b]133;A\x07" not in bs_out, f"BS re-emitted OSC 133;A: {bs_out!r}"
        assert b"header-line" not in bs_out, f"BS re-printed header: {bs_out!r}"
        os.write(master, b"\r")
        run_out = drain(0.8)
        assert b"two" in run_out and b"three" in run_out and b"^M" not in run_out, f"bad run: {run_out!r}"
    finally:
        try: os.write(master, b"exit\r")
        except OSError: pass
        os.close(master)
        try: p.wait(timeout=2)
        except subprocess.TimeoutExpired: p.kill()
"#;
    let status = Command::new("python3")
        .args(["-c", script, bin])
        .status()
        .expect("run python3 pty check");
    assert!(status.success(), "multiline PTY regression failed");
}
