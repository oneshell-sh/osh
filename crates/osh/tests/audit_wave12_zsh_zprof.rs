#![forbid(unsafe_code)]

//! Wave 12 Zsh `zsh/zprof` function profiler integration tests:
//! 1. Lifecycle before/after `zmodload zsh/zprof` and `zmodload -u zsh/zprof`.
//! 2. Nested, recursive, and anonymous function profiling with exact call counts and edges.
//! 3. `zprof -c` reset, invalid options, and extra arguments.
//! 4. Feature toggling via `zmodload -F zsh/zprof -b:zprof` / `+b:zprof`.
//! 5. Calling `zprof -c` or `zmodload -u zsh/zprof` from inside a profiled function.
//! 6. Subshell isolation (inherits parent stats, does not mutate parent).

use std::process::{Command, Output};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_zsh(script: &str) -> Output {
    Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run osh zsh")
}

fn find_summary_row<'a>(stdout: &'a str, name: &str) -> Option<&'a str> {
    stdout
        .lines()
        .take_while(|l| !l.is_empty())
        .find(|l| l.trim_end().ends_with(&format!("  {name}")))
}

fn assert_no_nan(stdout: &str) {
    assert!(!stdout.contains("NaN"), "unexpected NaN in:\n{stdout}");
    assert!(!stdout.contains("nan"), "unexpected nan in:\n{stdout}");
}

#[test]
fn zprof_module_lifecycle_and_visibility() {
    let out = run_zsh(
        r#"
whence -w zprof; echo "before_whence=$?"
zmodload -e zsh/zprof; echo "before_loaded=$?"
echo "before_param=${builtins[zprof]}"
zmodload zsh/zprof
whence -w zprof; echo "after_whence=$?"
zmodload -e zsh/zprof; echo "after_loaded=$?"
echo "after_param=${builtins[zprof]}"
zmodload -u zsh/zprof
whence -w zprof; echo "unload_whence=$?"
zmodload -e zsh/zprof; echo "unload_loaded=$?"
echo "unload_param=${builtins[zprof]}"
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout,
        "\
zprof: none
before_whence=1
before_loaded=1
before_param=
zprof: builtin
after_whence=0
after_loaded=0
after_param=defined
zprof: none
unload_whence=1
unload_loaded=1
unload_param=
"
    );
}

#[test]
fn zprof_profiles_nested_recursive_and_anonymous_functions() {
    let out = run_zsh(
        r#"
zmodload zsh/zprof
inner() { local i=0; while (( i < 200 )); do (( i++ )); done; }
outer() { inner; inner; }
rec() { local n=$1; (( n > 0 )) && rec $(( n - 1 )); }
outer
rec 3
() { :; }
zprof
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_no_nan(&stdout);
    assert!(stdout.starts_with(
        "num  calls                time                       self            name\n\
-----------------------------------------------------------------------------------\n"
    ));

    let inner_row = find_summary_row(&stdout, "inner").expect("inner summary row");
    assert!(
        inner_row.contains(")     2 "),
        "expected 2 calls: {inner_row}"
    );
    let outer_row = find_summary_row(&stdout, "outer").expect("outer summary row");
    assert!(
        outer_row.contains(")     1 "),
        "expected 1 call: {outer_row}"
    );
    let rec_row = find_summary_row(&stdout, "rec").expect("rec summary row");
    assert!(rec_row.contains(")     4 "), "expected 4 calls: {rec_row}");
    assert!(
        stdout.lines().any(|l| l.contains("(anon)")),
        "expected anonymous function in report:\n{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("2/2") && l.contains("inner [")),
        "expected 2/2 outer->inner arc:\n{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("2/2") && l.contains("outer [")),
        "expected 2/2 caller row for inner:\n{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("3/4") && l.contains("rec [")),
        "expected 3/4 rec->rec arc:\n{stdout}"
    );
}

#[test]
fn zprof_clear_and_error_handling() {
    let out = run_zsh(
        r#"
zmodload zsh/zprof
f() { :; }
f
zprof -c
echo "after_clear:"
zprof
zprof -z; echo "bad_opt=$?"
zprof extra; echo "extra_arg=$?"
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stdout,
        "\
after_clear:
num  calls                time                       self            name
-----------------------------------------------------------------------------------
bad_opt=1
extra_arg=1
"
    );
    assert!(stderr.contains("bad option: -z"), "stderr: {stderr}");
    assert!(stderr.contains("too many arguments"), "stderr: {stderr}");
}

#[test]
fn zprof_feature_toggle_keeps_profiling_active() {
    let out = run_zsh(
        r#"
zmodload zsh/zprof
f() { echo ok; }
zmodload -F zsh/zprof -b:zprof
echo "disabled=${builtins[zprof]}"
f
zmodload -F zsh/zprof +b:zprof
echo "enabled=${builtins[zprof]}"
zprof
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_no_nan(&stdout);
    assert!(stdout.contains("disabled=\n"), "stdout: {stdout}");
    assert!(stdout.contains("ok\n"), "stdout: {stdout}");
    assert!(stdout.contains("enabled=defined\n"), "stdout: {stdout}");
    assert!(
        stdout
            .lines()
            .any(|l| l.contains(")     1 ") && l.ends_with("  f")),
        "expected call made while b:zprof disabled to be recorded:\n{stdout}"
    );
}

#[test]
fn zprof_unload_resets_and_in_function_ops_are_safe() {
    let out = run_zsh(
        r#"
zmodload zsh/zprof
a() { b; }
b() { :; }
a
zmodload -u zsh/zprof
zmodload zsh/zprof
echo "=== RELOADED ==="
zprof
clear_inside() { zprof -c; }
clear_inside
echo "=== AFTER CLEAR INSIDE ==="
zprof
unload_inside() { zmodload -u zsh/zprof; }
unload_inside
echo "after_unload_inside=$?"
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected = "\
=== RELOADED ===
num  calls                time                       self            name
-----------------------------------------------------------------------------------
=== AFTER CLEAR INSIDE ===
num  calls                time                       self            name
-----------------------------------------------------------------------------------
after_unload_inside=0
";
    assert_eq!(stdout, expected);
}

#[test]
fn zprof_subshell_inherits_without_mutating_parent() {
    let out = run_zsh(
        r#"
zmodload zsh/zprof
f() { :; }
f
echo "=== SUB ==="
( f; zprof )
echo "=== PARENT ==="
zprof
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_no_nan(&stdout);
    let (sub_part, parent_part) = stdout.split_once("=== PARENT ===").expect("split output");
    assert!(
        sub_part
            .lines()
            .any(|l| l.contains(")     2 ") && l.ends_with("  f")),
        "expected 2 calls in subshell:\n{sub_part}"
    );
    assert!(
        parent_part
            .lines()
            .any(|l| l.contains(")     1 ") && l.ends_with("  f")),
        "expected 1 call in parent:\n{parent_part}"
    );
}
