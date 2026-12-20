#![forbid(unsafe_code)]

use std::process::Command;

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus};
use osh_sys::MockWorld;

fn run_zsh(script: &str) -> (String, String, i32) {
    let out = Command::new(if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/usr/bin/zsh"
    })
    .args(["-fc", script])
    .output()
    .expect("run /usr/bin/zsh");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn run_osh_capture(script: &str, jit_enabled: bool) -> (String, ExitStatus, usize) {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess.set_jit_enabled(jit_enabled);
    let status = sess.eval_source(script.as_bytes());
    let out = String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned();
    let compiled = sess.osr_compiled_count();
    (out, status, compiled)
}

fn assert_osr_matches_no_jit_and_zsh(label: &str, script: &str, expect_osr: bool) {
    let (zout, zerr, zrc) = run_zsh(script);
    let (jit_out, jit_rc, compiled) = run_osh_capture(script, true);
    let (no_jit_out, no_jit_rc, _) = run_osh_capture(script, false);
    assert_eq!(
        jit_rc.0, no_jit_rc.0,
        "{label}: JIT rc {} != --no-jit rc {}",
        jit_rc.0, no_jit_rc.0
    );
    assert_eq!(
        jit_rc.0, zrc,
        "{label}: JIT rc {} != zsh rc {zrc} (stderr={zerr:?})",
        jit_rc.0
    );
    assert_eq!(
        jit_out, no_jit_out,
        "{label}: JIT stdout != --no-jit stdout"
    );
    assert_eq!(jit_out, zout, "{label}: JIT stdout != zsh stdout");
    if expect_osr {
        assert!(
            compiled >= 1,
            "{label}: expected osr_compiled_count() >= 1, got {compiled}"
        );
    }
}

#[test]
fn direct_case_inside_osr_while_and_for_loops() {
    let while_script = r#"
typeset -a ws
ws=(a foo alpha charlie juliett miss)
i=0
sum=0
while (( i < 200 )); do
  idx=$(( i % 6 + 1 ))
  case ${ws[idx]} in
    a) r=1;; b) r=2;; c) r=3;; d) r=4;; e) r=5;;
    foo) r=6;; bar) r=7;; baz) r=8;; qux) r=9;; zip) r=10;;
    alpha) r=11;; bravo) r=12;; charlie) r=13;; delta) r=14;; echo) r=15;;
    foxtrot) r=16;; golf) r=17;; hotel) r=18;; india) r=19;; juliett) r=20;;
    *) r=0;;
  esac
  (( sum += r ))
  (( i += 1 ))
done
print -r -- "$sum:${(t)r}"
"#;
    assert_osr_matches_no_jit_and_zsh("direct_while_case", while_script, true);

    let flow_script = r#"
i=0
sum=0
while (( i < 120 )); do
  (( i += 1 ))
  mod=$(( i % 5 ))
  case $mod in
    0) continue;;
    1) (( sum += 1 ));;
    2) (( sum += 2 ));;
    3) (( sum += 3 ));;
    4) if (( i > 100 )); then break; fi; (( sum += 4 ));;
  esac
done
print -r -- "$i:$sum"
"#;
    assert_osr_matches_no_jit_and_zsh("direct_while_case_break_continue", flow_script, true);

    let for_script = r#"
typeset -a items
i=0
while (( i < 80 )); do
  items+=(a foo juliett miss)
  (( i += 1 ))
done
sum=0
for w in "${items[@]}"; do
  case $w in
    a) (( sum += 1 ));;
    foo) (( sum += 6 ));;
    bar) (( sum += 7 ));;
    juliett) (( sum += 20 ));;
    *) (( sum += 0 ));;
  esac
done
print -r -- "$sum"
"#;
    assert_osr_matches_no_jit_and_zsh("direct_for_in_case", for_script, true);
}

#[test]
fn inlined_case_callee_inherits_outer_int_hints_and_preserves_attrs() {
    let inline_script = r#"
f() {
  case $1 in
    a) r=1;; b) r=2;; c) r=3;; d) r=4;; e) r=5;;
    foo) r=6;; bar) r=7;; baz) r=8;; qux) r=9;; zip) r=10;;
    alpha) r=11;; bravo) r=12;; charlie) r=13;; delta) r=14;; echo) r=15;;
    foxtrot) r=16;; golf) r=17;; hotel) r=18;; india) r=19;; juliett) r=20;;
    *) r=0;;
  esac
}
i=0
sum=0
while (( i < 200 )); do
  f juliett
  (( sum += r ))
  (( i += 1 ))
done
print -r -- "$sum:${(t)r}"
"#;
    assert_osr_matches_no_jit_and_zsh("inlined_case_20arm", inline_script, true);

    let non_decimal_script = r#"
g() {
  case $1 in
    a) r=1;;
    b) r=abc;;
    c) r=3;;
    *) r=0;;
  esac
}
i=0
sum=0
r=0
while (( i < 80 )); do
  if (( i == 50 )); then
    g b
  else
    g a
  fi
  (( sum += r ))
  (( i += 1 ))
done
print -r -- "$sum:$r"
"#;
    assert_osr_matches_no_jit_and_zsh("inlined_case_non_decimal_arm", non_decimal_script, false);

    let local_isolation_script = r#"
h() {
  local r=99
  case $1 in
    a) r=1;;
    b) r=2;;
    c) r=3;;
    *) r=4;;
  esac
  (( acc += r ))
}
i=0
r=7
acc=0
while (( i < 80 )); do
  h c
  (( i += 1 ))
done
print -r -- "$r:$acc:${(t)r}"
"#;
    assert_osr_matches_no_jit_and_zsh("inlined_case_local_isolation", local_isolation_script, true);
}

#[test]
fn loop_invariant_bytes_len_and_trim_parity() {
    let script = r#"
s=foobarbazqux
i=0
sum=0
t=""
while (( i < 200 )); do
  t=${s#foo}
  (( sum += ${#s} + ${#t} ))
  (( i += 1 ))
done
print -r -- "$sum:$t"
"#;
    assert_osr_matches_no_jit_and_zsh("loop_invariant_len_trim", script, true);

    let multibyte_script = r#"
s=fooébar
i=0
sum=0
t=""
while (( i < 120 )); do
  t=${s#foo}
  (( sum += ${#s} + ${#t} ))
  (( i += 1 ))
done
print -r -- "$sum:$t"
"#;
    assert_osr_matches_no_jit_and_zsh("loop_invariant_len_trim_multibyte", multibyte_script, false);

    let mut_script = r#"
s=foobarbaz
i=0
sum=0
while (( i < 120 )); do
  t=${s#foo}
  (( sum += ${#s} + ${#t} ))
  if (( i == 60 )); then
    s=fooz
  fi
  (( i += 1 ))
done
print -r -- "$sum:$s:$t"
"#;
    assert_osr_matches_no_jit_and_zsh("loop_mutated_bytes_len_trim", mut_script, true);
}
