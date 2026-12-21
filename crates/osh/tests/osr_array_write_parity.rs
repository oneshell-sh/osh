#![forbid(unsafe_code)]

//! Tier-2 parity for loops that write array elements: native code must match the Tier-1
//! interpreter (`--no-jit`) and the expected Zsh 5.9 / Bash 5.3 output, including when an
//! iteration deoptimizes after it has already written elements.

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
        "array write parity failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn zsh_array_writes_match_tier1() {
    assert_loops(
        &["zsh", "-f"],
        &[
            ("", "a[i%7+1]=$i", "${#a} $a", "7 56 57 58 59 53 54 55"),
            (
                "a=()",
                "a[i*2+1]=$i",
                "${#a} $a[119] [$a[118]]",
                "119 59 []",
            ),
            (
                "a=(1 2 3)",
                r#"a[-1]=$i; a[$(( i%2+1 ))]="x$i""#,
                "$a",
                "x58 x59 59",
            ),
            (
                "a=({1..60}); b=()",
                "b[i+1]=${a[i+1]}; a[i+1]=$i; c=${a[i+1]}",
                "${#b} $b[60] $a[60] $c",
                "60 60 59 59",
            ),
            (
                "a=({60..1}); s=0",
                "(( s += a[i+1] * 2, a[i+1] -= 1 ))",
                "$s $a[1] $a[60]",
                "3660 59 0",
            ),
            (
                "a=(0 0 0 0); j=1",
                "(( a[j++]++ )); (( j > 4 )) && j=1",
                "$a $j",
                "15 15 15 15 1",
            ),
            (
                "a=(5 5); k=1",
                "r=$(( ++a[k] + a[k]-- ))",
                "$r $a",
                "12 5 5",
            ),
            (
                "a=({1..60}); s=0",
                "(( i == 50 )) && a[51]=1.5; (( s += a[i+1] ))",
                "$s",
                "1780.5",
            ),
            ("a=(007 '' 3)", "(( s += a[i%3+1] ))", "$s $a", "200 007  3"),
            (
                "a=(1); n=0",
                "a[1]=$(( a[1] + 1 )); (( n += 10 / (i < 55 ? 1 : 1) )); (( i % 50 == 49 )) && a[2]=abc; a[1]=$a[1]",
                "$a $n",
                "61 abc 600",
            ),
            (
                "a=({1..5}); x=-2",
                "a[$x+4]=$i; a[$x*2+9]=$i",
                "$a",
                "1 59 3 4 59",
            ),
            (
                "typeset -U a; a=(1 2 3)",
                "a[i%3+1]=$(( i % 2 ))",
                "$a",
                "1 0",
            ),
            (
                "typeset -T P p; p=(a b)",
                "p[i%4+1]=$i",
                "$P",
                "56:57:58:59",
            ),
            (
                "a=(q w); t=",
                "t+=1; a[1]=$i; [[ $a[1] == 59 ]] && t=done",
                "$a $t",
                "59 w done",
            ),
            (
                "w() { local -a a; local j; for (( j=1; j<=80; j++ )); do a[j]=$j; done; r=${#a}:$a[80]; }",
                "w",
                "$r ${+a}",
                "80:80 0",
            ),
        ],
    );
}

#[test]
fn bash_array_writes_match_tier1() {
    assert_loops(
        &["bash"],
        &[
            (
                "",
                "a[i%7]=$i",
                "${#a[@]} ${a[*]}",
                "7 56 57 58 59 53 54 55",
            ),
            (
                "",
                "a[i*1000]=$i",
                "${#a[@]} ${a[59000]} [${a[1]}]",
                "60 59 []",
            ),
            (
                "a=(1 2 3)",
                "a[-1]=$i; a[5]=$i",
                "${!a[*]} ${a[*]}",
                "0 1 2 5 1 2 0 59",
            ),
            (
                "a=({1..60}); s=0",
                "(( s += a[i], a[i] *= 2 ))",
                "$s ${a[59]}",
                "1830 120",
            ),
            ("", "(( c[i%5]++ ))", "${c[*]}", "12 12 12 12 12"),
            (
                "declare -a a",
                "a[$i]=$i; b=${a[i]}$b",
                "${#a[@]} ${#b}",
                "60 110",
            ),
            ("declare -i s; a=(010 2)", "(( s += a[1] ))", "$s", "120"),
        ],
    );
}

#[test]
fn deopt_after_a_write_replays_the_iteration_once() {
    // `a[1]` is incremented natively before `a[2]` turns out not to be an integer.
    assert_loops(
        &["zsh", "-f"],
        &[(
            "a=(0 0); n=0",
            "(( a[1]++ )); (( n += a[2] )); (( i == 45 )) && a[2]=1.5; (( i == 46 )) && a[2]=0",
            "$a $n",
            "60 0 1.5",
        )],
    );
}

#[test]
fn loop_condition_side_effects_survive_an_immediate_exit() {
    for limit in [31, 32, 33, 34] {
        for flags in [&["zsh", "-fc"][..], &["--no-jit", "zsh", "-fc"]] {
            let script = format!("i=0; while (( i++ < {limit} )); do x=1; done; echo $i $x");
            assert_eq!(run(flags, &script), (0, format!("{} 1\n", limit + 1)));
        }
    }
}

#[test]
fn array_write_and_constant_loops_run_natively() {
    for (dialect, script) in [
        (
            DialectId::Zsh,
            "while (( i < 99 )); do a[i%9+1]=$i; (( i++ )); done",
        ),
        (
            DialectId::Zsh,
            "a=(1); while (( i < 99 )); do (( a[1] += i++ )); done",
        ),
        (
            DialectId::Bash,
            "while (( i < 99 )); do a[i%9]=$i; (( i++ )); done",
        ),
        (
            DialectId::Zsh,
            "while true; do (( i++ > 99 )) && break; :; done",
        ),
    ] {
        let mut sess = ShellSession::new_fast(MockWorld::new(), dialect, false);
        sess.eval_source(format!("i=0; {script}").as_bytes());
        assert_eq!(sess.osr_compiled_count(), 1, "{script}");
    }
}
