#![forbid(unsafe_code)]

//! Wave 1 Bash Core regression tests:
//! - `read -s` PTY echo suppression, canonical editing, and restore on normal return / timeout
//! - Bash `[[ -o <opt> ]]` and `test -o <opt>` dispatch (with Zsh mode preserved)
//! - `test -N` strict `(mtime_sec, mtime_nsec) > (atime_sec, atime_nsec)` comparison
//! - `test -t <non-int>` validation (`integer expected`, rc=2)
//! - `mapfile -d '' -C` strips NUL bytes before invoking the callback

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use osh_core::{ExitStatus, Fd, NulFreeBytes};
use osh_sys::{
    FdIo, ForkOutcome, PollReady, ProcessOps, SignalSet, SpawnSpec, TtyOps, UnixWorld, WaitOpts,
    WaitStatus,
};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};

fn nfb(s: &str) -> NulFreeBytes {
    NulFreeBytes::new(s).expect("literal has no interior NUL")
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-wave1-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn wait_ready(world: &mut UnixWorld, fd: Fd, timeout_ms: i32) -> bool {
    world
        .poll_readable(&[fd], timeout_ms)
        .unwrap_or_default()
        .iter()
        .any(|r: &PollReady| r.readable || r.hangup || r.error)
}

fn run_on_pty(script: &str, input_chunks: &[(Duration, &[u8])]) -> (Vec<u8>, i32) {
    let mut world = UnixWorld::new();
    let (master, slave) = world.open_pty(true, false).expect("open_pty");
    let pid = match world.fork_subshell().expect("fork pty child") {
        ForkOutcome::Child => {
            let _ = world.close_fd(master);
            if world.setup_pty_child(slave).is_err() {
                world.exit_subshell(ExitStatus(126));
            }
            let spec = SpawnSpec {
                program: nfb(OSH_BIN),
                argv: vec![nfb(OSH_BIN), nfb("bash"), nfb("-c"), nfb(script)],
                envp: vec![nfb("PATH=/usr/bin:/bin"), nfb("TERM=dumb")],
                cwd: None,
                fd_actions: Vec::new(),
                pgid: None,
                reset_signals: SignalSet::EMPTY,
                script_shell: None,
            };
            match world.exec_replace_with_envp(&spec, &spec.envp) {
                Ok(()) => world.exit_subshell(ExitStatus::SUCCESS),
                Err(_) => world.exit_subshell(ExitStatus(127)),
            }
        }
        ForkOutcome::Parent { child } => child,
    };
    let _ = world.close_fd(slave);

    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut next_chunk = 0usize;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    let mut exit_code: Option<i32> = None;

    while Instant::now() < deadline {
        if next_chunk < input_chunks.len() && start.elapsed() >= input_chunks[next_chunk].0 {
            let _ = world.write_fd(master, input_chunks[next_chunk].1);
            next_chunk += 1;
        }
        if wait_ready(&mut world, master, 25) {
            match world.read_fd(master, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.is_interrupted() || e.is_would_block() => {}
                Err(_) => break,
            }
        }
        if exit_code.is_none()
            && let Ok(WaitStatus::Exited(st)) = world.wait_pid(
                pid,
                WaitOpts {
                    nohang: true,
                    ..WaitOpts::default()
                },
            )
        {
            exit_code = Some(st.code());
            if !wait_ready(&mut world, master, 50) {
                break;
            }
        }
    }

    let code = match exit_code {
        Some(c) => c,
        None => match world.wait_pid(pid, WaitOpts::default()) {
            Ok(WaitStatus::Exited(st)) => st.code(),
            Ok(WaitStatus::Signaled(sig)) => 128 + sig.0,
            _ => -1,
        },
    };
    let _ = world.close_fd(master);
    (out, code)
}

#[test]
fn read_silent_suppresses_echo_keeps_canonical_and_restores_termios() {
    // Normal return with backspace editing under canonical mode.
    let script = concat!(
        "before=$(stty -g)\n",
        "read -s pw\n",
        "rc=$?\n",
        "after=$(stty -g)\n",
        "printf 'RC:%d|PW:%s|SAME:%s\\n' \"$rc\" \"$pw\" \"$([[ $before == $after ]] && echo yes || echo no)\"\n",
    );
    // Write `s3cX`, DEL (backspace), `r3t\n` after giving osh time to disable echo.
    let (out, code) = run_on_pty(script, &[(Duration::from_millis(200), b"s3cX\x7fr3t\n")]);
    let text = String::from_utf8_lossy(&out);
    assert_eq!(code, 0, "pty output: {text:?}");
    assert!(
        text.contains("RC:0|PW:s3cr3t|SAME:yes"),
        "expected canonical edit + restored termios, got: {text:?}"
    );
    let stripped = text.replace("RC:0|PW:s3cr3t|SAME:yes", "");
    assert!(
        !stripped.contains("s3cr3t") && !stripped.contains("s3cX"),
        "password must not be echoed on PTY, got: {text:?}"
    );

    // Timeout exit path must also restore termios.
    let timeout_script = concat!(
        "before=$(stty -g)\n",
        "read -s -t 0.1 pw\n",
        "rc=$?\n",
        "after=$(stty -g)\n",
        "printf 'RC:%d|SAME:%s\\n' \"$rc\" \"$([[ $before == $after ]] && echo yes || echo no)\"\n",
    );
    let (tout, tcode) = run_on_pty(timeout_script, &[]);
    let ttext = String::from_utf8_lossy(&tout);
    assert_eq!(tcode, 0, "timeout pty output: {ttext:?}");
    assert!(
        ttext.contains("RC:142|SAME:yes"),
        "expected timeout restore, got: {ttext:?}"
    );
}

#[test]
fn bash_cond_and_test_dash_o_dispatch_bash_options_without_zsh_errors() {
    let script = concat!(
        "set -o errexit\n",
        "[[ -o errexit ]]; echo \"c_e1:$?\"\n",
        "test -o errexit; echo \"t_e1:$?\"\n",
        "set +o errexit\n",
        "[[ -o errexit ]]; echo \"c_e0:$?\"\n",
        "test -o errexit; echo \"t_e0:$?\"\n",
        "set -o pipefail\n",
        "[[ -o pipefail ]]; echo \"c_p1:$?\"\n",
        "test -o pipefail; echo \"t_p1:$?\"\n",
        "set +o pipefail\n",
        "[[ -o pipefail ]]; echo \"c_p0:$?\"\n",
        "test -o pipefail; echo \"t_p0:$?\"\n",
        "[[ -o allexport ]]; echo \"c_a0:$?\"\n",
        "set -o allexport\n",
        "[[ -o allexport ]]; echo \"c_a1:$?\"\n",
        "test -o allexport; echo \"t_a1:$?\"\n",
        "set +o allexport\n",
        "[[ -o no_such_bash_opt ]]; echo \"c_u:$?\"\n",
        "test -o no_such_bash_opt; echo \"t_u:$?\"\n",
        "[[ -o extendedglob ]]; echo \"c_z:$?\"\n",
        "test -o extendedglob; echo \"t_z:$?\"\n",
    );
    let out = Command::new(OSH_BIN)
        .args(["bash", "-c", script])
        .output()
        .expect("run osh bash");
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stderr.is_empty(),
        "unexpected stderr in Bash mode: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "c_e1:0\nt_e1:0\n",
            "c_e0:1\nt_e0:1\n",
            "c_p1:0\nt_p1:0\n",
            "c_p0:1\nt_p0:1\n",
            "c_a0:1\nc_a1:0\nt_a1:0\n",
            "c_u:1\nt_u:1\n",
            "c_z:1\nt_z:1\n",
        )
    );

    // Zsh mode preserves rc=3 + diagnostic for `[[ -o invalid ]]` and rc=2 for `test -o`.
    let z_cond = Command::new(OSH_BIN)
        .args(["zsh", "-fc", "[[ -o no_such_zsh_opt ]]"])
        .output()
        .expect("run osh zsh cond");
    assert_eq!(z_cond.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&z_cond.stderr).contains("no such option"),
        "expected zsh diagnostic, got: {:?}",
        String::from_utf8_lossy(&z_cond.stderr)
    );
    let z_test = Command::new(OSH_BIN)
        .args(["zsh", "-fc", "test -o errexit"])
        .output()
        .expect("run osh zsh test");
    assert_eq!(z_test.status.code(), Some(2));
}

