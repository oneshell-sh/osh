#![forbid(unsafe_code)]

//! Arithmetic reads and writes of array elements (`(( a[i] += x ))`) act on the variable in place
//! and match Zsh 5.9 / Bash 5.3, including attributes, scoping, and new or sparse arrays.

use std::process::Command;

fn check(dialect: &str, cases: &[(&str, &str)]) {
    let mut failures = Vec::new();
    for &(script, expected) in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_osh"))
            .args([dialect, "-c", script])
            .output()
            .expect("run osh");
        let got = String::from_utf8_lossy(&out.stdout);
        if got.trim_end() != expected {
            failures.push(format!("{script}\n  got={got:?}\n  expected={expected:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn zsh_arithmetic_array_elements() {
    check(
        "zsh",
        &[
            ("(( a[3]=7 )); typeset -p a", "typeset -a a=( '' '' 7 )"),
            (
                "a=(1 2 3); (( a[-1]=9 )); typeset -p a",
                "typeset -a a=( 1 2 9 )",
            ),
            (
                "a=(1 2 3); (( a[-5]=9 )); typeset -p a",
                "typeset -a a=( 9 1 2 3 )",
            ),
            (
                "a=(1 2 3); (( a[a[1]=3] )); typeset -p a",
                "typeset -a a=( 3 2 3 )",
            ),
            ("a=(1 2 3); (( r = a[(a[1]=3)] )); echo $r", "3"),
            (
                "typeset -U a; a=(1 2 3); (( a[2]=1 )); typeset -p a",
                "typeset -aU a=( 1 3 )",
            ),
            ("typeset -T P p=(a b); (( p[1]=3 )); echo $P", "3:b"),
            (
                "typeset -A m; (( m[k]+=3, m[k]++ )); typeset -p m",
                "typeset -A m=( [k]=4 )",
            ),
            (
                "f() { local -a a=(1 2); (( a[1]=8 )); echo $a; }; a=(5); f; echo $a",
                "8 2\n5",
            ),
            (
                "a=({1..5000}); s=0; for (( i=1; i<=5000; i++ )); do (( a[i]*=2, s+=a[i] )); done; echo $s",
                "25005000",
            ),
            (
                "f() { print \"$(( $+1 )):$(( $+2 )):$(( $+* ))\"; (( $+2 )) && print set || print unset; }; f a; f a b",
                "1:0:1\nunset\n1:1:1\nset",
            ),
        ],
    );
}

#[test]
fn bash_arithmetic_array_elements() {
    check(
        "bash",
        &[
            ("(( a[3]=7 )); declare -p a", "declare -a a=([3]=\"7\")"),
            ("declare -A m; (( m[k]+=3 )); echo ${!m[@]} ${m[k]}", "k 3"),
            (
                "a=(1 2); unset 'a[0]'; (( a[7]++ )); echo ${!a[@]} ${a[@]}",
                "1 7 2 1",
            ),
            ("a=(4 5); echo $((a+a[1]+a[9]))", "9"),
            (
                "for (( i=0; i<5000; i++ )); do (( a[i*2]=i )); done; echo ${#a[@]} ${a[9998]}",
                "5000 4999",
            ),
        ],
    );
}

#[test]
fn bash_decimal_literals_wrap() {
    check(
        "bash",
        &[
            (
                "echo $(( 9223372036854775808 )) $(( 99999999999999999999 ))",
                "-9223372036854775808 7766279631452241919",
            ),
            (
                "k=-9223372036854775808; echo $(( $k * 2 )) $(( k - 1 ))",
                "0 9223372036854775807",
            ),
        ],
    );
}
