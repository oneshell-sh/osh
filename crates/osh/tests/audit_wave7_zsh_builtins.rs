//! Wave 7 Zsh builtins parity integration tests:
//! `bye`, `where`, `pushln`, `getln`, `r`, `ttyctl`, `log`, `logout`, `suspend`,
//! and `zmodload zsh/example` gating in `$builtins`.

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus};
use osh_sys::MockWorld;

fn run_zsh(script: &str) -> (ExitStatus, String, String) {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let status = sess.eval_source(script.as_bytes());
    let out = String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned();
    let err = String::from_utf8_lossy(sess.world.stderr_bytes()).into_owned();
    (status, out, err)
}

#[test]
fn zsh_wave7_core_builtins_behave_like_zsh() {
    let (st, out, _) = run_zsh("bye 7");
    assert_eq!(st, ExitStatus(7));
    assert!(out.is_empty());

    let (st, out, _) = run_zsh("pushln -n foo bar; getln x; print -r -- \"<$x>\"");
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(out, "<-n foo bar>\n");

    let (st, out, _) = run_zsh("ttyctl; ttyctl -f; ttyctl; ttyctl -u; ttyctl");
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(out, "tty is not frozen\ntty is frozen\ntty is not frozen\n");

    let (st, out, _) = run_zsh("log");
    assert_eq!(st, ExitStatus::SUCCESS);
    assert!(out.is_empty());

    let (st, _, err) = run_zsh("logout");
    assert_eq!(st, ExitStatus::FAILURE);
    assert!(err.contains("not login shell"), "logout err: {err:?}");

    let (st, _, err) = run_zsh("suspend");
    assert_eq!(st, ExitStatus::FAILURE);
    assert!(err.contains("cannot suspend"), "suspend err: {err:?}");
}

#[test]
fn zsh_where_reports_builtin_and_path_matches() {
    let base = std::env::temp_dir().join(format!("osh-wave7-where-{}", std::process::id()));
    let d1 = base.join("d1");
    let d2 = base.join("d2");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&d1).expect("create d1");
    std::fs::create_dir_all(&d2).expect("create d2");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for dir in [&d1, &d2] {
            let p = dir.join("echo");
            std::fs::write(&p, b"#!/bin/sh\n").expect("write echo");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))
                .expect("chmod echo");
        }
    }
    let script = format!("PATH={}:{}; where echo", d1.display(), d2.display());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_osh"))
        .args(["zsh", "-fc", &script])
        .output()
        .expect("run osh zsh where echo");
    let _ = std::fs::remove_dir_all(&base);
    assert!(output.status.success(), "status: {:?}", output.status);
    let out = String::from_utf8_lossy(&output.stdout);
    let expected = format!(
        "echo: shell built-in command\n{}/echo\n{}/echo\n",
        d1.display(),
        d2.display()
    );
    assert_eq!(out, expected);
}

#[test]
fn zsh_r_reexecutes_history_event_with_substitution() {
    let (st, out, err) = run_zsh(
        r#"
print -s "echo first"
print -s "echo foo"
r 1
r foo=baz 2
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS, "r stderr: {err:?}");
    assert_eq!(out, "first\nbaz\n");
    assert!(
        err.contains("echo first\n") && err.contains("echo baz\n"),
        "{err:?}"
    );

    let (st, _, err) = run_zsh("r");
    assert_eq!(st, ExitStatus::FAILURE);
    assert!(err.contains("no such event: 0"), "{err:?}");
}

#[test]
fn zsh_example_builtin_gated_and_new_builtins_exposed() {
    let (st, out, _) = run_zsh(
        r#"
print -r -- "${builtins[example]:-UNSET}" "${builtins[where]:-UNSET}" "${builtins[bye]:-UNSET}" "${builtins[pushln]:-UNSET}" "${builtins[getln]:-UNSET}" "${builtins[r]:-UNSET}" "${builtins[ttyctl]:-UNSET}" "${builtins[log]:-UNSET}" "${builtins[logout]:-UNSET}" "${builtins[suspend]:-UNSET}"
zmodload zsh/example
print -r -- "${builtins[example]:-UNSET}"
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(
        out,
        "UNSET defined defined defined defined defined defined defined defined defined\ndefined\n"
    );
}

#[test]
fn zsh_precommand_modifiers_noglob_and_dash_are_builtins() {
    let (st, out, err) = run_zsh(
        r#"
whence -w noglob
whence -w -- -
type noglob
command -v noglob
print -r -- "${builtins[noglob]:-UNSET}" "${builtins[-]:-UNSET}"
builtin noglob print -r -- hi
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS, "err={err:?}");
    assert_eq!(
        out,
        "noglob: builtin\n-: builtin\nnoglob is a shell builtin\nnoglob\ndefined defined\nhi\n"
    );

    let (st, out, err) = run_zsh("whence -w -");
    assert_eq!(st, ExitStatus::FAILURE, "err={err:?}");
    assert!(out.is_empty(), "whence -w - out={out:?}");

    let (st, out, err) = run_zsh(
        r#"
whence -w - echo
whence -w compcall
print -r -- "${builtins[compcall]:-UNSET}"
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS, "err={err:?}");
    assert_eq!(out, "echo: builtin\ncompcall: builtin\ndefined\n");
}
