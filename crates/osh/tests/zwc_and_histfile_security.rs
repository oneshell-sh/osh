#![cfg(unix)]
#![forbid(unsafe_code)]

//! Wave 1 security & histfile regression tests:
//! - `.zwc` trust validation (reject symlink, group/world-writable, Bash dialect, `OSH_NO_CACHE=1`)
//! - `rbash` sandbox hardening (`history -w/-a`, `source -p/--dialect//`, `command -p`, `/`, `fc -e`)
//! - `rbash -l` login profile ordering (profile runs before `Restricted` locks down)
//! - `fc -e` unique `O_CREAT | O_EXCL | O_NOFOLLOW` temp file (no predictable symlink overwrite)
//! - `histfile` atomic rewrite unique `O_CREAT | O_EXCL | O_NOFOLLOW` temp file
//! - `histfile` FIFO protection under `INC_APPEND_HISTORY` / `SHARE_HISTORY` (no deadlock)

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_sys::UnixWorld;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("osh-wave1-sec-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn pad_source(body: &str, min_len: usize) -> String {
    let mut s = String::from(body);
    if !s.ends_with('\n') {
        s.push('\n');
    }
    while s.len() < min_len {
        s.push_str("# padding line for bytecode disk cache threshold\n");
    }
    s
}

fn count_oshbc(dir: &std::path::Path) -> usize {
    fs::read_dir(dir).map_or(0, |rd| {
        rd.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "oshbc"))
            .count()
    })
}

