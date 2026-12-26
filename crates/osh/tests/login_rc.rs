#![forbid(unsafe_code)]

//! Integration tests for Zsh login RC lifecycle:
//! dynamic `ZDOTDIR` re-resolution after `.zshenv`, `.zprofile`, `.zshrc`,
//! `.zlogin`, `.zlogout`, `setopt NO_RCS`, and `-f` / `--no-rcs`.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("osh-login-rc-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_shell(bin: &str, arg0: &str, home: &Path, args: &[&str]) -> Output {
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let mut cmd = Command::new(bin);
    cmd.arg0(arg0)
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", path_env)
        .stdin(Stdio::null());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    cmd.output().expect("execute shell")
}

#[test]
fn login_argv0_dynamic_zdotdir_runs_full_rc_lifecycle_matching_zsh() {
    let root = make_temp_dir("order");
    let home = root.join("home");
    let zdot = root.join("zdot");
    fs::create_dir_all(&home).expect("create home");
    fs::create_dir_all(&zdot).expect("create zdot");

    fs::write(
        home.join(".zshenv"),
        format!("echo zshenv\nZDOTDIR=\"{}\"\n", zdot.display()),
    )
    .expect("write .zshenv");
    fs::write(zdot.join(".zprofile"), "echo zprofile\n").expect("write .zprofile");
    fs::write(zdot.join(".zshrc"), "echo zshrc\n").expect("write .zshrc");
    fs::write(zdot.join(".zlogin"), "echo zlogin\n").expect("write .zlogin");
    fs::write(zdot.join(".zlogout"), "echo zlogout\n").expect("write .zlogout");

    let osh_out = run_shell(OSH_BIN, "-zsh", &home, &["-i", "-c", "echo cmd"]);
    assert!(
        osh_out.status.success(),
        "osh failed: stderr={}",
        String::from_utf8_lossy(&osh_out.stderr)
    );
    let osh_stdout = String::from_utf8_lossy(&osh_out.stdout);
    let expected = "zshenv\nzprofile\nzshrc\nzlogin\ncmd\nzlogout\n";
    assert_eq!(osh_stdout, expected);

    if Path::new("/usr/bin/zsh").exists() {
        let zsh_out = run_shell("/usr/bin/zsh", "-zsh", &home, &["-i", "-c", "echo cmd"]);
        assert!(zsh_out.status.success());
        assert_eq!(
            osh_stdout,
            String::from_utf8_lossy(&zsh_out.stdout),
            "osh login RC order diverged from /usr/bin/zsh"
        );
    }

    // `.zlogout` failing command must not clobber the shell's exit code.
    fs::write(zdot.join(".zlogout"), "echo zlogout\nfalse\n").expect("write failing .zlogout");
    let exit_out = run_shell(OSH_BIN, "-zsh", &home, &["-i", "-c", "echo cmd; exit 7"]);
    assert_eq!(exit_out.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&exit_out.stdout), expected);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn setopt_no_rcs_in_zshenv_skips_remaining_startup_and_zlogout() {
    let root = make_temp_dir("norcs-zshenv");
    let home = root.join("home");
    let zdot = root.join("zdot");
    fs::create_dir_all(&home).expect("create home");
    fs::create_dir_all(&zdot).expect("create zdot");

    fs::write(
        home.join(".zshenv"),
        format!(
            "echo zshenv\nZDOTDIR=\"{}\"\nsetopt NO_RCS\n",
            zdot.display()
        ),
    )
    .expect("write .zshenv");
    fs::write(zdot.join(".zprofile"), "echo zprofile\n").expect("write .zprofile");
    fs::write(zdot.join(".zshrc"), "echo zshrc\n").expect("write .zshrc");
    fs::write(zdot.join(".zlogin"), "echo zlogin\n").expect("write .zlogin");
    fs::write(zdot.join(".zlogout"), "echo zlogout\n").expect("write .zlogout");

    let osh_out = run_shell(OSH_BIN, "-zsh", &home, &["-i", "-c", "echo cmd"]);
    assert!(
        osh_out.status.success(),
        "osh failed: stderr={}",
        String::from_utf8_lossy(&osh_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&osh_out.stdout), "zshenv\ncmd\n");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn no_rcs_flags_skip_all_rc_files_including_zshenv_and_zlogout() {
    let root = make_temp_dir("flags");
    let home = root.join("home");
    fs::create_dir_all(&home).expect("create home");

    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"] {
        fs::write(home.join(name), format!("echo {name}\n")).expect("write rc file");
    }

    for flag in ["-f", "--no-rcs"] {
        let out = run_shell(
            OSH_BIN,
            "-zsh",
            &home,
            &[flag, "-i", "-c", "[[ -o rcs ]] && echo rcs_on || echo cmd"],
        );
        assert!(
            out.status.success(),
            "osh {flag} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "cmd\n",
            "expected {flag} to skip all RC files and disable RCS option"
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn login_argv0_sets_zsh_login_option_and_plus_l_clears_it() {
    let root = make_temp_dir("login-opt");
    let home = root.join("home");
    fs::create_dir_all(&home).expect("create home");

    let on_out = run_shell(
        OSH_BIN,
        "-zsh",
        &home,
        &["-f", "-c", "[[ -o login ]] && echo login || echo nologin"],
    );
    assert!(
        on_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&on_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&on_out.stdout), "login\n");

    let off_out = run_shell(
        OSH_BIN,
        "-zsh",
        &home,
        &[
            "-f",
            "+l",
            "-c",
            "[[ -o login ]] && echo login || echo nologin",
        ],
    );
    assert!(
        off_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&off_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&off_out.stdout), "nologin\n");

    let _ = fs::remove_dir_all(&root);
}
