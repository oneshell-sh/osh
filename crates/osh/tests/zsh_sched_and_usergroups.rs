//! Wave 9 Zsh `zsh/sched` module and `zsh/parameter` `$usergroups` integration tests.

use std::process::Command;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run_zsh(script: &str) -> std::process::Output {
    Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run osh zsh -fc")
}

#[test]
fn zsh_sched_lifecycle_listing_flags_and_errors() {
    let out = run_zsh(
        r#"
print -r -- "bi=${builtins[sched]:-UNSET}"
sched +01:00 echo hi
print -r -- "loaded=$(zmodload -e zsh/sched; echo $?)"
print -r -- "has1=${+zsh_scheduled_events[1]}"
print -r -- "ev1=${zsh_scheduled_events[1]}"
sched
sched -o +00:05 true
print -r -- "ev2=${zsh_scheduled_events[1]}"
sched -1
sched -1
print -r -- "after=${#zsh_scheduled_events}"
sched -99
print -r -- "oob_rc=$?"
sched badtime echo nope
print -r -- "bad_rc=$?"
"#,
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "bi=defined");
    assert_eq!(lines[1], "loaded=0");
    assert_eq!(lines[2], "has1=1");
    assert!(lines[3].ends_with("::echo hi"), "ev1={}", lines[3]);
    assert!(
        lines[4].starts_with("  1 ") && lines[4].ends_with(" echo hi"),
        "list={}",
        lines[4]
    );
    assert!(lines[5].ends_with(":-o:true"), "ev2={}", lines[5]);
    assert_eq!(lines[6], "after=0");
    assert_eq!(lines[7], "oob_rc=1");
    assert_eq!(lines[8], "bad_rc=1");
}

#[test]
fn zsh_parameter_usergroups_resolves_real_unix_groups() {
    let zsh = Command::new("/usr/bin/zsh")
        .args([
            "-fc",
            "zmodload zsh/parameter; print -rl -- ${(k)usergroups}",
        ])
        .output();
    let out = run_zsh(
        r#"
zmodload zsh/parameter
print -r -- "set=${+usergroups}"
print -r -- "cnt=${#usergroups}"
"#,
    );
    assert!(out.status.success(), "{:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "set=1");
    let cnt: usize = lines[1]
        .strip_prefix("cnt=")
        .expect("cnt prefix")
        .parse()
        .expect("cnt int");
    if let Ok(zout) = zsh
        && zout.status.success()
        && !zout.stdout.is_empty()
    {
        assert!(cnt > 0, "expected non-empty usergroups on unix host");
    }
}
