#![cfg(unix)]
#![forbid(unsafe_code)]

//! Wave 3 POSIX & hardening-tail regression tests:
//! - POSIX / `emulate sh` / `emulate ksh` isolate `PATH`/`path` and `argv`
//! - Non-Zsh `eval` syntax errors propagate without double-prefix/double-newline, aborting
//!   non-interactive POSIX/`sh`/`bash --posix` with rc=2 and returning rc=2 in non-POSIX bash
//! - `command` suppresses special-builtin aborts in Zsh `POSIX_BUILTINS` as well as POSIX/sh
//! - `whence -w` skips reserved words disabled via `disable -r`
//! - Bash `set -o posix` aborts non-interactive shell with rc=2 on invalid `-o` or flag
//! - `try_combine_fragments` propagates `MAX_CARTESIAN_ITEMS` errors through `expand.rs`

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("osh-wave3-posix-{tag}-{}-{id}", std::process::id()));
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

fn run_osh(args: &[&str]) -> std::process::Output {
    Command::new(OSH_BIN)
        .args(args)
        .env("OSH_NO_CACHE", "1")
        .output()
        .expect("run osh")
}

#[test]
fn posix_sh_and_ksh_isolate_path_and_argv() {
    // Upper/lower `PATH`/`path` must not mirror under dash, sh, or Zsh `emulate sh`/`ksh`.
    for args in [
        &[
            "dash",
            "-c",
            "PATH=/usr/bin:/bin; path=custom; echo \"$PATH|$path\"",
        ][..],
        &[
            "sh",
            "-c",
            "PATH=/usr/bin:/bin; path=custom; echo \"$PATH|$path\"",
        ][..],
        &[
            "zsh",
            "-fc",
            "emulate sh; PATH=/usr/bin:/bin; path=custom; echo \"$PATH|$path\"",
        ][..],
        &[
            "zsh",
            "-fc",
            "emulate ksh; PATH=/usr/bin:/bin; path=custom; echo \"$PATH|$path\"",
        ][..],
    ] {
        let out = run_osh(args);
        assert!(
            out.status.success(),
            "args={args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "/usr/bin:/bin|custom\n",
            "args={args:?}"
        );
    }

    // Assigning `argv` or `argv[1]` must not overwrite positional parameters in POSIX/sh emulation.
    let zsh_sh_argv = run_osh(&[
        "zsh",
        "-fc",
        "emulate sh; set -- a b; argv=hello; echo \"$1|$2|$argv\"; argv=(x y); echo \"$1|$2\"; argv[1]=z; echo \"$1|$2\"",
    ]);
    assert!(
        zsh_sh_argv.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&zsh_sh_argv.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&zsh_sh_argv.stdout),
        "a|b|hello\na|b\na|b\n"
    );

    // Default Zsh still ties `PATH`/`path`.
    let zsh_tied = run_osh(&[
        "zsh",
        "-fc",
        "PATH=/usr/bin:/bin; path=(/tmp); echo \"$PATH|${path[1]}\"",
    ]);
    assert!(zsh_tied.status.success());
    assert_eq!(String::from_utf8_lossy(&zsh_tied.stdout), "/tmp|/tmp\n");
}

