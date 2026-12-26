#![forbid(unsafe_code)]

//! `kill` and `trap`. Expected output was recorded from Zsh 5.9.2 and Bash 5.3.
//!
//! No process has the id 999999 in the namespace of the tests, so signals to it go nowhere.

use std::process::Command;

fn inherited_ignored_traps(args: &[&str]) -> Vec<String> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.args(args)
        .arg("trap")
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let output = cmd.output().expect("probe inherited traps");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with("trap -- '' "))
        .map(ToOwned::to_owned)
        .collect()
}

fn check(args: &[&str], cases: &[(&str, &str)]) {
    let inherited = inherited_ignored_traps(args);
    for (script, expected) in cases {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
        cmd.args(args)
            .arg(format!("{{ {script}\n}} 2>&1; echo $?"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin");
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", profile);
        }
        let output = cmd.output().expect("run osh");
        let text = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = text
            .lines()
            .map(|line| line.split_once(":kill:1: ").map_or(line, |(_, rest)| rest))
            .map(|line| line.split_once(": line 1: ").map_or(line, |(_, rest)| rest))
            .filter(|line| !inherited.iter().any(|ignored| ignored == line))
            .collect();
        assert_eq!(lines.join("\n"), *expected, "{script}");
    }
}

const COMMON: &[(&str, &str)] = &[
    ("sleep 5 & kill %1; wait $!", "143"),
    ("sleep 5 & kill %sl; wait $!", "143"),
    ("trap 'echo got' USR1; kill -USR1 $$", "got\n0"),
    #[cfg(target_os = "linux")]
    ("trap 'echo got' RTMIN+2; kill -RTMIN+2 $$", "got\n0"),
    #[cfg(target_os = "linux")]
    ("kill -l 2 TERM 130 34 64", "INT\n15\nINT\nRTMIN\nRTMAX\n0"),
    ("kill -s 0 $$", "0"),
];

#[test]
fn zsh() {
    check(&["zsh", "-fc"], COMMON);
    check(
        &["zsh", "-fc"],
        &[
            // An unknown signal must not turn into the default one.
            (
                "kill -NOSUCH 999999",
                "unknown signal: SIGNOSUCH\ntype kill -L for a list of signals\n1",
            ),
            (
                "kill 999999 999998",
                "kill 999999 failed: no such process\nkill 999998 failed: no such process\n2",
            ),
            ("kill -s", "-s: argument expected\n1"),
            ("kill -n xx 999999", "invalid signal number: xx\n1"),
            ("kill %", "no current job\n1"),
            ("kill 1x", "illegal pid: 1x\n1"),
            #[cfg(target_os = "linux")]
            ("kill -l 29", "POLL\n0"),
        ],
    );
}

#[test]
fn bash() {
    let args = ["bash", "-c"];
    check(&args, COMMON);
    check(
        &args,
        &[
            (
                "kill -NOSUCH 999999",
                "kill: NOSUCH: invalid signal specification\n1",
            ),
            ("kill 999999", "kill: (999999) - No such process\n1"),
            ("kill 1x", "kill: `1x': not a pid or valid job spec\n1"),
            #[cfg(target_os = "linux")]
            ("kill -l 29", "IO\n0"),
            (
                "trap 'echo a' TERM EXIT; trap; trap - EXIT",
                "trap -- 'echo a' EXIT\ntrap -- 'echo a' SIGTERM\n0",
            ),
            (
                "trap 'a b' USR1; trap -p USR1 USR2; trap -P USR1",
                "trap -- 'a b' SIGUSR1\na b\n0",
            ),
            (
                "trap x NOSUCH",
                "trap: NOSUCH: invalid signal specification\n1",
            ),
            (
                "trap 'echo err' ERR; f() { false; :; }; f; (false; :); x=$(false; :); false || :; false",
                "err\n1",
            ),
            (
                "set -E; trap 'echo err' ERR; f() { false; :; }; f; (false; :)",
                "err\nerr\n0",
            ),
            ("trap 'echo line $LINENO' ERR\n\nfalse\n:", "line 3\n0"),
        ],
    );
}
