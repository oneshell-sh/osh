#![forbid(unsafe_code)]

//! Subscripts far beyond memory: an error in dense Zsh arrays, an ordinary element in sparse Bash
//! arrays. Neither may abort the shell by allocating the gap.

use std::process::{Command, Output};

fn osh(dialect: &str, script: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_osh"))
        .args(["--dialect", dialect, "-c", script])
        .output()
        .expect("run osh")
}

#[test]
fn zsh_reports_huge_subscripts() {
    for script in [
        "a[99999999999999999]=1",
        "a=(1 2); a[99999999999999999]+=z",
        "a=(1 2); (( a[99999999999999999] = 1 ))",
        "a=([99999999999999999]=x)",
        "a=(1 2); : ${a[99999999999999999]::=x}",
        "a=(1 2); a[99999999999999999]=()",
        "printf -v 'a[99999999999999999]' x",
    ] {
        let out = osh("zsh", script);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{script}: {stderr}");
        assert!(
            stderr.contains("array subscript too large: 99999999999999999"),
            "{script}: {stderr}"
        );
    }
}

#[test]
fn bash_arrays_are_sparse_however_they_are_created() {
    for (script, expected) in [
        (
            "a[99999999999999]=y; echo ${#a[@]} ${!a[@]}",
            "1 99999999999999",
        ),
        ("(( a[99999999999999]++ )); echo ${a[99999999999999]}", "1"),
        ("a=([99999999999999]=x); echo ${!a[@]}", "99999999999999"),
        (
            "mapfile -t a <<< x; a[5]=y; echo ${#a[@]} ${!a[@]}",
            "2 0 5",
        ),
        (
            "read -a a <<< 'p q'; a[5]=y; echo ${#a[@]} ${!a[@]}",
            "3 0 1 5",
        ),
        ("mapfile -O 99999999999999 -t a <<< x; echo ${#a[@]}", "1"),
    ] {
        let out = osh("bash", script);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected,
            "{script}"
        );
    }
}