#[test]
fn non_zsh_eval_syntax_error_propagation_and_formatting() {
    for dialect in ["dash", "sh"] {
        let out = run_osh(&[dialect, "-c", r#"eval "("; echo AFTER"#]);
        assert_eq!(out.status.code(), Some(2), "dialect={dialect}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "",
            "dialect={dialect}"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !err.is_empty(),
            "dialect={dialect} should report syntax error"
        );
        assert!(
            !err.ends_with("\n\n"),
            "dialect={dialect} stderr must not double-newline: {err:?}"
        );
        assert!(
            !err.contains(&format!("{dialect}: {dialect}:")),
            "dialect={dialect} stderr must not double-prefix: {err:?}"
        );

        let subshell_rc = run_osh(&[dialect, "-c", r#"eval "(exit 2)"; echo AFTER:$?"#]);
        assert_eq!(subshell_rc.status.code(), Some(0), "dialect={dialect}");
        assert_eq!(
            String::from_utf8_lossy(&subshell_rc.stdout),
            "AFTER:2\n",
            "dialect={dialect}"
        );
    }

    // `bash --posix` aborts rc=2; non-POSIX `bash` continues with `$?=2` and rc=0.
    let bash_posix = run_osh(&["bash", "--posix", "-c", r#"eval "("; echo AFTER"#]);
    assert_eq!(bash_posix.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&bash_posix.stdout), "");
    let bp_err = String::from_utf8_lossy(&bash_posix.stderr);
    assert!(!bp_err.is_empty());
    assert!(!bp_err.ends_with("\n\n"), "double newline: {bp_err:?}");
    assert!(!bp_err.contains("bash: bash:"), "double prefix: {bp_err:?}");

    let bash_non_posix = run_osh(&["bash", "-c", r#"eval "("; echo AFTER:$?"#]);
    assert_eq!(bash_non_posix.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&bash_non_posix.stdout), "AFTER:2\n");
    let b_err = String::from_utf8_lossy(&bash_non_posix.stderr);
    assert!(!b_err.ends_with("\n\n"), "double newline: {b_err:?}");
    assert!(!b_err.contains("bash: bash:"), "double prefix: {b_err:?}");

    // Zsh continues with `$?=1` and rc=0.
    let zsh_eval = run_osh(&["zsh", "-fc", r#"eval "("; echo AFTER:$?"#]);
    assert_eq!(zsh_eval.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&zsh_eval.stdout), "AFTER:1\n");

    // `source` of a file with a syntax error must remain distinct from `eval`.
    let tmp = TempDir::new("source-syntax");
    let bad = tmp.path.join("bad.sh");
    fs::write(&bad, "(\n").expect("write bad.sh");
    let bad_cmd = format!(". '{}'", bad.display());
    let src_out = run_osh(&["bash", "-c", &bad_cmd]);
    assert_eq!(
        src_out.status.code(),
        Some(2),
        "source syntax error should stay rc=2, stderr={}",
        String::from_utf8_lossy(&src_out.stderr)
    );
}

#[test]
fn command_suppresses_special_builtin_abort_and_whence_respects_disable_r() {
    let zsh_cmd = run_osh(&[
        "zsh",
        "-fc",
        "setopt POSIX_BUILTINS; command shift 99; echo AFTER:$?",
    ]);
    assert_eq!(
        zsh_cmd.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&zsh_cmd.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&zsh_cmd.stdout), "AFTER:1\n");

    for dialect in ["sh", "dash"] {
        let out = run_osh(&[dialect, "-c", "command shift 99; echo AFTER:$?"]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "dialect={dialect}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("AFTER:"),
            "dialect={dialect} stdout={stdout:?}"
        );
    }

    let whence = run_osh(&["zsh", "-fc", "whence -w if; disable -r if; whence -w if"]);
    let stdout = String::from_utf8_lossy(&whence.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "stdout={stdout:?}");
    assert_eq!(lines[0], "if: reserved");
    assert_ne!(
        lines[1], "if: reserved",
        "disabled resword must not report reserved"
    );
}

#[test]
fn bash_posix_set_invalid_option_aborts_with_status_2() {
    for cmd in ["set -o nosuchopt; echo AFTER", "set -Z; echo AFTER"] {
        let posix_out = run_osh(&["bash", "--posix", "-c", cmd]);
        assert_eq!(posix_out.status.code(), Some(2), "cmd={cmd}");
        assert_eq!(String::from_utf8_lossy(&posix_out.stdout), "", "cmd={cmd}");

        let dyn_posix = run_osh(&["bash", "-c", &format!("set -o posix; {cmd}")]);
        assert_eq!(dyn_posix.status.code(), Some(2), "dyn cmd={cmd}");
        assert_eq!(
            String::from_utf8_lossy(&dyn_posix.stdout),
            "",
            "dyn cmd={cmd}"
        );
    }

    for cmd in ["set -o nosuchopt; echo AFTER:$?", "set -Z; echo AFTER:$?"] {
        let non_posix = run_osh(&["bash", "-c", cmd]);
        assert_eq!(non_posix.status.code(), Some(0), "cmd={cmd}");
        assert_eq!(
            String::from_utf8_lossy(&non_posix.stdout),
            "AFTER:2\n",
            "cmd={cmd}"
        );
    }
}

#[test]
fn try_combine_fragments_propagates_cartesian_limit_error() {
    let out = run_osh(&[
        "zsh",
        "-fc",
        "setopt RC_EXPAND_PARAM; a=({1..1025}); echo $a$a",
    ]);
    assert!(
        !out.status.success(),
        "cartesian overflow must fail instead of returning empty success"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("brace expansion limit exceeded"),
        "expected limit error, got stderr={err:?}"
    );
}
