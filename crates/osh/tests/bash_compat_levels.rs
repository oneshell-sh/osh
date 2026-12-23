#![forbid(unsafe_code)]

//! Wave 5 Bash compatibility-level (`compat31..44`, `BASH_COMPAT`) and `BASHOPTS` parity tests.

use std::process::{Command, Stdio};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};

fn run_shell(bin: &str, script: &str) -> (String, String, i32) {
    let mut cmd = Command::new(bin);
    if bin == OSH_BIN {
        cmd.args(["bash", "-c", script]);
    } else {
        cmd.args(["-c", script]);
    }
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("failed to run {bin}: {e}"));
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn compat_shopt_options_are_mutually_exclusive_and_sync_bash_compat() {
    let script = r#"
shopt -s compat42 compat43
echo "a=$(shopt -q compat42 && echo on || echo off):$(shopt -q compat43 && echo on || echo off):$BASH_COMPAT"
shopt -u compat42
echo "b=$(shopt -q compat42 && echo on || echo off):$(shopt -q compat43 && echo on || echo off):$BASH_COMPAT"
shopt -s compat31
echo "c=$(shopt -q compat43 && echo on || echo off):$(shopt -q compat31 && echo on || echo off):$BASH_COMPAT"
shopt -s compat32
echo "d=$(shopt -q compat31 && echo on || echo off):$(shopt -q compat32 && echo on || echo off):$BASH_COMPAT"
shopt -u compat32
echo "e=$(shopt -q compat32 && echo on || echo off):$BASH_COMPAT"
"#;
    let (bash_out, bash_err, bash_rc) = run_shell(BASH_BIN, script);
    let (osh_out, osh_err, osh_rc) = run_shell(OSH_BIN, script);
    assert_eq!(bash_rc, 0, "bash stderr: {bash_err}");
    assert_eq!(osh_rc, bash_rc, "osh stderr: {osh_err}");
    assert_eq!(osh_out, bash_out, "osh stderr: {osh_err}");
    assert_eq!(osh_err, "", "unexpected osh stderr");
}

#[test]
fn bash_compat_valid_values_match_gnu_bash() {
    let script = r#"
for v in 3.1 31 3.2 32 4.0 40 4.1 41 4.2 42 4.3 43 4.4 44 5.0 50 5.1 51 5.2 52 5.3 53 ""; do
  BASH_COMPAT=4.2
  BASH_COMPAT=$v
  rc=$?
  active=""
  for c in compat31 compat32 compat40 compat41 compat42 compat43 compat44; do
    if shopt -q "$c"; then
      active="${active:+$active,}$c"
    fi
  done
  echo "v=[$v] rc=$rc val=[$BASH_COMPAT] active=[$active]"
done
"#;
    let (bash_out, bash_err, bash_rc) = run_shell(BASH_BIN, script);
    let (osh_out, osh_err, osh_rc) = run_shell(OSH_BIN, script);
    assert_eq!(bash_rc, 0, "bash stderr: {bash_err}");
    assert_eq!(osh_rc, bash_rc, "osh stderr: {osh_err}");
    assert_eq!(osh_out, bash_out, "osh stderr: {osh_err}");
    assert_eq!(osh_err, "", "unexpected osh stderr");
}

fn norm_stderr(s: &str) -> Vec<&str> {
    s.lines()
        .map(|l| l.split_once(": ").map_or(l, |(_, rest)| rest))
        .collect()
}

