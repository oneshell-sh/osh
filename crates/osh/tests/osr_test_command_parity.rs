#![forbid(unsafe_code)]

//! Tier-2 parity for `[ ... ]` and `test`: native code must match the Tier-1 interpreter
//! (`--no-jit`) and the expected Zsh 5.9 / Bash 5.3 output for empty, split, and non-integer
//! operands.

use std::process::Command;

use osh::ShellSession;
use osh_core::DialectId;
use osh_sys::MockWorld;

fn check(dialect: &str, cases: &[(&str, &str)]) {
    let run = |script: &str, jit: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
        if !jit {
            cmd.arg("--no-jit");
        }
        let out = cmd
            .args(["--dialect", dialect, "-c", script])
            .output()
            .expect("run osh");
        (
            String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let mut failures = Vec::new();
    for &(script, expected) in cases {
        let (jit, tier1) = (run(script, true), run(script, false));
        if jit != tier1 || jit.0 != expected {
            failures.push(format!(
                "{script}\n  jit={jit:?}\n  tier1={tier1:?}\n  expected={expected:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn zsh_tests_match_tier1() {
    check(
        "zsh",
        &[
            (
                "s=0; i=0; while [ $i -lt 60 ]; do (( s += i )); i=$((i+1)); done; echo $s",
                "1770",
            ),
            (
                "s=0; i=0; while test $i -lt 60; do s=$((s+i)); i=$((i+1)); done; echo $s",
                "1770",
            ),
            (
                r#"x=a; i=0; while [ $i -lt 60 ]; do if [ "$x" = a ]; then x=b; else x=a; fi; i=$((i+1)); done; echo $x"#,
                "a",
            ),
            (
                r#"x=; i=0; n=0; while [ $i -lt 60 ]; do [ -z "$x" ] && n=$((n+1)); [ ! $i -gt 9 ] || n=$((n+100)); i=$((i+1)); done; echo "$n""#,
                "5060",
            ),
            (
                "x=007; i=0; n=0; while [ $i -lt 60 ]; do [ $x -lt 8 ] && n=$((n+1)); i=$((i+1)); done; echo \"$n\"",
                "60",
            ),
            (
                "x=; i=0; n=0; while [ $i -lt 60 ]; do [ $x = a ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "120",
            ),
            (
                "x='a b'; i=0; n=0; while [ $i -lt 60 ]; do [ $x = a ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "60",
            ),
            (
                "x='*'; i=0; n=0; while [ $i -lt 60 ]; do [ $x = '*' ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "0",
            ),
            (
                r#"x=ab; i=0; n=0; while [ $i -lt 60 ]; do [ "$x" = 'a*' ]; n=$((n+$?)); i=$((i+1)); done; echo "$n""#,
                "60",
            ),
            (
                "x=1.5; i=0; n=0; while [ $i -lt 60 ]; do [ $x -gt 1 ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "120",
            ),
            (
                r#"f() { [ $1 -gt 5 ] && return 3; [ "$1" = 2 ]; }; n=0; i=0; while [ $i -lt 60 ]; do f $i; n=$((n+$?)); i=$((i+1)); done; echo "$n""#,
                "167",
            ),
            (
                r#"f() { test $1 -gt 5 && return 3; [ "$1" = 2 ]; }; n=0; IFS=1; i=0; while [ $i -lt 60 ]; do f $i; n=$((n+$?)); i=$((i+1)); done; echo "$n""#,
                "167",
            ),
            (
                "n=0; IFS=3; i=0; while [ $i -lt 60 ]; do [ $i -lt 40 ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "20",
            ),
            (
                "n=0; i=0; while [ $i -lt 60 ]; do [ $((i%3)) -eq 0 -o $i -gt 50 ] && n=$((n+1)); i=$((i+1)); done; echo \"$n\"",
                "26",
            ),
            (
                "n=0; x=5; i=0; while [ $i -lt 60 ]; do [ -n $x ] && n=$((n+1)); [ $i -eq 45 ] && x=; i=$((i+1)); done; echo \"$n\"",
                "60",
            ),
            (
                "n=0; x=5; i=0; while [ $i -lt 60 ]; do [ $x -eq 5 ] && n=$((n+1)); [ $i -eq 45 ] && x=q; i=$((i+1)); done; echo \"$n\"",
                "46",
            ),
            (
                "a=({60..1}); n=0; i=0; for (( i=1; i<59; i++ )); do [ ${a[i]} -gt ${a[i+1]} ] && n=$((n+1)); done; echo \"$n\"",
                "58",
            ),
            (
                "a=({60..1}); n=0; i=0; for (( i=1; i<59; i++ )); do [[ ${a[i]} -gt ${a[i+1]} ]] && n=$((n+1)); done; echo \"$n\"",
                "58",
            ),
            (
                "a=(3 1 '' 4 010 x 2); n=0; i=0; for (( i=0; i<60; i++ )); do [ ${a[i%7]} -gt 2 ]; n=$((n*3%1000+$?)); done; echo \"$n\"",
                "459",
            ),
            (
                "a=(3 1 '' 4 010 2); n=0; i=0; for (( i=1; i<60; i++ )); do [[ ${a[i%6]} -gt 2 ]]; n=$((n*3%1000+$?)); done; echo \"$n\"",
                "283",
            ),
            (
                "n=0; i=0; while [ $i -lt 60 ]; do [ 010 -eq 10 ] && n=$((n+1)); i=$((i+1)); done; echo \"$n\"",
                "60",
            ),
        ],
    );
}

#[test]
fn bash_tests_match_tier1() {
    check(
        "bash",
        &[
            (
                "s=0; i=0; while [ $i -lt 60 ]; do (( s += i )); i=$((i+1)); done; echo $s",
                "1770",
            ),
            (
                "s=0; i=0; while test $i -lt 60; do s=$((s+i)); i=$((i+1)); done; echo $s",
                "1770",
            ),
            (
                r#"x=a; i=0; while [ $i -lt 60 ]; do if [ "$x" = a ]; then x=b; else x=a; fi; i=$((i+1)); done; echo $x"#,
                "a",
            ),
            (
                r#"x=; i=0; n=0; while [ $i -lt 60 ]; do [ -z "$x" ] && n=$((n+1)); [ ! $i -gt 9 ] || n=$((n+100)); i=$((i+1)); done; echo "$n""#,
                "5060",
            ),
            (
                "x=007; i=0; n=0; while [ $i -lt 60 ]; do [ $x -lt 8 ] && n=$((n+1)); i=$((i+1)); done; echo \"$n\"",
                "60",
            ),
            (
                "x=; i=0; n=0; while [ $i -lt 60 ]; do [ $x = a ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "120",
            ),
            (
                "x='a b'; i=0; n=0; while [ $i -lt 60 ]; do [ $x = a ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "120",
            ),
            (
                "x='*'; i=0; n=0; while [ $i -lt 60 ]; do [ $x = '*' ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "120",
            ),
            (
                r#"x=ab; i=0; n=0; while [ $i -lt 60 ]; do [ "$x" = 'a*' ]; n=$((n+$?)); i=$((i+1)); done; echo "$n""#,
                "60",
            ),
            (
                "x=1.5; i=0; n=0; while [ $i -lt 60 ]; do [ $x -gt 1 ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "120",
            ),
            (
                r#"f() { [ $1 -gt 5 ] && return 3; [ "$1" = 2 ]; }; n=0; i=0; while [ $i -lt 60 ]; do f $i; n=$((n+$?)); i=$((i+1)); done; echo "$n""#,
                "167",
            ),
            (
                r#"f() { test $1 -gt 5 && return 3; [ "$1" = 2 ]; }; n=0; IFS=1; i=0; while [ $i -lt 60 ]; do f $i; n=$((n+$?)); i=$((i+1)); done; echo "$n""#,
                "1",
            ),
            (
                "n=0; IFS=3; i=0; while [ $i -lt 60 ]; do [ $i -lt 40 ]; n=$((n+$?)); i=$((i+1)); done; echo \"$n\"",
                "0",
            ),
            (
                "n=0; i=0; while [ $i -lt 60 ]; do [ $((i%3)) -eq 0 -o $i -gt 50 ] && n=$((n+1)); i=$((i+1)); done; echo \"$n\"",
                "26",
            ),
            (
                "n=0; x=5; i=0; while [ $i -lt 60 ]; do [ -n $x ] && n=$((n+1)); [ $i -eq 45 ] && x=; i=$((i+1)); done; echo \"$n\"",
                "60",
            ),
            (
                "n=0; x=5; i=0; while [ $i -lt 60 ]; do [ $x -eq 5 ] && n=$((n+1)); [ $i -eq 45 ] && x=q; i=$((i+1)); done; echo \"$n\"",
                "46",
            ),
            (
                "a=({60..1}); n=0; i=0; for (( i=1; i<59; i++ )); do [ ${a[i]} -gt ${a[i+1]} ] && n=$((n+1)); done; echo \"$n\"",
                "58",
            ),
            (
                "a=({60..1}); n=0; i=0; for (( i=1; i<59; i++ )); do [[ ${a[i]} -gt ${a[i+1]} ]] && n=$((n+1)); done; echo \"$n\"",
                "58",
            ),
            (
                "a=(3 1 '' 4 010 x 2); n=0; i=0; for (( i=0; i<60; i++ )); do [ ${a[i%7]} -gt 2 ]; n=$((n*3%1000+$?)); done; echo \"$n\"",
                "55",
            ),
            (
                "a=(3 1 '' 4 010 2); n=0; i=0; for (( i=1; i<60; i++ )); do [[ ${a[i%6]} -gt 2 ]]; n=$((n*3%1000+$?)); done; echo \"$n\"",
                "850",
            ),
            (
                "n=0; i=0; while [ $i -lt 60 ]; do [ 010 -eq 10 ] && n=$((n+1)); i=$((i+1)); done; echo \"$n\"",
                "60",
            ),
        ],
    );
}

#[test]
fn test_operands_are_decimal_and_follow_the_dialect() {
    let status = |dialect, expr: &str| {
        Command::new(env!("CARGO_BIN_EXE_osh"))
            .args(["--dialect", dialect, "-c", &format!("[ {expr} ]")])
            .status()
            .expect("run osh")
            .code()
    };
    for (expr, zsh, bash) in [
        ("010 -eq 10", 0, 0),
        ("0x10 -eq 16", 2, 2),
        ("2#101 -eq 5", 2, 2),
        ("'' -eq 0", 0, 2),
        ("'7 ' -eq 7", 2, 0),
        ("1 -eq 2 -a x -eq 1", 1, 2),
        ("1 -eq 1 -o x -eq 1", 0, 2),
        // File primaries agree with `[[ ... ]]`.
        ("/etc -ef /etc/../etc", 0, 0),
        ("/etc -nt /etc", 1, 1),
        ("/ -nt /nonexistent", 1, 0),
        ("/nonexistent -ot /", 1, 0),
        ("-t 99", 1, 1),
    ] {
        assert_eq!(status("zsh", expr), Some(zsh), "zsh: {expr}");
        assert_eq!(status("bash", expr), Some(bash), "bash: {expr}");
    }
}

#[test]
fn test_commands_run_natively() {
    for dialect in [DialectId::Zsh, DialectId::Bash] {
        for script in [
            "while [ $i -lt 99 ]; do i=$((i+1)); done",
            "while test \"$i\" -ne 99; do (( i++ )); done",
            "while (( i < 99 )); do [ \"$x\" = a ] && n=$i; (( i++ )); done",
            "while (( i < 99 )); do [ ${a[1]} -gt $i ] || n=$i; (( i++ )); done",
        ] {
            let mut sess = ShellSession::new_fast(MockWorld::new(), dialect, false);
            sess.eval_source(format!("i=0; n=0; x=a; a=(5 6); {script}").as_bytes());
            assert_eq!(sess.osr_compiled_count(), 1, "{dialect:?}: {script}");
        }
    }
}
