#![forbid(unsafe_code)]

//! Differential regression tests for Bash `RETURN`, `ERR`, `DEBUG`, and `CHLD` traps,
//! `source` trap inheritance, and lazy `extdebug` `BASH_ARGV`/`BASH_ARGC` stacks.

use std::process::Command;

const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};
const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_pair(script: &str) -> ((String, String, i32), (String, String, i32)) {
    let run = |bin: &str, extra: &[&str]| {
        let out = Command::new(bin)
            .args(extra)
            .args(["-c", script])
            .output()
            .expect("spawn shell");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code().unwrap_or(-1),
        )
    };
    let bash = run(BASH_BIN, &["--norc", "--noprofile"]);
    let osh = run(OSH_BIN, &["bash"]);
    (bash, osh)
}

fn assert_bash_parity(label: &str, script: &str) {
    let (bash, osh) = run_pair(script);
    assert_eq!(
        osh, bash,
        "{label}: osh diverged from /usr/bin/bash\nosh={osh:?}\nbash={bash:?}"
    );
}

#[test]
fn return_trap_suppressed_while_debug_trap_runs() {
    assert_bash_parity(
        "debug_suppresses_return",
        r#"
shopt -s extdebug
print_debug_trap() { echo "debug lineno: $1 ${FUNCNAME[1]}"; return; }
print_return_trap() { echo "return lineno: $1 ${FUNCNAME[1]}"; return; }
set -o functrace
trap 'print_debug_trap $LINENO' DEBUG
trap 'print_return_trap $LINENO' RETURN
echo hello
g() { echo g; }
trap 'echo r; g' RETURN
trap 'echo d; g' DEBUG
g
"#,
    );
}

#[test]
fn err_trap_fires_inside_and_after_failing_function_without_recursion() {
    assert_bash_parity(
        "err_inside_and_after",
        r#"
set -E
f() { false; }
trap 'echo "err:${FUNCNAME[0]:-main}"; f' ERR
f
echo after
"#,
    );
}

#[test]
fn multiline_func_body_line_on_entry_debug() {
    assert_bash_parity(
        "multiline_func_lineno",
        r#"
shopt -s extdebug
trap 'echo "${FUNCNAME:-main}[$LINENO] debug"' DEBUG
func2()
{
    echo body
}
func2
trap - DEBUG
"#,
    );
}

#[test]
fn source_return_trap_and_functrace_inheritance() {
    let dir = std::env::temp_dir().join(format!("osh_bash_traps_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let sub = dir.join("sub.sh");
    std::fs::write(&sub, "echo in_sub\n").expect("write sub.sh");
    let sub_s = sub.to_string_lossy();
    let script = format!(
        r#"
shopt -s extdebug
print_debug_trap() {{ echo "debug lineno: $1 ${{FUNCNAME[1]}}"; return; }}
print_return_trap() {{ echo "return lineno: $1 ${{FUNCNAME[1]}}"; return; }}
set -T
trap 'print_debug_trap $LINENO' DEBUG
trap 'print_return_trap $LINENO' RETURN
source '{sub_s}'
set +T
source '{sub_s}'
set -T
source '{sub_s}'
"#
    );
    let result = std::panic::catch_unwind(|| assert_bash_parity("source_return_trap", &script));
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[test]
fn extdebug_bash_argv_and_bash_argc_ordering() {
    assert_bash_parity(
        "extdebug_argv_argc",
        r#"
shopt -s extdebug
f3() { echo "ARGV=(${BASH_ARGV[*]}) ARGC=(${BASH_ARGC[*]})"; }
f2() { f3 3 z; }
f1() { f2 2 y; }
f1 1 x
"#,
    );
    assert_bash_parity(
        "extdebug_argv_argc_initial_off",
        r#"
f() { echo "off:${BASH_ARGV+set}:${BASH_ARGC+set}"; }
f a b
"#,
    );
    assert_bash_parity(
        "extdebug_argv_argc_initial_on",
        r#"
shopt -s extdebug
echo "top:${BASH_ARGV+set}:${BASH_ARGC+set}"
"#,
    );
}

#[test]
fn sigchld_trap_counts_wait_and_foreground_children_without_double_fire() {
    let strip_job_notices = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| !(l.starts_with('[') && l.contains("] ")))
            .map(ToOwned::to_owned)
            .collect()
    };

    // Staggered completion guarantees both background jobs exit while the foreground
    // sleep is still running, exercising foreground-reap-background without double-fire.
    let concurrent_script = r#"
set -m
trap 'echo CHLD' SIGCHLD
{ echo before; :; echo after; } &
wait
sleep 0.05 &
sleep 0.15 &
sleep 0.25
wait
trap - SIGCHLD
echo done
"#;
    let out = Command::new(OSH_BIN)
        .args(["bash", "-c", concurrent_script])
        .output()
        .expect("spawn osh");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        strip_job_notices(&stdout),
        vec!["before", "after", "CHLD", "CHLD", "CHLD", "CHLD", "done"],
        "unexpected CHLD trap sequence: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Deterministic sequential parity check against GNU Bash (avoids simultaneous
    // sleep-completion SIGCHLD coalescing in upstream Bash under heavy CI load).
    let seq_script = r#"
set -m
trap 'echo CHLD' SIGCHLD
{ echo before; :; echo after; } &
wait
/bin/true &
wait
/bin/true
trap - SIGCHLD
echo done
"#;
    let (bash, osh) = run_pair(seq_script);
    assert_eq!(strip_job_notices(&osh.0), strip_job_notices(&bash.0));
    assert_eq!(osh.2, bash.2);
}