#[test]
fn test_dash_n_uses_strict_nanosecond_mtime_gt_atime() {
    let dir = make_temp_dir("test-n");
    let equal = dir.join("equal");
    let newer_ns = dir.join("newer_ns");
    let older_ns = dir.join("older_ns");
    std::fs::write(&equal, b"x").expect("write equal");
    std::fs::write(&newer_ns, b"x").expect("write newer_ns");
    std::fs::write(&older_ns, b"x").expect("write older_ns");

    let touch = |path: &PathBuf, flag: &str, ts: &str| {
        let st = Command::new("touch")
            .args([flag, "-d", ts])
            .arg(path)
            .status()
            .expect("run touch");
        assert!(st.success(), "touch {flag} -d {ts} failed");
    };
    touch(&equal, "-a", "2025-01-01T00:00:00.500000000Z");
    touch(&equal, "-m", "2025-01-01T00:00:00.500000000Z");
    touch(&newer_ns, "-a", "2025-01-01T00:00:00.500000000Z");
    touch(&newer_ns, "-m", "2025-01-01T00:00:00.500001000Z");
    touch(&older_ns, "-a", "2025-01-01T00:00:00.500001000Z");
    touch(&older_ns, "-m", "2025-01-01T00:00:00.500000000Z");

    let script = format!(
        "test -N '{}'; echo eq:$?; \
         test -N '{}'; echo new:$?; \
         test -N '{}'; echo old:$?; \
         test -N '{}/missing'; echo mis:$?",
        equal.display(),
        newer_ns.display(),
        older_ns.display(),
        dir.display()
    );
    let out = Command::new(OSH_BIN)
        .args(["bash", "-c", &script])
        .output()
        .expect("run test -N");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "eq:1\nnew:0\nold:1\nmis:1\n"
    );
}

