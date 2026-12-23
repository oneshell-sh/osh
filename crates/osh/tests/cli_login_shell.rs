use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn login_shell_status_prints_summary() {
    let dir = make_temp_dir("ls-status");
    let shims = dir.join("shims");
    for args in [&["login-shell"][..], &["login-shell", "status"][..]] {
        let out = Command::new(OSH_BIN)
            .args(args)
            .env("OSH_SHIMS_DIR", &shims)
            .env("XDG_CONFIG_HOME", dir.join("cfg"))
            .output()
            .expect("run login-shell status");
        assert_eq!(out.status.code(), Some(0), "args={args:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("account shell:"), "stdout={stdout:?}");
        assert!(stdout.contains("shims dir:"), "stdout={stdout:?}");
        assert!(
            stdout.contains("previous shell record:"),
            "stdout={stdout:?}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn login_shell_rejects_invalid_dialects_and_bare_osh() {
    for args in [
        &["login-shell", "set"][..],
        &["login-shell", "set", "osh"][..],
        &["login-shell", "set", "sh"][..],
        &["login-shell", "set", "dash"][..],
        &["login-shell", "set", "fish"][..],
        &["login-shell", "bogus"][..],
        &["login-shell", "revert", "extra"][..],
    ] {
        let out = Command::new(OSH_BIN)
            .args(args)
            .output()
            .expect("run invalid login-shell");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn login_shell_set_dry_run_smoke_tests_real_shims() {
    let dir = make_temp_dir("ls-dryrun");
    let shims = dir.join("shims");
    let install = Command::new(OSH_BIN)
        .args(["install-shims", shims.to_str().expect("utf8 path")])
        .output()
        .expect("install shims");
    assert_eq!(
        install.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&install.stderr)
    );

    for dialect in ["zsh", "bash"] {
        let out = Command::new(OSH_BIN)
            .args(["login-shell", "set", dialect, "--dry-run"])
            .env("OSH_SHIMS_DIR", &shims)
            .env("HOME", &dir)
            .output()
            .expect("run login-shell set --dry-run");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "dialect={dialect} stdout={stdout:?} stderr={stderr:?}"
        );
        assert!(stdout.contains("mode: dry-run"), "stdout={stdout:?}");
        assert!(stdout.contains("smoke test: ok"), "stdout={stdout:?}");
        assert!(stdout.contains("would run: chsh -s"), "stdout={stdout:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn login_shell_revert_dry_run_and_record_filtering() {
    let dir = make_temp_dir("ls-revert");
    let shims = dir.join("shims");
    let cfg = dir.join("cfg");
    fs::create_dir_all(cfg.join("osh")).expect("create cfg/osh");
    fs::write(cfg.join("osh/previous-shell"), "/bin/sh\n").expect("write record");

    let out = Command::new(OSH_BIN)
        .args(["login-shell", "revert", "--dry-run"])
        .env("OSH_SHIMS_DIR", &shims)
        .env("XDG_CONFIG_HOME", &cfg)
        .output()
        .expect("run login-shell revert --dry-run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let osh_saved = shims.join("zsh").display().to_string();
    let picked = osh::login_shell::pick_revert_target(
        Some(&osh_saved),
        Some("/bin/sh\n"),
        None,
        Some(&shims),
        &["/bin/sh"],
    );
    assert_eq!(picked, Some(PathBuf::from("/bin/sh")));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn login_shell_recognizes_other_osh_installs_and_dangling_shims() {
    let dir = make_temp_dir("ls-cross-install");
    let other_bin = dir.join("other/bin/osh");
    let other_shims = dir.join("other/libexec/osh");
    let active_bin = dir.join("active/bin/osh");
    let active_shims = dir.join("active/libexec/osh");
    fs::create_dir_all(other_bin.parent().expect("other bin parent")).expect("mkdir other/bin");
    fs::create_dir_all(&other_shims).expect("mkdir other/libexec/osh");
    fs::create_dir_all(active_bin.parent().expect("active bin parent")).expect("mkdir active/bin");
    fs::create_dir_all(&active_shims).expect("mkdir active/libexec/osh");
    fs::write(&other_bin, b"").expect("create other osh");
    fs::write(&active_bin, b"").expect("create active osh");

    #[cfg(unix)]
    {
        let other_zsh = other_shims.join("zsh");
        std::os::unix::fs::symlink(&other_bin, &other_zsh).expect("symlink other zsh");
        assert!(osh::login_shell::is_osh_shell_path(
            &other_zsh,
            Some(&active_bin),
            Some(&active_shims),
        ));
        let picked = osh::login_shell::pick_revert_target(
            other_zsh.to_str(),
            Some("/bin/sh\n"),
            Some(&active_bin),
            Some(&active_shims),
            &["/bin/sh"],
        );
        assert_eq!(picked, Some(PathBuf::from("/bin/sh")));

        let dangling = dir.join("removed/libexec/osh/bash");
        assert!(osh::login_shell::is_osh_shell_path(
            &dangling,
            Some(&active_bin),
            Some(&active_shims),
        ));
    }

    for system in ["/usr/bin/zsh", "/bin/bash", "/opt/homebrew/bin/zsh"] {
        assert!(
            !osh::login_shell::is_osh_shell_path(
                std::path::Path::new(system),
                Some(&active_bin),
                Some(&active_shims),
            ),
            "system shell falsely matched: {system}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bare_osh_prints_shell_specific_quick_start_hint() {
    let out_bash = Command::new(OSH_BIN)
        .env("SHELL", "/bin/bash")
        .output()
        .expect("run bare osh with bash");
    assert_eq!(out_bash.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out_bash.stdout).contains("Quick start: osh bash"),
        "stdout={}",
        String::from_utf8_lossy(&out_bash.stdout)
    );

    let out_zsh = Command::new(OSH_BIN)
        .env("SHELL", "/usr/bin/zsh")
        .output()
        .expect("run bare osh with zsh");
    assert_eq!(out_zsh.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out_zsh.stdout).contains("Quick start: osh zsh"),
        "stdout={}",
        String::from_utf8_lossy(&out_zsh.stdout)
    );
}
