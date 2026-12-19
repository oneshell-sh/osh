#![forbid(unsafe_code)]

//! Tier-2 OSR parity for string-building loop bodies (`k=key_$((i % 256))`, `m[$k]=$i`,
//! `"x$s"`): native code must match the Tier-1 interpreter (`--no-jit`) and the expected
//! Zsh 5.9 / Bash 5.3 output, including integer-text edge cases the OSR entry guard rejects.

use std::process::Command;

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

fn assert_parity(dialect: &[&str], cases: &[(&str, &str)]) {
    let mut failures = Vec::new();
    for &(script, expected) in cases {
        let jit = run(&[dialect, &["-c"]].concat(), script);
        let mut no_jit_args = vec!["--no-jit"];
        no_jit_args.extend_from_slice(dialect);
        no_jit_args.push("-c");
        let tier1 = run(&no_jit_args, script);
        if jit != tier1 || jit != (0, expected.to_owned()) {
            failures.push(format!(
                "{script}\n  jit={jit:?}\n  tier1={tier1:?}\n  expected={expected:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "OSR concat parity failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn osr_concat_and_int_to_string_match_tier1_in_zsh() {
    assert_parity(
        &["-f"],
        &[
            (
                r#"i=0; while (( i < 50 )); do k=key_$((i % 256)); (( i++ )); done; echo "[$k]""#,
                "[key_49]\n",
            ),
            (
                r#"i=0; s=ab; while (( i < 50 )); do k=$s$s; (( i++ )); done; echo "[$k]""#,
                "[abab]\n",
            ),
            (
                r#"i=0; n=0; while (( i < 50 )); do k=x$i; (( n += ${#k}, i++ )); done; echo "[$k] $n""#,
                "[x49] 140\n",
            ),
            (
                r#"typeset -A m; i=0; n=0; while (( i < 3000 )); do k=key_$((i % 256)); m[$k]=$i; v=${m[$k]}; (( n += ${#v}, i++ )); done; echo $n ${#m} ${m[key_7]}"#,
                "10890 256 2823\n",
            ),
            (
                r#"i=0; while (( i < 50 )); do k=a$((i++))b$((i++)); done; echo "[$k] $i""#,
                "[a48b49] 50\n",
            ),
            (
                r#"i=-5; j=0; while (( j < 50 )); do s=v$((i - j))w; (( j++ )); done; echo "[$s]""#,
                "[v-54w]\n",
            ),
            (
                r#"i=0; e=; while (( i < 50 )); do k="a b"$e'*'$((i)); (( i++ )); done; echo "[$k]""#,
                "[a b*49]\n",
            ),
            // Non-canonical or formatted integer text must be reproduced verbatim.
            (
                r#"i=007; j=0; while (( j < 50 )); do k=x$i; (( j++ )); done; echo "[$k]""#,
                "[x007]\n",
            ),
            (
                r#"i=0x10; j=0; while (( j < 50 )); do k=x$i; (( j++ )); done; echo "[$k]""#,
                "[x0x10]\n",
            ),
            (
                r#"typeset -i 16 i=255; j=0; while (( j < 50 )); do k=x$i; (( j++ )); done; echo "[$k]""#,
                "[x16#FF]\n",
            ),
            (
                r#"typeset -Z5 i=42; j=0; while (( j < 50 )); do k=x$i; (( j++ )); done; echo "[$k]""#,
                "[x00042]\n",
            ),
            (
                r#"i=0; j=0; while (( j < 50 )); do i=007; k=x$i; (( j++ )); done; echo "[$k]""#,
                "[x007]\n",
            ),
        ],
    );
}

#[test]
fn osr_concat_and_int_to_string_match_tier1_in_bash() {
    assert_parity(
        &["--dialect", "bash"],
        &[
            (
                r#"declare -A m; i=0; while (( i < 200 )); do k=key_$((i % 16)); m[$k]=$i; (( i++ )); done; echo ${#m[@]} ${m[key_3]}"#,
                "16 195\n",
            ),
            (
                r#"i=0; while (( i < 50 )); do k="x${i}y"; (( i++ )); done; echo "[$k]""#,
                "[x49y]\n",
            ),
        ],
    );
}