#[test]
fn bash_compat_invalid_value_diags_and_clears_compat_bits() {
    let script = r#"
BASH_COMPAT=4.2
echo "before=$(shopt -q compat42 && echo on || echo off):$BASH_COMPAT"
BASH_COMPAT=bad
echo "bad_rc=$? c42=$(shopt -q compat42 && echo on || echo off) val=$BASH_COMPAT"
BASH_COMPAT=4.2
BASH_COMPAT=5.4
echo "54_rc=$? c42=$(shopt -q compat42 && echo on || echo off) val=$BASH_COMPAT"
BASH_COMPAT=4.2
BASH_COMPAT=3.0
echo "30_rc=$? c42=$(shopt -q compat42 && echo on || echo off) val=$BASH_COMPAT"
"#;
    let (bash_out, bash_err, bash_rc) = run_shell(BASH_BIN, script);
    let (osh_out, osh_err, osh_rc) = run_shell(OSH_BIN, script);
    assert_eq!(bash_rc, 0, "bash stderr: {bash_err}");
    assert_eq!(osh_rc, bash_rc, "osh stderr: {osh_err}");
    assert_eq!(osh_out, bash_out, "osh stderr: {osh_err}");
    assert_eq!(
        osh_out,
        "before=on:4.2\nbad_rc=0 c42=off val=bad\n54_rc=0 c42=off val=5.4\n30_rc=0 c42=off val=3.0\n"
    );
    assert_eq!(norm_stderr(&osh_err), norm_stderr(&bash_err));

    let ro_script = r#"
readonly BASH_COMPAT=4.2
shopt -s compat32
echo "ro_shopt_rc=$? val=$BASH_COMPAT c32=$(shopt -q compat32 && echo on || echo off) c42=$(shopt -q compat42 && echo on || echo off)"
"#;
    let (bash_ro_out, bash_ro_err, bash_ro_rc) = run_shell(BASH_BIN, ro_script);
    let (osh_ro_out, osh_ro_err, osh_ro_rc) = run_shell(OSH_BIN, ro_script);
    assert_eq!(osh_ro_rc, bash_ro_rc);
    assert_eq!(osh_ro_out, bash_ro_out, "osh stderr: {osh_ro_err}");
    assert!(
        bash_ro_err.contains("BASH_COMPAT: readonly variable"),
        "unexpected bash stderr: {bash_ro_err}"
    );
    assert!(
        osh_ro_err.contains("BASH_COMPAT: readonly variable"),
        "unexpected osh stderr: {osh_ro_err}"
    );
}

#[test]
fn bash_compat_declare_export_local_match_gnu_bash() {
    let script = r#"
declare BASH_COMPAT=4.2
echo "decl=$(shopt -q compat42 && echo on || echo off):$BASH_COMPAT"
export BASH_COMPAT=43
echo "exp43=$(shopt -q compat42 && echo on || echo off):$(shopt -q compat43 && echo on || echo off):$BASH_COMPAT"
export BASH_COMPAT=bad
echo "expbad_rc=$? c42=$(shopt -q compat42 && echo on || echo off) c43=$(shopt -q compat43 && echo on || echo off) val=$BASH_COMPAT"
BASH_COMPAT=4.2
f() {
  local BASH_COMPAT=3.2
  echo "local_in=$(shopt -q compat32 && echo on || echo off):$(shopt -q compat42 && echo on || echo off):$BASH_COMPAT"
}
f
echo "local_out=$(shopt -q compat32 && echo on || echo off):$(shopt -q compat42 && echo on || echo off):$BASH_COMPAT"
"#;
    let (bash_out, bash_err, bash_rc) = run_shell(BASH_BIN, script);
    let (osh_out, osh_err, osh_rc) = run_shell(OSH_BIN, script);
    assert_eq!(bash_rc, 0, "bash stderr: {bash_err}");
    assert_eq!(osh_rc, bash_rc, "osh stderr: {osh_err}");
    assert_eq!(osh_out, bash_out, "osh stderr: {osh_err}");
    assert_eq!(norm_stderr(&osh_err), norm_stderr(&bash_err));
}

#[test]
fn bashopts_syncs_live_and_preserves_readonly_and_export() {
    let script = r#"
has_opt() {
  case ":$1:" in
    *":$2:"*) echo yes ;;
    *) echo no ;;
  esac
}
export BASHOPTS
echo "init=$(has_opt "$BASHOPTS" extglob):$(has_opt "$(printenv BASHOPTS)" extglob)"
shopt -s extglob
echo "set=$(has_opt "$BASHOPTS" extglob):$(has_opt "$(printenv BASHOPTS)" extglob)"
declare -p BASHOPTS | grep -q '^declare -rx BASHOPTS=' && echo "ro_exp=ok" || echo "ro_exp=bad"
shopt -s compat42
echo "c42=$(has_opt "$BASHOPTS" compat42):$(has_opt "$(printenv BASHOPTS)" compat42)"
shopt -s compat32
echo "c32=$(has_opt "$BASHOPTS" compat42):$(has_opt "$BASHOPTS" compat32):$(has_opt "$(printenv BASHOPTS)" compat32)"
shopt -u extglob compat32
echo "unset=$(has_opt "$BASHOPTS" extglob):$(has_opt "$BASHOPTS" compat32):$(has_opt "$(printenv BASHOPTS)" extglob)"
"#;
    let (bash_out, bash_err, bash_rc) = run_shell(BASH_BIN, script);
    let (osh_out, osh_err, osh_rc) = run_shell(OSH_BIN, script);
    assert_eq!(bash_rc, 0, "bash stderr: {bash_err}");
    assert_eq!(osh_rc, bash_rc, "osh stderr: {osh_err}");
    assert_eq!(osh_out, bash_out, "osh stderr: {osh_err}");
    assert_eq!(osh_err, "", "unexpected osh stderr");
}
