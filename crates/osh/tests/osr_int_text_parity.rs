#![forbid(unsafe_code)]

//! Tier-2 parity for variables used both as integers and as text, and for unquoted arguments of
//! inlined calls: native code must match the Tier-1 interpreter (`--no-jit`) and the expected
//! Zsh 5.9 / Bash 5.3 output. `007`, empty, or split values must never be silently normalized.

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
        "integer text parity failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn integer_locals_read_as_text_match_tier1() {
    let copy = "f() { local a=$1; (( j = a )); r=$a; }";
    let chain = "f() { local a=$1; local c=$a; (( j = c )); r=$c; }";
    assert_loops(
        &["-f"],
        &[
            (
                "f() { local a=$1; local b=$((a+1)); r=$b; }",
                "f $i",
                "$r ${(t)r}",
                "60 scalar",
            ),
            (copy, "f $i", "$r $j", "59 59"),
            (copy, "f 007", "$r $j", "007 7"),
            (copy, "f 0x10", "$r $j", "0x10 16"),
            (copy, "f -0", "$r $j", "-0 0"),
            (copy, "f ''", "[$r] $j", "[] 0"),
            (copy, "f", "[$r] $j", "[] 0"),
            (copy, "f ' 5 '", "[$r] $j", "[ 5 ] 5"),
            (chain, "f 007", "$r $j", "007 7"),
            ("f() { local a=$1; (( n += a )); }", "f 007", "$n", "420"),
            (
                "f() { local b; (( j = b )); r=$b; }",
                "f",
                "[$r] $j",
                "[] 0",
            ),
            ("f() { local b; b=$(($1+1)); r=$b; }", "f $i", "$r", "60"),
            (
                "f() { local a=5 k=0; while (( k < 3 )); do r=$a; a=$1; (( k++ )); done; }",
                "f 007",
                "$r",
                "007",
            ),
            (
                "f() { local a=$1; [[ -z $a ]] && return 3; (( n += a )); }",
                "f $i; f ''; s=$?",
                "$n $s",
                "1770 3",
            ),
            (
                "f() { local n=$(($1 % 3)); case $n in 0) r=z$1;; *) r=$n;; esac; }",
                "f $i",
                "$r",
                "2",
            ),
            (
                "typeset -A m; f() { local n=$(($1 % 7)); m[$n]=$1; }",
                "f $i",
                "${m[3]} ${#m}",
                "59 7",
            ),
            ("b=9; f() { local b=$((b+1)); r=$b; }", "f", "$r $b", "10 9"),
        ],
    );
}

#[test]
fn integer_globals_read_as_text_match_tier1() {
    assert_loops(
        &["-f"],
        &[
            ("b=007", "r=$b; (( j = b ))", "$r $j", "007 7"),
            ("b=", "r=$b; (( j = b ))", "[$r] $j", "[] 0"),
            ("unset b", "r=$b; (( j = b ))", "[$r] $j", "[] 0"),
            ("b=' 5'", "r=$b; (( j = b ))", "[$r] $j", "[ 5] 5"),
            (
                "typeset -i b=5",
                "r=$b; (( j = b ))",
                "$r ${(t)r}",
                "5 scalar",
            ),
            ("typeset -i 16 b=255", "r=$b; (( j = b ))", "$r", "16#FF"),
            ("typeset -Z4 b=5", "r=$b; (( j = b ))", "$r", "0005"),
            ("", "b=007; (( j = b ))", "$b $j", "007 7"),
            (
                "b=007",
                "if (( i > 70 )); then b=$((i)); fi; r=$b; (( j = b ))",
                "$r $j",
                "007 7",
            ),
            ("n=", "n=$((i * 2)); k=x$n", "$k", "x118"),
            (
                "cur=0 prev=",
                "prev=$cur; cur=$((cur + i))",
                "$prev $cur",
                "1711 1770",
            ),
        ],
    );
}

#[test]
fn unquoted_inline_arguments_expand_like_tier1_in_zsh() {
    let first = "f() { r=$1; n=$#; }";
    assert_loops(
        &["-f"],
        &[
            (&format!("{first}; e="), "f $e q", "$r $n", "q 1"),
            (&format!("{first}; e="), "f \"$e\" q", "[$r] $n", "[] 2"),
            (
                "f() { (( r = $1 )); }; e=",
                "f $e 5; (( j = e ))",
                "$r",
                "5",
            ),
            (first, "f =ls; r=${r##*/}", "$r", "ls"),
            (
                &format!("setopt shwordsplit; e='a b'; {first}"),
                "f $e",
                "$r $n",
                "a 2",
            ),
            (
                &format!("setopt shwordsplit; IFS=5; {first}"),
                "f $i",
                "[$r] $n",
                "[] 2",
            ),
            // `r` must keep its bytes after later iterations recycle the argument's storage.
            (
                &format!("{first}; a=(x y z w)"),
                "if (( i == 35 )); then f ${a[2]}; fi; t=${a[i%2+3]}; u=${a[i%2+3]}",
                "$r",
                "y",
            ),
            (
                first,
                "x=k$i; if (( i == 40 )); then f $x; fi",
                "$r $x",
                "k40 k59",
            ),
            (
                "f() { local b=5; local b >/dev/null; r=$b; }",
                "f",
                "$r",
                "5",
            ),
        ],
    );
}

#[test]
fn unquoted_inline_arguments_expand_like_tier1_in_bash() {
    let first = "f() { r=$1; n=$#; }";
    assert_loops(
        &["--dialect", "bash"],
        &[
            (
                "f() { local a=$1; local b=$((a+1)); r=$b; }",
                "f $i",
                "$r",
                "60",
            ),
            (&format!("{first}; e='a b'"), "f $e q", "$r $n", "a 3"),
            (&format!("{first}; e='a b'"), "f \"$e\" q", "$r $n", "a b 2"),
            (&format!("{first}; e='/et*'"), "f $e", "$r $n", "/etc 1"),
            (&format!("{first}; e="), "f $e q", "$r $n", "q 1"),
            (&format!("{first}; IFS=5"), "f $i", "[$r] $n", "[] 2"),
            ("f() { local -i b; r=$b; }", "f", "[$r]", "[]"),
            ("f() { local -i b=010; r=$b; }", "f", "$r", "8"),
        ],
    );
}

#[test]
fn unquoted_for_in_items_expand_like_tier1() {
    for (dialect, expected) in [("zsh", "z 1 84"), ("bash", "z 1 85")] {
        let script = "f() { r=$1; c=$#; n=$((n + $#)); }; n=0; \
                      for x in {1..40} '' 'a b' ''; do f $x z; done; echo $r $c $n";
        let args = ["--dialect", dialect, "-c"];
        let no_jit = ["--no-jit", "--dialect", dialect, "-c"];
        assert_eq!(run(&args, script), run(&no_jit, script), "{dialect}");
        let (_, out) = run(&args, script);
        assert_eq!(out.trim_end(), expected, "{dialect}");
    }
}

#[test]
fn calls_mixing_integer_and_text_locals_compile_natively() {
    for body in [
        "local a=$1; local b=$((a+1)); r=$b",
        "local a=$1; r=$a",
        "r=$1",
        "local a=$1; [[ -z $a ]] && return 1; (( r += a ))",
    ] {
        let script =
            format!("f() {{ {body}; }}; i=0; r=0; while (( i < 60 )); do f $i; (( i++ )); done");
        let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
        sess.eval_source(script.as_bytes());
        assert_eq!(sess.osr_compiled_count(), 1, "{body}");
    }
}
