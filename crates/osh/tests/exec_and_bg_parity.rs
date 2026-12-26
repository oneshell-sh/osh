#![forbid(unsafe_code)]

//! Cross-dialect (`zsh`, `bash`, `bash --posix`, `dash`) parity regressions for:
//! - dynamically expanded `exec` replacing the process image in place
//! - non-interactive background `&` ignoring `SIGINT`/`SIGQUIT`
//! - `exec` failure suppressing `EXIT` traps in Zsh/Bash (but not Dash)
//! - assignment-only `A=1 exec` persistence per dialect
//! - Zsh `command exec` respecting `POSIX_BUILTINS`
//! - POSIX `command exec </missing` suppressing redirection abort

use std::process::Command;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_osh(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(OSH_BIN)
        .args(args)
        .output()
        .expect("spawn osh");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn dynamic_exec_replaces_process_in_place_across_dialects() {
    let script = r#"echo SH=$$; e=exec; $e python3 -c "import os; print('PID='+str(os.getpid()))""#;
    for args in [
        vec!["zsh", "-fc", script],
        vec!["bash", "--norc", "--noprofile", "-c", script],
        vec!["dash", "-c", script],
    ] {
        let (rc, stdout, stderr) = run_osh(&args);
        assert_eq!(rc, 0, "args={args:?} stderr={stderr}");
        let sh = stdout
            .lines()
            .find_map(|l| l.strip_prefix("SH="))
            .expect("missing SH=");
        let pid = stdout
            .lines()
            .find_map(|l| l.strip_prefix("PID="))
            .expect("missing PID=");
        assert_eq!(pid, sh, "args={args:?} stdout={stdout:?}");
    }
}

#[test]
fn noninteractive_bg_ignores_sigint_and_sigquit_across_dialects() {
    let single = r#"python3 -c "import signal; print(signal.getsignal(signal.SIGINT)==signal.SIG_IGN, signal.getsignal(signal.SIGQUIT)==signal.SIG_IGN)" & wait"#;
    let piped = r#"true | python3 -c "import signal; print(signal.getsignal(signal.SIGINT)==signal.SIG_IGN, signal.getsignal(signal.SIGQUIT)==signal.SIG_IGN)" & wait"#;
    for script in [single, piped] {
        for args in [
            vec!["zsh", "-fc", script],
            vec!["bash", "--norc", "--noprofile", "-c", script],
            vec!["dash", "-c", script],
        ] {
            let (rc, stdout, stderr) = run_osh(&args);
            assert_eq!(rc, 0, "args={args:?} stderr={stderr}");
            assert_eq!(
                stdout.trim(),
                "True True",
                "args={args:?} stdout={stdout:?}"
            );
        }
    }
}

#[test]
fn exec_failure_suppresses_exit_trap_in_zsh_and_bash_only() {
    let top = r#"trap 'echo TRAP' EXIT; exec /nonexistent_osh_exec_xyz 2>/dev/null"#;
    let sub = r#"(trap 'echo TRAP' EXIT; exec /nonexistent_osh_exec_xyz 2>/dev/null); echo RC=$?"#;

    for args in [
        vec!["zsh", "-fc", top],
        vec!["bash", "--norc", "--noprofile", "-c", top],
        vec!["bash", "--posix", "--norc", "--noprofile", "-c", top],
    ] {
        let (rc, stdout, _) = run_osh(&args);
        assert_eq!(rc, 127, "args={args:?}");
        assert!(
            !stdout.contains("TRAP"),
            "EXIT trap must not fire: args={args:?} stdout={stdout:?}"
        );
    }

    let (rc, stdout, _) = run_osh(&["dash", "-c", top]);
    assert_eq!(rc, 127);
    assert!(
        stdout.contains("TRAP"),
        "dash must fire EXIT trap: {stdout:?}"
    );

    for args in [
        vec!["zsh", "-fc", sub],
        vec!["bash", "--norc", "--noprofile", "-c", sub],
    ] {
        let (rc, stdout, _) = run_osh(&args);
        assert_eq!(rc, 0, "args={args:?}");
        assert_eq!(stdout.trim(), "RC=127", "args={args:?} stdout={stdout:?}");
    }

    let (rc, stdout, _) = run_osh(&["dash", "-c", sub]);
    assert_eq!(rc, 0);
    assert!(
        stdout.contains("TRAP") && stdout.contains("RC=127"),
        "dash subshell must fire EXIT trap: {stdout:?}"
    );
}

#[test]
fn exec_prefix_assign_without_cmd_matches_dialect_persistence() {
    let script = r#"A=1 exec; echo "A=$A""#;
    for (args, expected) in [
        (vec!["zsh", "-fc", script], "A=1"),
        (vec!["dash", "-c", script], "A=1"),
        (
            vec!["bash", "--posix", "--norc", "--noprofile", "-c", script],
            "A=1",
        ),
        (vec!["bash", "--norc", "--noprofile", "-c", script], "A="),
    ] {
        let (rc, stdout, stderr) = run_osh(&args);
        assert_eq!(rc, 0, "args={args:?} stderr={stderr}");
        assert_eq!(stdout.trim(), expected, "args={args:?} stdout={stdout:?}");
    }

    let zsh_redir = r#"x=43; x=NotUsed exec 3>/dev/null; echo "x=$x""#;
    let (rc, stdout, stderr) = run_osh(&["zsh", "-fc", zsh_redir]);
    assert_eq!(rc, 0, "zsh_redir stderr={stderr}");
    assert_eq!(stdout.trim(), "x=43", "zsh_redir stdout={stdout:?}");

    let zsh_posix_redir = r#"setopt POSIX_BUILTINS; x=45; x=Used exec 3>/dev/null; echo "x=$x""#;
    let (rc, stdout, stderr) = run_osh(&["zsh", "-fc", zsh_posix_redir]);
    assert_eq!(rc, 0, "zsh_posix_redir stderr={stderr}");
    assert_eq!(stdout.trim(), "x=Used", "zsh_posix_redir stdout={stdout:?}");
}

#[test]
fn zsh_command_exec_respects_posix_builtins() {
    let true_bin = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let cmd = format!("command exec {true_bin}");
    let posix_cmd = format!("setopt POSIX_BUILTINS; command exec {true_bin}");

    let (rc_zsh, _, _) = run_osh(&["zsh", "-fc", &cmd]);
    assert_eq!(rc_zsh, 127);

    let (rc_zsh_posix, _, _) = run_osh(&["zsh", "-fc", &posix_cmd]);
    assert_eq!(rc_zsh_posix, 0);

    let (rc_bash, _, _) = run_osh(&["bash", "--norc", "--noprofile", "-c", &cmd]);
    assert_eq!(rc_bash, 0);

    let (rc_dash, _, _) = run_osh(&["dash", "-c", &cmd]);
    assert_eq!(rc_dash, 0);
}

#[test]
fn posix_command_exec_suppresses_redir_abort() {
    let plain = r#"exec </nonexistent_osh_redir_xyz 2>/dev/null; echo AFTER"#;
    let under_cmd = r#"command exec </nonexistent_osh_redir_xyz 2>/dev/null; echo AFTER=$?"#;

    for args in [
        vec!["dash", "-c", plain],
        vec!["bash", "--posix", "--norc", "--noprofile", "-c", plain],
    ] {
        let (rc, stdout, _) = run_osh(&args);
        assert_ne!(rc, 0, "args={args:?}");
        assert!(
            !stdout.contains("AFTER"),
            "plain exec bad redir must abort: args={args:?} stdout={stdout:?}"
        );
    }

    for args in [
        vec!["dash", "-c", under_cmd],
        vec!["bash", "--posix", "--norc", "--noprofile", "-c", under_cmd],
    ] {
        let (rc, stdout, _) = run_osh(&args);
        assert_eq!(rc, 0, "args={args:?}");
        assert_eq!(stdout.trim(), "AFTER=1", "args={args:?} stdout={stdout:?}");
    }
}
