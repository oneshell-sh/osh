#![forbid(unsafe_code)]

//! Wave 5 regression tests for universal word fast path, `read_scratch` reuse, and Bash 5.3
//! conformance fixes (`posix2`, `ifs`, `set-e`).

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run_osh(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_osh"))
        .env("OSH_NO_CACHE", "1")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute osh")
}

fn run_osh_with_stdin(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_osh"))
        .env("OSH_NO_CACHE", "1")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn osh");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(input)
        .expect("failed to write stdin");
    child.wait_with_output().expect("failed to wait on osh")
}

#[test]
fn universal_word_fast_path_preserves_posix_and_bash_semantics() {
    let script = r#"
printf '%s\n' "~[foo]"
printf '%s\n' "'"
printf '%s\n' "$((10 + 12))"
IFS=2
set -- $((10 + 12))
printf '%s|%s\n' "$1" "$2"
printf '%s\n' '*.rs'
"#;
    for dialect in ["--dialect=posix", "--dialect=bash"] {
        let out = run_osh(&[dialect, "-c", script]);
        assert!(
            out.status.success(),
            "dialect={dialect} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "~[foo]\n'\n22\n|\n*.rs\n",
            "dialect={dialect}"
        );
    }
}

#[test]
fn read_scratch_handles_short_medium_empty_and_huge_lines() {
    let huge = "x".repeat(72 * 1024);
    let medium = "medium_payload_longer_than_22_bytes";
    let input = format!("short\n{medium}\n\n{huge}\ntail\n");
    let script = r#"
while IFS= read -r line; do
    printf '%s\n' "${#line}"
done
"#;
    for args in [
        vec!["-c", script],
        vec!["--dialect=posix", "-c", script],
        vec!["--dialect=bash", "-c", script],
    ] {
        let out = run_osh_with_stdin(&args, input.as_bytes());
        assert!(
            out.status.success(),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("5\n{}\n0\n{}\n4\n", medium.len(), huge.len()),
            "args={args:?}"
        );
    }
}

#[test]
fn bash_single_apostrophe_quotes_with_backslash() {
    let out = run_osh(&[
        "--dialect=bash",
        "-c",
        r#"SQUOTE="'"; printf "q=%s\n" "${SQUOTE@Q}"; set | grep '^SQUOTE='"#,
    ]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "q=\\'\nSQUOTE=\\'\n");
}

#[test]
fn bash_posix_mode_persists_prefix_assign_on_special_builtin() {
    let out = run_osh(&[
        "--dialect=bash",
        "-c",
        "set -o posix; x=a:b:c:d:e; IFS=: export x; echo $x",
    ]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "a b c d e\n");
}

#[test]
fn bash_cmd_subst_errexit_respects_posix_and_inherit_errexit() {
    let non_posix = run_osh(&[
        "--dialect=bash",
        "-c",
        "set -e; z=$(false; echo non-posix ok); echo \"$z\"",
    ]);
    assert!(non_posix.status.success());
    assert_eq!(String::from_utf8_lossy(&non_posix.stdout), "non-posix ok\n");

    let posix = run_osh(&[
        "--dialect=bash",
        "-c",
        "set -o posix; set -e; z=$(false; echo posix foo); echo \"$z\"",
    ]);
    assert_eq!(posix.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&posix.stdout), "");

    let inherit = run_osh(&[
        "--dialect=bash",
        "-c",
        "shopt -s inherit_errexit; set -e; z=$(false; echo inherit foo); echo \"$z\"",
    ]);
    assert_eq!(inherit.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&inherit.stdout), "");
}
