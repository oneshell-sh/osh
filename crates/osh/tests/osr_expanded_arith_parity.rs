#![forbid(unsafe_code)]

//! Tier-2 parity for arithmetic that contains expansions, such as Bash `$(( $i + 1 ))` and
//! `${a[i]}`: the shell expands the text before parsing it, so native code must match the Tier-1
//! interpreter (`--no-jit`) and the expected Zsh 5.9 / Bash 5.3 output for any variable content.

use std::process::Command;

use osh::ShellSession;
use osh_core::DialectId;
use osh_sys::MockWorld;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn run(args: &[&str], script: &str) -> (i32, String) {
    let out = Command::new(OSH_BIN)
        .args(args)
        .arg(script)
        .output()
        .expect("run osh");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// Runs `setup; <60 iterations of body>; echo tail` with and without the JIT.
fn assert_loops(dialect: &[&str], cases: &[(&str, &str, &str, &str)]) {
    let mut failures = Vec::new();
    for &(setup, body, tail, expected) in cases {
        let script = format!(
            "{setup}\ni=0; while (( i < 60 )); do {body}; (( i++ )); done; echo \"{tail}\""
        );
        let jit = run(&[dialect, &["-c"]].concat(), &script);
        let tier1 = run(&[&["--no-jit"], dialect, &["-c"]].concat(), &script);
        if jit != tier1 || jit != (0, format!("{expected}\n")) {
            failures.push(format!(
                "{script}\n  jit={jit:?}\n  tier1={tier1:?}\n  expected={expected:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "expanded arithmetic parity failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn zsh_element_expansions_match_tier1() {
    assert_loops(
        &["-f"],
        &[
            ("a=({1..60}); s=0", "(( s += ${a[i+1]} ))", "$s", "1830"),
            (
                "a=({1..60}); s=0; j=1",
                "(( s += ${a[$j]} * 2 )); (( j++ ))",
                "$s",
                "3660",
            ),
            ("a=(3 1 2); k=1", "(( k = ${a[k]} ))", "$k", "1"),
            (
                "a=(007 '' 3)",
                "(( s += ${a[i%3+1]} ))",
                "$s $a",
                "200 007  3",
            ),
            ("a=(1 2 1.5); s=0", "(( s += ${a[i/25+1]} ))", "$s", "90."),
        ],
    );
}

#[test]
fn bash_expansions_match_tier1() {
    assert_loops(
        &["--dialect=bash"],
        &[
            ("s=0", "(( s += $i ))", "$s", "1770"),
            ("", "x=$(( $i + 1 )); y=$(( $x * $i ))", "$x $y", "60 3540"),
            ("x=-5", "y=$(( i - $x )); z=$(( -$i ))", "$y $z", "64 -59"),
            ("j=0", "r=$(( j++ + $j ))", "$r $j", "118 60"),
            ("x=2; r=0", "(( r = x * $x + (x = 3) ))", "$r $x", "12 3"),
            ("x=1+2", "y=$(( $x * 2 ))", "$y", "5"),
            ("x=", "y=$(( $x + 2 ))", "$y", "2"),
            ("x=010", "y=$(( $x + 2 ))", "$y", "10"),
            ("k=3", "(( k = $k * 2 ))", "$k", "3458764513820540928"),
            ("a=({1..60}); s=0", "(( s += ${a[i]} ))", "$s", "1830"),
            (
                "a=({1..60}); s=0; j=0",
                "(( s += ${a[$j]} + ${a[j]} )); (( j++ ))",
                "$s",
                "3660",
            ),
            ("a=(1+2 4); s=0", "(( s += ${a[i%2]} * 2 ))", "$s", "390"),
            ("a=(1 2); s=0", "(( s += ${a[i%3]} + 1 ))", "$s", "120"),
            ("s=0", "[[ $i -lt 50 ]] && s=$(( $s + 2 ))", "$s", "100"),
            ("f() { r=$(( $1 + ${#1} )); }", "f $i", "$r", "61"),
            (
                "f() { local n=$1; r=$(( $n * $n - 1 )); }",
                "f $i",
                "$r",
                "3480",
            ),
        ],
    );
}

#[test]
fn negative_text_after_minus_is_still_a_syntax_error() {
    // `n-$n` expands to `n--3`.
    let script = "n=-3; i=0; while (( i < 60 )); do x=$(( n-$n )); (( i++ )); done; echo $x";
    for flags in [
        &["--dialect=bash", "-c"][..],
        &["--no-jit", "--dialect=bash", "-c"],
    ] {
        let (_, out) = run(flags, script);
        assert_eq!(out.trim(), "");
    }
}

#[test]
fn expanded_arithmetic_runs_natively() {
    for (dialect, script) in [
        (
            DialectId::Zsh,
            "a=({1..99}); while (( i < 99 )); do (( s += ${a[i+1]}, i++ )); done",
        ),
        (
            DialectId::Bash,
            "while (( i < 99 )); do s=$(( $s + $i )); i=$(( $i + 1 )); done",
        ),
        (
            DialectId::Bash,
            "n=99; while (( i < $n )); do (( s += $i )); (( i++ )); done",
        ),
        (
            DialectId::Bash,
            "a=({1..99}); while (( i < 99 )); do (( s += ${a[i]} )); (( i++ )); done",
        ),
    ] {
        let mut sess = ShellSession::new_fast(MockWorld::new(), dialect, false);
        sess.eval_source(format!("i=0; s=0; {script}").as_bytes());
        assert_eq!(sess.osr_compiled_count(), 1, "{script}");
    }
}
