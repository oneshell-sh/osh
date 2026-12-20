#![forbid(unsafe_code)]

//! End-to-end tests for TF-4 bailout feedback and single-retry Tier-2 JIT specialization.
//!
//! Proves targeted feedback-guided recompilation on Whole-Function JIT, clean blacklisting
//! (`Ineligible`) without compile storms on pathological always-deopting loops/functions, and
//! byte-identical parity against `--no-jit` and `/usr/bin/zsh`.

#[expect(
    dead_code,
    reason = "shared test module exposes assert_single_parity for other test bins"
)]
mod common;

use common::assert_batched_parity;
use osh::ShellSession;
use osh_core::{DialectId, ExitStatus};
use osh_sys::MockWorld;

fn run_session(script: &str, jit_enabled: bool) -> (ExitStatus, Vec<u8>, usize, usize) {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess.set_jit_enabled(jit_enabled);
    let status = sess.eval_source(script.as_bytes());
    let out = sess.world.stdout_bytes().to_vec();
    (
        status,
        out,
        sess.osr_compiled_count(),
        sess.func_jit_compiled_count(),
    )
}

fn assert_jit_parity(label: &str, script: &str) -> (usize, usize) {
    let (jit_st, jit_out, osr_cnt, func_cnt) = run_session(script, true);
    let (vm_st, vm_out, vm_osr, vm_func) = run_session(script, false);
    assert_eq!(vm_osr, 0);
    assert_eq!(vm_func, 0);
    assert_eq!(jit_st, vm_st, "{label}: exit status mismatch vs --no-jit");
    assert_eq!(jit_out, vm_out, "{label}: stdout mismatch vs --no-jit");
    assert_batched_parity("jit_feedback", &[(label, script)]);
    (osr_cnt, func_cnt)
}

#[test]
fn func_inlined_fallback_deopt_recompiles_without_inlining_and_stays_native() {
    // Call `outer 0 ok` past FUNC_JIT_THRESHOLD so it compiles with `helper` inlined.
    // Then call `outer 1 rare` exactly twice to trigger DeoptFallback (deopt_id=1) twice,
    // which triggers a single feedback-guided recompile with `no_inlining = true`.
    // The `else` fast branch stays native, and subsequent `outer 0 ok` calls succeed even
    // after `helper` is redefined (because `inlined_funcs` is now empty).
    let script = r#"
integer sum=0
helper() {
  if [[ $1 == rare ]]; then
    eval ""
  else
    (( sum += 1 ))
  fi
}
outer() {
  if (( $1 > 0 )); then
    helper "$2"
  else
    (( sum += 1 ))
  fi
}
fn=outer
integer k=0
while (( k < 30 )); do
  (( k += 1 ))
  $fn 0 ok
done
$fn 1 rare
$fn 1 rare
helper() { (( sum += 100 )); }
k=0
while (( k < 50 )); do
  (( k += 1 ))
  $fn 0 ok
done
$fn 1 common
print -r -- "$sum"
"#;
    let (_osr_cnt, func_cnt) = assert_jit_parity("func_fb_no_inlining_recovery", script);
    assert_eq!(
        func_cnt, 1,
        "outer should remain compiled natively after feedback-guided recompile"
    );
}

#[test]
fn func_always_deopting_transitions_to_ineligible_without_storm() {
    // After warming up and compiling, 4 consecutive rare DeoptFallback calls hit the
    // 2-deopt retry (recompile with no_inlining) and then 2 more deopts blacklist `outer`.
    let script = r#"
integer sum=0
helper() {
  if [[ $1 == rare ]]; then
    eval ""
  else
    (( sum += 1 ))
  fi
}
outer() {
  if (( $1 > 0 )); then
    helper "$2"
  else
    (( sum += 1 ))
  fi
}
fn=outer
integer k=0
while (( k < 30 )); do
  (( k += 1 ))
  $fn 0 ok
done
k=0
while (( k < 10 )); do
  (( k += 1 ))
  $fn 1 rare
done
print -r -- "$sum"
"#;
    let (_osr_cnt, func_cnt) = assert_jit_parity("func_always_deopt_ineligible", script);
    assert_eq!(
        func_cnt, 0,
        "outer should transition cleanly to Ineligible after retry also fails twice"
    );
}

#[test]
fn loop_inlined_arg_guard_transient_and_sustained_parity() {
    let single = r#"
setopt sh_word_split
integer i=0 sum=0
helper() { local x="$1"; (( sum += ${#x} )); }
arg="ok"
while (( i < 120 )); do
  (( i += 1 ))
  if (( i == 40 )); then arg="a b"; else arg="ok"; fi
  helper $arg
done
print -r -- "$sum"
"#;
    let (osr_single, _) = assert_jit_parity("loop_arg_guard_single_deopt", single);
    assert_eq!(
        osr_single, 1,
        "single transient arg-guard deopt should stay compiled"
    );

    let three_bad = r#"
setopt sh_word_split
integer i=0 sum=0
helper() { local x="$1"; (( sum += ${#x} )); }
arg="ok"
while (( i < 120 )); do
  (( i += 1 ))
  if (( i >= 40 && i <= 42 )); then arg="a b"; else arg="ok"; fi
  helper $arg
done
print -r -- "$sum"
"#;
    let (osr_three_bad, _) = assert_jit_parity("loop_arg_guard_three_bad_deopts", three_bad);
    assert_eq!(
        osr_three_bad, 1,
        "3 consecutive arg-guard deopts should keep the loop compiled when no_inlining cannot compile"
    );

    let sustained = r#"
setopt sh_word_split
integer i=0 sum=0
helper() { local x="$1"; (( sum += ${#x} )); }
arg="ok"
while (( i < 120 )); do
  (( i += 1 ))
  if (( i >= 40 && i < 60 )); then arg="a b"; else arg="ok"; fi
  helper $arg
done
print -r -- "$sum"
"#;
    let (osr_sustained, _) = assert_jit_parity("loop_arg_guard_sustained_deopt", sustained);
    assert_eq!(
        osr_sustained, 0,
        "sustained arg-guard failures should blacklist the loop after MAX_FRUITLESS_BEFORE_BLACKLIST"
    );
}

#[test]
fn loop_non_actionable_runtime_deopt_blacklists_cleanly() {
    // Non-integer float array elements trigger DeoptRuntimeError inside a loop with no inlining.
    // No actionable speculation can be dropped, so after MAX_FRUITLESS_BEFORE_BLACKLIST (16)
    // fruitless entries it transitions cleanly to Ineligible without a wasted recompile.
    let script = r#"
typeset -a arr=(1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1.5 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1)
integer i=1 sum=0
while (( i <= 80 )); do
  (( sum += arr[i] ))
  (( i += 1 ))
done
print -r -- "$sum"
"#;
    let (osr_cnt, _) = assert_jit_parity("loop_non_actionable_deopt", script);
    assert_eq!(
        osr_cnt, 0,
        "repeated non-actionable runtime deopt should transition loop to Ineligible"
    );
}

#[test]
fn loop_mixed_arg_guard_5k_parity_and_correctness() {
    let script = r#"
setopt sh_word_split
integer i=0 sum=0
helper() { local x="$1"; (( sum += ${#x} )); }
arg="ok"
while (( i < 5000 )); do
  (( i += 1 ))
  if (( i == 40 )); then arg="a b"; else arg="ok"; fi
  helper $arg
done
print -r -- "$sum"
"#;
    let (osr_cnt, _) = assert_jit_parity("loop_mixed_arg_guard_5k", script);
    assert_eq!(osr_cnt, 1);
}