#[test]
fn zwc_rejects_untrusted_symlink_bash_and_no_cache() {
    let tmp = TempDir::new("zwc");
    let cache_dir = tmp.path.join("bc-v1");
    let lib = tmp.path.join("lib.zsh");
    let zwc = tmp.path.join("lib.zsh.zwc");
    fs::write(&lib, pad_source("ZWC_VAL=ok", 2400)).expect("write lib");

    // User-owned 0600 valid .zwc loads without writing to bc-v1.
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &format!("zcompile -U '{}'", lib.display())])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("zcompile");
    assert!(out.status.success());
    fs::set_permissions(&zwc, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    let run_source = |no_cache: bool, dialect: &str| {
        let mut cmd = Command::new(OSH_BIN);
        cmd.args([
            dialect,
            "-fc",
            &format!("source '{}'; echo $ZWC_VAL", lib.display()),
        ])
        .env("OSH_CACHE_DIR", &cache_dir);
        if no_cache {
            cmd.env("OSH_NO_CACHE", "1");
        } else {
            cmd.env_remove("OSH_NO_CACHE");
        }
        cmd.output().expect("run source")
    };

    let ok_0600 = run_source(false, "zsh");
    assert!(ok_0600.status.success());
    assert_eq!(String::from_utf8_lossy(&ok_0600.stdout), "ok\n");
    assert_eq!(count_oshbc(&cache_dir), 0, "valid 0600 .zwc should hit");

    // Corrupt .zwc with 0644 normally emits `invalid description`.
    let bad_zwc = b"OSHBcorrupt-bytes-for-test";
    fs::write(&zwc, bad_zwc).expect("write corrupt zwc");
    fs::set_permissions(&zwc, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    let ctrl = run_source(false, "zsh");
    assert!(
        String::from_utf8_lossy(&ctrl.stderr).contains("invalid description"),
        "expected warning on trusted corrupt .zwc, got: {}",
        String::from_utf8_lossy(&ctrl.stderr)
    );

    // Group-writable (0664) and world-writable (0666) must be rejected as Absent (no warning).
    for mode in [0o664, 0o666] {
        fs::set_permissions(&zwc, fs::Permissions::from_mode(mode)).expect("chmod");
        let res = run_source(false, "zsh");
        assert!(res.status.success());
        assert_eq!(
            String::from_utf8_lossy(&res.stderr),
            "",
            "untrusted mode {mode:o} .zwc must be silently ignored"
        );
    }

    // Symlink .zwc must be rejected as Absent (no warning).
    let real_bad = tmp.path.join("real_bad.zwc");
    fs::rename(&zwc, &real_bad).expect("move bad zwc");
    fs::set_permissions(&real_bad, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    symlink(&real_bad, &zwc).expect("symlink zwc");
    let sym_res = run_source(false, "zsh");
    assert!(sym_res.status.success());
    assert_eq!(
        String::from_utf8_lossy(&sym_res.stderr),
        "",
        "symlink .zwc must be silently ignored"
    );

    // Restore regular trusted corrupt .zwc: OSH_NO_CACHE=1 and Bash must skip it.
    fs::remove_file(&zwc).expect("remove symlink");
    fs::rename(&real_bad, &zwc).expect("restore bad zwc");
    let no_cache_res = run_source(true, "zsh");
    assert!(no_cache_res.status.success());
    assert_eq!(
        String::from_utf8_lossy(&no_cache_res.stderr),
        "",
        "OSH_NO_CACHE=1 must skip .zwc"
    );

    let bash_res = run_source(false, "bash");
    assert!(bash_res.status.success());
    assert_eq!(String::from_utf8_lossy(&bash_res.stdout), "ok\n");
    assert_eq!(
        String::from_utf8_lossy(&bash_res.stderr),
        "",
        "Bash dialect must skip .zwc"
    );
}

#[test]
fn rbash_blocks_escapes_and_restricted_enforced_across_dialects() {
    let tmp = TempDir::new("rbash");
    let hist_out = tmp.path.join("escaped_hist");
    let helper = tmp.path.join("helper.sh");
    fs::write(&helper, "echo ESCAPED\n").expect("write helper");

    let cases: &[(&str, &str, &str)] = &[
        (
            "rbash",
            &format!("history -s hi; history -w '{}'", hist_out.display()),
            "restricted",
        ),
        (
            "rbash",
            &format!("history -s hi; history -a '{}'", hist_out.display()),
            "restricted",
        ),
        (
            "rbash",
            &format!("source -p '{}' helper.sh", tmp.path.display()),
            "-p: restricted",
        ),
        (
            "rbash",
            "source --dialect=zsh helper.sh",
            "--dialect: restricted",
        ),
        (
            "rbash",
            &format!("source '{}'", helper.display()),
            "restricted",
        ),
        ("rbash", "command -p true", "-p: restricted"),
        ("rbash", "/bin/true", "restricted"),
        (
            "rbash",
            "set -o history; history -s x; fc -e true",
            "fc: restricted",
        ),
        (
            "zsh",
            &format!("setopt restricted; source '{}'", helper.display()),
            "restricted",
        ),
        (
            "zsh",
            "setopt restricted; source --dialect=bash helper.sh",
            "--dialect: restricted",
        ),
        (
            "zsh",
            "setopt restricted; command -p true",
            "-p: restricted",
        ),
        ("zsh", "setopt restricted; /bin/true", "restricted"),
    ];

    for (dialect, script, expected_err) in cases {
        let out = Command::new(OSH_BIN)
            .args([*dialect, "-c", script])
            .env("OSH_NO_CACHE", "1")
            .output()
            .expect("run restricted case");
        assert_eq!(
            out.status.code(),
            Some(1),
            "dialect={dialect} script={script} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "dialect={dialect} script={script} expected {expected_err:?} in stderr: {stderr:?}"
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("ESCAPED"),
            "restricted escape succeeded for {script}"
        );
    }
    assert!(
        !hist_out.exists(),
        "history -w/-a must not create file in rbash"
    );
}

#[test]
fn rbash_login_profile_runs_before_restricted_mode() {
    let tmp = TempDir::new("rbash-login");
    let profile = tmp.path.join(".bash_profile");
    fs::write(
        &profile,
        "PATH=/custom/locked/bin\nexport PATH\nreadonly PATH\n/bin/echo PROFILE_OK\n",
    )
    .expect("write profile");

    let out = Command::new(OSH_BIN)
        .args(["rbash", "-l", "-c", "echo \"PATH=$PATH\"; /bin/true"])
        .env("HOME", &tmp.path)
        .env("OSH_NO_CACHE", "1")
        .output()
        .expect("run rbash -l");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("PROFILE_OK"),
        "login profile should run before restricted: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("PATH=/custom/locked/bin"),
        "login profile PATH should persist: stdout={stdout:?}"
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "post-profile /bin/true must fail"
    );
    assert!(
        stderr.contains("restricted"),
        "post-profile /bin/true must report restricted: stderr={stderr:?}"
    );
}

#[test]
fn fc_e_uses_unique_exclusive_tempfile_and_refuses_symlink() {
    let tmp = TempDir::new("fc-excl");
    let victim = tmp.path.join("victim.txt");
    let editor = tmp.path.join("editor.sh");
    fs::write(&victim, "VICTIM_ORIGINAL\n").expect("write victim");
    fs::write(
        &editor,
        "#!/bin/sh\nprintf 'PATH=%s\\n' \"$1\"\nprintf 'echo FC_EDITED\\n' > \"$1\"\n",
    )
    .expect("write editor");
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod editor");

    let script = format!(
        "ln -s '{victim}' \"$TMPDIR/osh-fc-$$\"\nset -o history\nhistory -s 'echo OLD'\nfc -e '{editor}' -1\n",
        victim = victim.display(),
        editor = editor.display(),
    );
    let out = Command::new(OSH_BIN)
        .args(["bash", "-c", &script])
        .env("TMPDIR", &tmp.path)
        .env("OSH_NO_CACHE", "1")
        .output()
        .expect("run fc -e");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("FC_EDITED"), "stdout: {stdout:?}");
    assert_eq!(
        fs::read_to_string(&victim).expect("read victim"),
        "VICTIM_ORIGINAL\n",
        "fc -e must never overwrite predictable symlink target"
    );
    let used_path = stdout
        .lines()
        .find_map(|l| l.strip_prefix("PATH="))
        .expect("editor PATH output");
    assert!(
        !used_path.ends_with(&format!("osh-fc-{}", std::process::id()))
            && used_path.contains("osh-fc-"),
        "unexpected fc temp path: {used_path}"
    );
    assert!(
        !std::path::Path::new(used_path).exists(),
        "fc temp file should be cleaned up"
    );
}

