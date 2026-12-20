#![forbid(unsafe_code)]

//! Wave 4 integration tests covering direct-exec background jobs, `job_control` `fg`/`bg`
//! enforcement, Bash `wait -n`/`-p`/`-f`, and `TempEnv` `keep_pushed` xtrace safety.

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn run_osh(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_osh"))
        .env("OSH_NO_CACHE", "1")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute osh")
}

#[test]
fn bg_simple_cmd_exec_replaces_so_kill_reaps_immediately() {
    let start = Instant::now();
    let out = run_osh(&[
        "--dialect=bash",
        "-c",
        "set -m\nsleep 60 &\npid=$!\nkill -9 \"$pid\" 2>/dev/null\nwait \"$pid\" 2>/dev/null\necho killed",
    ]);
    let elapsed = start.elapsed();
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.ends_with("killed\n"), "stdout={stdout:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "kill -9 on bg sleep took {elapsed:?} (orphaned grandchild?)"
    );
}

#[test]
fn bash_fg_and_bg_reject_jobs_started_without_job_control() {
    let out = run_osh(&[
        "--dialect=bash",
        "-c",
        "set +o monitor\nsleep 30 &\npid=$!\nset -m\nfg %1\necho fg_rc=$?\nkill -9 \"$pid\" 2>/dev/null\nwait \"$pid\" 2>/dev/null || true",
    ]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("fg_rc=1\n"), "stdout={stdout:?}");
    assert!(
        stderr.contains("started without job control"),
        "stderr={stderr:?}"
    );
}

#[test]
fn bash_wait_n_p_and_f_behave_like_bash() {
    let script = r#"
set -m
( sleep 0.25; exit 12 ) &
fast=$!
( sleep 5; exit 0 ) &
slow=$!
wait -p wvar -n "$slow" "$fast"
rc=$?
echo "n_rc=$rc match=$([ "$wvar" = "$fast" ] && echo yes || echo no)"
kill -9 "$slow" 2>/dev/null
wait "$slow" 2>/dev/null || true

wait -p invalid-varname
echo "bad_var_rc=$?"
readonly WV=1
wait -p WV
echo "ro_var_rc=$?"

sleep 0.6 &
c1=$!
( sleep 0.1; kill -STOP "$c1"; sleep 0.15; kill -CONT "$c1" ) &
c2=$!
wait -f "$c1"
echo "f_rc=$?"
wait "$c2"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("n_rc=12 match=yes\n"), "stdout={stdout:?}");
    assert!(stdout.contains("bad_var_rc=2\n"), "stdout={stdout:?}");
    assert!(stdout.contains("ro_var_rc=1\n"), "stdout={stdout:?}");
    assert!(stdout.contains("f_rc=0\n"), "stdout={stdout:?}");
}

#[test]
fn prefix_ps4_does_not_leak_into_its_own_xtrace_line() {
    let out = run_osh(&["--dialect=bash", "-c", "set -x; PS4='>> ' echo hi"]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("+ PS4='>> '"), "stderr={stderr:?}");
    assert!(stderr.contains("+ echo hi"), "stderr={stderr:?}");
    assert!(
        !stderr.lines().any(|l| l.starts_with(">> ")),
        "stderr={stderr:?}"
    );
}

#[test]
fn bg_function_keeps_term_trap_without_direct_exec_leak() {
    let out = run_osh(&[
        "-c",
        "fn2() { trap 'print TERM2; return 1' TERM; sleep 2; }; fn2 & sleep 0.2; kill -TERM $!; wait",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("TERM2"),
        "expected TERM2 trap output; status={} stdout={stdout:?} stderr={stderr:?}",
        out.status
    );
}
