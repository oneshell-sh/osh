#![cfg(unix)]
#![forbid(unsafe_code)]

//! Wave 2 Parser & Runtime DoS hardening regression tests:
//! - 5000 nested Zsh arithmetic parens return non-zero cleanly (no SIGABRT / stack overflow)
//! - 5000 nested `{ }` and `if ... fi` in Zsh and Bash return non-zero cleanly
//! - 300 nested `$(...)` in Zsh and Bash return non-zero cleanly
//! - 26x `{a,b}` Cartesian brace expansion fails cleanly under a memory cap

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_osh(dialect: &str, script: &str) -> Output {
    Command::new(OSH_BIN)
        .args([dialect, "-c", script])
        .env("OSH_NO_CACHE", "1")
        .output()
        .expect("run osh")
}

fn run_osh_memcap(dialect: &str, script: &str, limit_kb: u64) -> Output {
    #[cfg(target_os = "linux")]
    {
        let shell_cmd = format!("ulimit -v {limit_kb} && exec \"$0\" \"$@\"");
        Command::new("/bin/sh")
            .args(["-c", &shell_cmd, OSH_BIN, dialect, "-c", script])
            .env("OSH_NO_CACHE", "1")
            .output()
            .expect("run osh under ulimit -v")
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = limit_kb;
        run_osh(dialect, script)
    }
}

fn assert_clean_failure(out: &Output, label: &str) {
    assert_eq!(
        out.status.signal(),
        None,
        "{label}: killed by signal {:?}, stderr={}",
        out.status.signal(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "{label}: expected non-zero exit status, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn zsh_deeply_nested_arith_parens_fail_cleanly() {
    let n = 5000;
    let script = format!("echo $(({}1{}))", "(".repeat(n), ")".repeat(n));
    let out = run_osh("zsh", &script);
    assert_clean_failure(&out, "zsh 5000 nested arith parens");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("recursion"),
        "expected recursion error in stderr, got: {stderr:?}"
    );

    // Normal nesting well below MAX_ARITH_NESTING still works.
    let ok = run_osh(
        "zsh",
        &format!("echo $(({}1{}))", "(".repeat(32), ")".repeat(32)),
    );
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok.stdout), "1\n");
}

#[test]
fn zsh_and_bash_deeply_nested_braces_fail_cleanly() {
    let n = 5000;
    let script = format!("{}true{}", "{ ".repeat(n), "; }".repeat(n));
    for dialect in ["zsh", "bash"] {
        let out = run_osh(dialect, &script);
        assert_clean_failure(&out, &format!("{dialect} 5000 nested braces"));
        let stderr = String::from_utf8_lossy(&out.stderr);
        if dialect == "zsh" {
            assert!(
                stderr.contains("nesting"),
                "{dialect}: expected nesting error in stderr, got: {stderr:?}"
            );
        } else {
            assert!(
                stderr.contains("syntax error") || stderr.contains("nesting"),
                "{dialect}: expected syntax/nesting error in stderr, got: {stderr:?}"
            );
        }

        let ok = run_osh(
            dialect,
            &format!("{}echo ok{}", "{ ".repeat(32), "; }".repeat(32)),
        );
        assert!(
            ok.status.success(),
            "{dialect} normal braces failed: stderr={}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&ok.stdout), "ok\n");
    }
}

#[test]
fn zsh_and_bash_deeply_nested_if_fail_cleanly() {
    let n = 5000;
    let script = format!("{}true{}", "if true; then ".repeat(n), "; fi".repeat(n));
    for dialect in ["zsh", "bash"] {
        let out = run_osh(dialect, &script);
        assert_clean_failure(&out, &format!("{dialect} 5000 nested if"));
        let stderr = String::from_utf8_lossy(&out.stderr);
        if dialect == "zsh" {
            assert!(
                stderr.contains("nesting"),
                "{dialect}: expected nesting error in stderr, got: {stderr:?}"
            );
        } else {
            assert!(
                stderr.contains("syntax error") || stderr.contains("nesting"),
                "{dialect}: expected syntax/nesting error in stderr, got: {stderr:?}"
            );
        }

        let ok = run_osh(
            dialect,
            &format!(
                "{}echo ok{}",
                "if true; then ".repeat(32),
                "; fi".repeat(32)
            ),
        );
        assert!(
            ok.status.success(),
            "{dialect} normal if failed: stderr={}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&ok.stdout), "ok\n");
    }
}

#[test]
fn zsh_and_bash_deeply_nested_cmdsubst_fail_cleanly() {
    for dialect in ["zsh", "bash"] {
        // Depth 150 parses cleanly and hits runtime MAX_CMDSUBST_DEPTH = 128.
        let rt_script = format!("{}echo :{}", "$( ".repeat(150), " )".repeat(150));
        let rt_out = run_osh(dialect, &rt_script);
        assert_clean_failure(&rt_out, &format!("{dialect} 150 nested cmdsubst"));
        let rt_stderr = String::from_utf8_lossy(&rt_out.stderr);
        assert!(
            rt_stderr.contains("recursion"),
            "{dialect} 150: expected recursion error in stderr, got: {rt_stderr:?}"
        );

        // Depth 300 must never stack-overflow during parse or execution.
        let deep_script = format!("{}echo :{}", "$( ".repeat(300), " )".repeat(300));
        let deep_out = run_osh(dialect, &deep_script);
        assert_clean_failure(&deep_out, &format!("{dialect} 300 nested cmdsubst"));
        let deep_stderr = String::from_utf8_lossy(&deep_out.stderr);
        assert!(
            deep_stderr.contains("recursion")
                || deep_stderr.contains("nesting")
                || deep_stderr.contains("syntax error"),
            "{dialect} 300: expected clean depth error in stderr, got: {deep_stderr:?}"
        );

        // Sequential (non-nested) command substitutions must not trigger the cap.
        let seq = (0..150).map(|_| "$(echo x)").collect::<Vec<_>>().join("");
        let ok = run_osh(dialect, &format!("echo {seq}"));
        assert!(
            ok.status.success(),
            "{dialect} sequential cmdsubst failed: stderr={}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(ok.stdout.len(), 151);
    }
}

#[test]
fn cartesian_brace_expansion_26x_fails_cleanly_under_memcap() {
    let expr = "{a,b}".repeat(26);
    let script = format!("echo {expr}");
    for dialect in ["zsh", "bash"] {
        // 512 MiB virtual memory cap.
        let out = run_osh_memcap(dialect, &script, 524_288);
        assert_clean_failure(&out, &format!("{dialect} 26x {{a,b}}"));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("brace expansion"),
            "{dialect}: expected brace expansion error in stderr, got: {stderr:?}"
        );

        // Small Cartesian brace expansion still works normally.
        let ok = run_osh(dialect, "echo {a,b}{a,b}{a,b}{a,b}");
        assert!(
            ok.status.success(),
            "{dialect} 4x {{a,b}} failed: stderr={}",
            String::from_utf8_lossy(&ok.stderr)
        );
        let words: Vec<&str> = std::str::from_utf8(&ok.stdout)
            .expect("utf8 stdout")
            .split_whitespace()
            .collect();
        assert_eq!(words.len(), 16);
    }
}
