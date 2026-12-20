#![forbid(unsafe_code)]

//! Wave 6 regression tests covering Bash `BASH_ARGV0`, `noassign` variables, `BASH_XTRACEFD`
//! validation, and Zsh non-ASCII `IFS` validation alongside the ASCII fast path.

use std::process::{Command, Output, Stdio};

fn run_osh(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_osh"))
        .env("OSH_NO_CACHE", "1")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute osh")
}

#[test]
fn bash_argv0_updates_dollar_zero_and_persists_from_function() {
    let script = r#"
BASH_ARGV0=hello
printf '1:%s|%s\n' "$0" "$BASH_ARGV0"
setarg0() { BASH_ARGV0="$1"; }
setarg0 arg0
printf '2:%s|%s\n' "$0" "$BASH_ARGV0"
BASH_ARGV0+=_ext
printf '3:%s|%s\n' "$0" "$BASH_ARGV0"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "1:hello|hello\n2:arg0|arg0\n3:arg0_ext|arg0_ext\n"
    );
}

#[test]
fn bash_noassign_vars_ignore_scalar_and_subscript_assignments() {
    let script = r#"
FUNCNAME=42
echo "fn_rc=$? fn=<$FUNCNAME>"
GROUPS[0]=-1
echo "grp_rc=$?"
[[ ${GROUPS[0]} != -1 ]] && echo "grp_ok"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "fn_rc=0 fn=<>\ngrp_rc=0\ngrp_ok\n"
    );
}

#[test]
fn bash_xtracefd_warns_on_closed_fd_and_accepts_open_fd() {
    let bad = run_osh(&["--dialect=bash", "-c", "BASH_XTRACEFD=4; echo rc=$?"]);
    assert!(bad.status.success());
    assert_eq!(String::from_utf8_lossy(&bad.stdout), "rc=0\n");
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_err.contains("BASH_XTRACEFD: 4: invalid value for trace file descriptor"),
        "stderr={bad_err:?}"
    );

    let ok = run_osh(&[
        "--dialect=bash",
        "-c",
        "exec 4>/dev/null; BASH_XTRACEFD=4; echo rc=$?",
    ]);
    assert!(ok.status.success());
    assert_eq!(String::from_utf8_lossy(&ok.stdout), "rc=0\n");
    assert_eq!(String::from_utf8_lossy(&ok.stderr), "");
}

#[test]
fn zsh_invalid_non_ascii_ifs_still_warns_and_resets() {
    let out = run_osh(&[
        "-c",
        "LC_ALL=C; IFS=$'\\xff'; printf 'len=%s\\n' \"${#IFS}\"",
    ]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("IFS has an invalid character"),
        "stderr={stderr:?}"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "len=4\n");
}
