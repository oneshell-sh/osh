//! Regression tests for FD duplication (`<&N`, `>&N`, `<&p`, `>&p`) when all descriptors
//! `>= 10` up to `RLIMIT_NOFILE` are occupied while descriptors `3..=9` remain available.

#![cfg(unix)]

use std::process::Command;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

#[test]
fn bash_dup_redir_succeeds_when_high_fds_10_to_15_are_occupied_under_ulimit_n_16() {
    let script = "\
ulimit -n 16
exec 10>/dev/null 11>/dev/null 12>/dev/null 13>/dev/null 14>/dev/null 15>/dev/null
: <&0
rc1=$?
: >&1
rc2=$?
: 3<&0
rc3=$?
echo \"rc1=$rc1 rc2=$rc2 rc3=$rc3\"
";
    let out = Command::new(OSH_BIN)
        .args(["--dialect", "bash", "-f", "-c", script])
        .output()
        .expect("run osh");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "osh exited with {:?}: stdout={stdout:?} stderr={stderr:?}",
        out.status
    );
    assert_eq!(
        stdout, "rc1=0 rc2=0 rc3=0\n",
        "dup redirection should fall back below FD 10 when 10..15 are occupied: stderr={stderr:?}"
    );
    assert!(
        stderr.is_empty(),
        "unexpected stderr on valid dup redirection: {stderr:?}"
    );
}

#[test]
fn bash_coproc_read_succeeds_when_high_fds_10_to_15_are_occupied_under_ulimit_n_16() {
    let script = "\
ulimit -n 16
exec 10>/dev/null 11>/dev/null 12>/dev/null 13>/dev/null 14>/dev/null 15>/dev/null
coproc { echo hi; }
IFS= read -r r <&\"${COPROC[0]}\"
read_rc=$?
wait \"$COPROC_PID\"
wait_rc=$?
echo \"read_rc=$read_rc wait_rc=$wait_rc r=$r\"
";
    let out = Command::new(OSH_BIN)
        .args(["--dialect", "bash", "-f", "-c", script])
        .output()
        .expect("run osh");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "osh exited with {:?}: stdout={stdout:?} stderr={stderr:?}",
        out.status
    );
    assert_eq!(
        stdout, "read_rc=0 wait_rc=0 r=hi\n",
        "coproc read redirection should succeed when FDs 3..9 are free: stderr={stderr:?}"
    );
    assert!(
        stderr.is_empty(),
        "unexpected stderr on coproc read redirection: {stderr:?}"
    );
}
