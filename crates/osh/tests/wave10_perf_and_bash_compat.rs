#![forbid(unsafe_code)]

//! Wave 10 regression tests for Bash `more-exp`, `procsub`, `trap`, CLI `-o posix`,
//! and fast arithmetic assignment/formatting invariants.

use std::os::unix::fs::PermissionsExt;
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
fn bash_more_exp_special_param_length_and_unset_bang() {
    let script = r#"
set --
echo "bang=${!-posparams}"
echo "argc_def=${#:-foo}"
echo "argc_dash=${#-posparams}"
for e in '${#:}' '${#/}' '${#%}' '${#=}' '${#+}'; do
  eval "echo $e" 2>&1 || true
done
echo "slice=$(eval 'echo ${#:%}' 2>&1)"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("bang=posparams\n"), "stdout={stdout:?}");
    assert!(stdout.contains("argc_def=0\n"), "stdout={stdout:?}");
    assert!(stdout.contains("argc_dash=0\n"), "stdout={stdout:?}");
    for tok in ["${#:}", "${#/}", "${#%}", "${#=}", "${#+}"] {
        assert!(
            stdout.contains(&format!("{tok}: bad substitution")),
            "missing {tok} error in stdout={stdout:?}"
        );
    }
    assert!(
        stdout.contains("#: %: arithmetic syntax error"),
        "stdout={stdout:?}"
    );
}

#[test]
fn bash_procsub_ulimit_n_and_wait_last_bg_pid() {
    let script = r#"
(
  ulimit -n 256
  echo "nofile=$(ulimit -n)"
)
cat <(exit 123) >/dev/null
wait "$!"
echo "wait=$?"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "nofile=256\nwait=123\n"
    );
}

#[test]
fn bash_trap_inherits_sig_ign_into_shebangless_script() {
    let dir = std::env::temp_dir().join(format!("osh-wave10-trap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let sub = dir.join("sub_trap");
    std::fs::write(&sub, b"trap 'echo USR2' USR2\ntrap -p USR2\n").expect("write");
    let mut perms = std::fs::metadata(&sub).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&sub, perms).expect("chmod");

    let script = format!("trap '' USR2\n'{}'\ntrap - USR2\n", sub.display());
    let out = run_osh(&["--dialect=bash", "-c", &script]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "trap -- '' SIGUSR2\n");
}

#[test]
fn bash_cli_dash_o_posix_and_fast_arith_assign_semantics() {
    let posix_out = run_osh(&[
        "--dialect=bash",
        "-o",
        "posix",
        "-c",
        "set -o | grep '^posix[[:space:]]'",
    ]);
    assert!(
        posix_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&posix_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&posix_out.stdout),
        "posix          \ton\n"
    );

    let bad_out = run_osh(&["--dialect=bash", "-o", "no_such_opt", "-c", ":"]);
    assert_eq!(bad_out.status.code(), Some(2));

    let arith_script = r#"
c=0
for i in 1 2 3 4 5; do
  c=$((c+1))
done
echo "c=$c"
neg=0
neg=$((c - 12))
echo "neg=$neg"
oct=010
oct=$((oct + 1))
echo "oct=$oct"
side=10
side=$(((side=3) + 4))
echo "side=$side"
"#;
    let out = run_osh(&["--dialect=bash", "-c", arith_script]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "c=5\nneg=-7\noct=9\nside=7\n"
    );
}
