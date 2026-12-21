#![forbid(unsafe_code)]

//! How native functions choose between integers and text for their variables, and what they see
//! in variables that some path leaves alone.

#[allow(dead_code, reason = "shared test harness helpers")]
mod common;

use osh::ShellSession;
use osh_core::DialectId;
use osh_sys::MockWorld;

/// `st=$?` keeps the calling loop in Tier-1, so `f` is compiled on its own.
fn hot_calls(setup: &str, body: &str) -> String {
    format!(
        "{setup}; f() {{ {body}; }}; n=0; while (( n < 40 )); do f $((n % 3)); st=$?; (( n++ )); done"
    )
}

fn compiled_funcs(script: &str) -> usize {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess.eval_source(script.as_bytes());
    sess.func_jit_compiled_count()
}

#[test]
fn unset_variable_on_a_skipped_path_is_an_error_under_nounset() {
    let script = "set -u; f() { if [[ $1 == 1 ]]; then x=1; fi; (( y = x + 1 )); }; \
                  n=0; while (( n < 40 )); do f 1; st=$?; (( n++ )); done; \
                  unset x; f 0; echo \"y=$y\"";
    common::assert_single_parity("nounset_conditional_write", script);
    let (out, err, _) = common::run_cmd(common::OSH_BIN, &["zsh", "-fc", script]);
    // The failed call leaves the value of the call before it.
    assert_eq!(out, b"y=2\n");
    assert!(String::from_utf8_lossy(&err).contains("x: parameter not set"));
    assert_eq!(compiled_funcs(script), 1);
}

#[test]
fn variables_assigned_both_numbers_and_text_compile_natively() {
    for (setup, body) in [
        ("typeset -A m; m[k]=v", "s=$((n % 5)); s=${m[k]}"),
        (
            "typeset -A m; m[k]=v; s=a",
            "case $s in a) s=${m[k]} ;; esac; s=$((n % 5))",
        ),
        ("s=abc", "case $1 in 0) s=x ;; *) s=${#s} ;; esac"),
        (
            "s=abc t=",
            "if (( $1 )); then s=$((n * 2)); else s=q; fi; t=$s",
        ),
    ] {
        let script = format!("{}; echo \"$s $t $st\"", hot_calls(setup, body));
        assert_eq!(compiled_funcs(&script), 1, "{script}");
        common::assert_single_parity("number_or_text", &script);
    }
}

#[test]
fn case_arms_fall_through_like_tier1() {
    for arms in [
        "0) (( a += 1 )) ;& 1) (( a += 10 )) ;; *) (( a += 100 ))",
        "0) (( a += 1 )) ;| [0-1]) (( a += 10 )) ;; *) (( a += 100 ))",
        "0) return 3 ;; 1) (( a += 10 )) ;& *) (( a += 100 ))",
    ] {
        let script = format!(
            "{}; echo \"$a $st\"",
            hot_calls("a=0", &format!("case $1 in {arms} ;; esac"))
        );
        common::assert_single_parity("case_fall_through", &script);
    }
}