#[test]
fn test_dash_t_rejects_non_integer_and_mapfile_nul_callback_has_no_nuls() {
    let out = Command::new(OSH_BIN)
        .args([
            "bash",
            "-c",
            "test -t abc; echo r1:$?; test -t ' '; echo r2:$?; test -t 42; echo r3:$?",
        ])
        .output()
        .expect("run test -t");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "r1:2\nr2:2\nr3:1\n");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("abc: integer expected"), "stderr: {err:?}");
    assert!(err.contains(" : integer expected"), "stderr: {err:?}");

    let mapfile_script = concat!(
        "printf 'abc\\0def\\0ghi\\0jkl\\0' | { ",
        "mapfile -C echo -c 1 -d '' A; ",
        "echo \"${A[@]}\"; }",
    );
    let osh_mf = Command::new(OSH_BIN)
        .args(["bash", "-c", mapfile_script])
        .output()
        .expect("run osh mapfile");
    let bash_mf = Command::new(BASH_BIN)
        .args(["--norc", "--noprofile", "-c", mapfile_script])
        .output()
        .expect("run bash mapfile");
    assert_eq!(osh_mf.status.code(), Some(0));
    assert!(
        !osh_mf.stdout.contains(&0),
        "mapfile -d '' -C output must not contain NUL bytes: {:?}",
        osh_mf.stdout
    );
    assert_eq!(osh_mf.stdout, bash_mf.stdout);
}