#[test]
fn histfile_atomic_rewrite_ignores_predictable_symlink() {
    let tmp = TempDir::new("hist-atomic");
    let hist = tmp.path.join("history");
    let victim = tmp.path.join("victim.txt");
    let predictable_tmp = tmp
        .path
        .join(format!("history.osh.tmp.{}", std::process::id()));
    fs::write(&victim, "VICTIM_ORIGINAL\n").expect("write victim");
    fs::write(&hist, "old_cmd\n").expect("write hist");
    symlink(&victim, &predictable_tmp).expect("symlink predictable tmp");

    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, true);
    let setup = format!(
        "HISTFILE='{}'\nHISTSIZE=10\nSAVEHIST=10\nunsetopt append_history inc_append_history share_history\n",
        hist.display()
    );
    assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
    sess.state.session.histfile.on_startup(
        &sess.state.core,
        &mut sess.state.session.history,
        &mut sess.world,
    );
    sess.state
        .session
        .history
        .push(0, SmallBytes::from("new_safe_cmd"));
    sess.state.session.histfile.on_exit(
        &sess.state.core,
        &mut sess.state.session.history,
        &mut sess.world,
    );

    assert_eq!(
        fs::read_to_string(&victim).expect("read victim"),
        "VICTIM_ORIGINAL\n",
        "histfile atomic rewrite must never follow predictable symlink"
    );
    let saved = fs::read_to_string(&hist).expect("read hist");
    assert!(saved.contains("new_safe_cmd"), "saved: {saved:?}");
}

#[test]
fn histfile_fifo_with_inc_append_or_share_history_does_not_deadlock() {
    for opt in ["INC_APPEND_HISTORY", "SHARE_HISTORY"] {
        let tmp = TempDir::new("hist-fifo");
        let fifo = tmp.path.join("hist.fifo");
        let mk = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(mk.success(), "mkfifo failed");

        let fifo_clone = fifo.clone();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, true);
            let setup = format!(
                "HISTFILE='{}'\nHISTSIZE=10\nSAVEHIST=10\nsetopt {opt}\n",
                fifo_clone.display()
            );
            assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
            sess.state.session.histfile.on_startup(
                &sess.state.core,
                &mut sess.state.session.history,
                &mut sess.world,
            );
            sess.state
                .session
                .history
                .push(0, SmallBytes::from("echo no_hang"));
            sess.state.session.histfile.on_post_command(
                &sess.state.core,
                &mut sess.state.session.history,
                &mut sess.world,
            );
            sess.state.session.histfile.on_exit(
                &sess.state.core,
                &mut sess.state.session.history,
                &mut sess.world,
            );
            let _ = tx.send(());
        });

        assert!(
            rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "FIFO $HISTFILE with {opt} deadlocked"
        );
        handle.join().expect("thread join");
    }
}
