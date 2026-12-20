#![forbid(unsafe_code)]

//! End-to-end parsed-Zsh Forge Tier-2 OSR JIT tests:
//! proves that real Zsh syntax (not just synthetic HIR) compiles into native Forge OSR loops
//! and matches both `--no-jit` and `/usr/bin/zsh` byte-for-byte.

#[expect(
    dead_code,
    reason = "shared test harness exports helpers used by other integration tests"
)]
mod common;

use common::assert_batched_parity;
use osh::ShellSession;
use osh_core::{DialectId, ExitStatus};
use osh_sys::MockWorld;

fn run_session_expect_osr(name: &str, script: &str) -> Vec<u8> {
    let mut sess_jit = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let st_jit = sess_jit.eval_source(script.as_bytes());
    assert_eq!(st_jit, ExitStatus::SUCCESS, "[{name}] JIT run failed");
    assert!(
        sess_jit.osr_compiled_count() >= 1,
        "[{name}] expected Forge OSR JIT compilation, got 0 compiled loops (out={:?}, err={:?})",
        String::from_utf8_lossy(sess_jit.world.stdout_bytes()),
        String::from_utf8_lossy(sess_jit.world.stderr_bytes()),
    );

    let mut sess_vm = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess_vm.set_jit_enabled(false);
    let st_vm = sess_vm.eval_source(script.as_bytes());
    assert_eq!(st_vm, ExitStatus::SUCCESS, "[{name}] --no-jit run failed");
    assert_eq!(sess_vm.osr_compiled_count(), 0);
    assert_eq!(
        sess_jit.world.stdout_bytes(),
        sess_vm.world.stdout_bytes(),
        "[{name}] JIT vs VM stdout mismatch"
    );
    sess_jit.world.stdout_bytes().to_vec()
}

#[test]
fn parsed_zsh_loops_actually_compile_via_forge_osr() {
    let out1 = run_session_expect_osr(
        "if_elif_else",
        r#"
integer i=0 s=0
while (( i < 200 )); do
  if (( i % 3 == 0 )); then
    (( s += i ))
  elif (( i % 2 == 0 )); then
    (( s += 1 ))
  else
    (( s -= 1 ))
  fi
  (( i += 1 ))
done
print -r -- "$s"
"#,
    );
    assert_eq!(out1, b"6632\n");

    let out2 = run_session_expect_osr(
        "while_cond_glob_break_continue",
        r#"
integer i=0 acc=0
typeset tag="run_fast"
while [[ $tag == run* ]]; do
  (( i += 1 ))
  if (( i == 200 )); then
    break
  fi
  if (( i % 5 == 0 )); then
    continue
  fi
  (( acc += i ))
done
print -r -- "$i $acc"
"#,
    );
    assert_eq!(out2, b"200 16000\n");

    let out3 = run_session_expect_osr(
        "repeat_trim_arith_bytes_len",
        r#"
integer n=0
typeset s="prefix_middle_suffix" a="" b=""
repeat 200; do
  a="${s#prefix_}"
  b="${a%_suffix}"
  (( n += ${#b} ))
done
print -r -- "$n"
"#,
    );
    assert_eq!(out3, b"1200\n");

    let out4 = run_session_expect_osr(
        "for_in_glob_assoc_and_arith_len",
        r#"
typeset -a items
typeset -A counts
integer k=0
while (( k < 120 )); do
  items+=("cmd_alpha")
  items+=("opt_beta")
  (( k += 1 ))
done
integer hits=0 total_len=0
for x in "${items[@]}"; do
  if [[ $x == cmd_* ]]; then
    (( hits += 1 ))
    counts[$x]="seen"
  fi
  (( total_len += ${#x} ))
done
print -r -- "$hits $total_len ${counts[cmd_alpha]}"
"#,
    );
    assert_eq!(out4, b"120 2040 seen\n");

    let out5 = run_session_expect_osr(
        "assoc_rw_with_safe_const_rem",
        r#"
typeset -A m
m[a]="alpha"
m[b]="beta"
integer i=0 total=0
typeset v=""
while (( i < 200 )); do
  if (( i % 2 == 0 )); then
    v="${m[a]}"
    m[c]="$v"
  else
    v="${m[b]}"
    m[c]="$v"
  fi
  (( total += ${#v} ))
  (( i += 1 ))
done
print -r -- "$total ${m[c]}"
"#,
    );
    assert_eq!(out5, b"900 beta\n");

    let out6 = run_session_expect_osr(
        "conditional_assign_never_taken_keeps_unset_and_scalar",
        r#"
unset x s u
typeset sc="042"
integer i=0
while (( i < 200 )); do
  if (( i < 0 )); then
    (( x = 7 ))
    s="never"
    (( sc = 9 ))
  fi
  (( i < 0 && (u = 5) ))
  (( ++i ))
done
print -r -- "${+x} ${+s} ${+u} $sc ${(t)sc}"
"#,
    );
    assert_eq!(out6, b"0 0 0 042 scalar\n");

    let out7 = run_session_expect_osr(
        "conditional_assign_taken_at_iter_100_writes_back",
        r#"
unset x s u
typeset sc="042"
integer i=0
while (( i < 200 )); do
  if (( i == 100 )); then
    (( x = 7 ))
    s="hit"
    (( sc = 9 ))
  fi
  (( i == 100 && (u = 5) ))
  (( ++i ))
done
print -r -- "${+x}:$x ${+s}:$s ${+u}:$u $sc"
"#,
    );
    assert_eq!(out7, b"1:7 1:hit 1:5 9\n");

    let out8 = run_session_expect_osr(
        "branch_fact_prop_sum_10000",
        r#"
i=0; s=0
while (( i < 10000 )); do
  if (( i >= 0 )); then
    (( s += i ))
  fi
  (( i += 1 ))
done
print $s
"#,
    );
    assert_eq!(out8, b"49995000\n");
}

fn run_session_compare_no_jit(name: &str, script: &str) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    let mut sess_jit = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let st_jit = sess_jit.eval_source(script.as_bytes());
    let mut sess_vm = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess_vm.set_jit_enabled(false);
    let st_vm = sess_vm.eval_source(script.as_bytes());
    assert_eq!(sess_vm.osr_compiled_count(), 0);
    assert_eq!(st_jit, st_vm, "[{name}] JIT vs VM exit status mismatch");
    assert_eq!(
        sess_jit.world.stdout_bytes(),
        sess_vm.world.stdout_bytes(),
        "[{name}] JIT vs VM stdout mismatch"
    );
    assert_eq!(
        sess_jit.world.stderr_bytes(),
        sess_vm.world.stderr_bytes(),
        "[{name}] JIT vs VM stderr mismatch"
    );
    assert!(
        sess_jit.osr_compiled_count() >= 1,
        "[{name}] expected Forge OSR JIT compilation, got 0 compiled loops (out={:?}, err={:?})",
        String::from_utf8_lossy(sess_jit.world.stdout_bytes()),
        String::from_utf8_lossy(sess_jit.world.stderr_bytes()),
    );
    (
        st_jit,
        sess_jit.world.stdout_bytes().to_vec(),
        sess_jit.world.stderr_bytes().to_vec(),
    )
}

#[test]
fn parsed_zsh_osr_const_idiv_and_rem_parity() {
    let out = run_session_expect_osr(
        "const_idiv_rem_mix",
        r#"
integer i=-100 s=0
while (( i <= 100 )); do
  (( s += i / 1 + i / 2 + i / -2 + i / 3 + i / -3 ))
  (( s += i / 7 + i / -7 + i / 10 + i / -10 + i / 64 + i / -64 ))
  (( s += i % 3 + i % -3 + i % 7 + i % 10 + i % 64 ))
  (( i += 1 ))
done
print -r -- "$s"
"#,
    );
    assert_batched_parity(
        "osr_e2e_const_idiv_rem",
        &[(
            "const_idiv_rem_mix",
            r#"
integer i=-100 s=0
while (( i <= 100 )); do
  (( s += i / 1 + i / 2 + i / -2 + i / 3 + i / -3 ))
  (( s += i / 7 + i / -7 + i / 10 + i / -10 + i / 64 + i / -64 ))
  (( s += i % 3 + i % -3 + i % 7 + i % 10 + i % 64 ))
  (( i += 1 ))
done
print -r -- "$s"
"#,
        )],
    );
    assert!(!out.is_empty());

    // `i64::MIN / -1` and `i64::MIN % -1` triggered after loop becomes hot in OSR.
    let (st_ovf, out_ovf, _err_ovf) = run_session_compare_no_jit(
        "const_idiv_min_overflow",
        r#"
integer i=0 min=-9223372036854775807 q=0 r=0 x=10
(( min -= 1 ))
while (( i < 200 )); do
  if (( i == 150 )); then
    (( q = min / -1 ))
    (( r = min % -1 ))
    break
  else
    (( q = x / -1 ))
    (( r = x % -1 ))
  fi
  (( i += 1 ))
done
print -r -- "$q $r"
"#,
    );
    assert_eq!(st_ovf, ExitStatus::SUCCESS);
    assert_eq!(out_ovf, b"-9223372036854775808 0\n");

    // `x / 0` triggered after loop becomes hot in OSR.
    let (st_zero, _out_zero, err_zero) = run_session_compare_no_jit(
        "const_idiv_by_zero",
        r#"
integer i=0 s=0
while (( i < 200 )); do
  if (( i == 150 )); then
    (( s += i / 0 ))
  fi
  (( s += i / 10 ))
  (( i += 1 ))
done
print -r -- "$s"
"#,
    );
    assert_eq!(st_zero, ExitStatus::SUCCESS);
    assert!(
        String::from_utf8_lossy(&err_zero).contains("division by zero"),
        "expected division by zero stderr, got: {}",
        String::from_utf8_lossy(&err_zero)
    );
}

#[test]
fn parsed_zsh_osr_parity_and_flow_builtin_shadowing() {
    assert_batched_parity(
        "osr_e2e_parsed_zsh",
        &[
            (
                "while_glob_break_continue",
                r#"
integer i=0 acc=0
typeset tag="run_fast"
while [[ $tag == run* ]]; do
  (( i += 1 ))
  if (( i == 150 )); then
    break 1
  fi
  if (( i % 5 == 0 )); then
    continue 1
  fi
  (( acc += i ))
done
print -r -- "$i $acc"
"#,
            ),
            (
                "for_in_glob_assoc_arith_len",
                r#"
typeset -a items
typeset -A counts
integer k=0
while (( k < 80 )); do
  items+=("cmd_alpha" "opt_beta")
  (( k += 1 ))
done
integer hits=0 total_len=0
for x in "${items[@]}"; do
  if [[ $x == cmd_* ]]; then
    (( hits += 1 ))
    counts[$x]="seen"
  fi
  (( total_len += ${#x} ))
done
print -r -- "$hits $total_len ${counts[cmd_alpha]}"
"#,
            ),
            (
                "break_shadowed_by_function_stays_sound",
                r#"
integer calls=0 i=0
break() { (( calls += 1 )); }
while (( i < 80 )); do
  (( i += 1 ))
  if (( i == 50 )); then
    break
  fi
done
print -r -- "$i $calls"
"#,
            ),
            (
                "continue_disabled_stays_sound",
                r#"
integer i=0 acc=0
disable continue
while (( i < 60 )); do
  (( i += 1 ))
  if (( i == 45 )); then
    continue 2>/dev/null
  fi
  (( acc += 1 ))
done
enable continue
print -r -- "$i $acc"
"#,
            ),
            (
                "conditional_writeback_never_taken_parity",
                r#"
unset x s u
typeset sc="042"
integer i=0
while (( i < 200 )); do
  if (( i < 0 )); then
    (( x = 7 ))
    s="hello"
    (( sc = 9 ))
  fi
  (( i < 0 && (u = 5) ))
  (( ++i ))
done
print -r -- "${+x} ${+s} ${+u} $sc ${(t)sc}"
"#,
            ),
            (
                "conditional_writeback_taken_at_100_parity",
                r#"
unset x s u
typeset sc="042"
integer i=0
while (( i < 200 )); do
  if (( i == 100 )); then
    (( x = 7 ))
    s="hello"
    (( sc = 9 ))
  fi
  (( i == 100 && (u = 5) ))
  (( ++i ))
done
print -r -- "${+x}:$x ${+s}:$s ${+u}:$u $sc"
"#,
            ),
        ],
    );
}

#[test]
fn func_jit_twenty_arm_case_switch_bytes_parity() {
    let script = r#"
dispatch() {
  integer r=0
  case "$1" in
    "") (( r = 1 )) ;;
    a) (( r = 2 )) ;;
    ab) (( r = 3 )) ;;
    add) (( r = 4 )) ;;
    sub) (( r = 5 )) ;;
    mul) (( r = 6 )) ;;
    div) (( r = 7 )) ;;
    mod) (( r = 8 )) ;;
    and) (( r = 9 )) ;;
    xor) (( r = 10 )) ;;
    start) (( r = 11 )) ;;
    stop) (( r = 12 )) ;;
    restart) (( r = 13 )) ;;
    configure_all) (( r = 14 )) ;;
    uninstall_all) (( r = 15 )) ;;
    benchmark_all) (( r = 16 )) ;;
    translate_all) (( r = 17 )) ;;
    abcdefgh_alpha) (( r = 18 )) ;;
    abcdefgh_bravo) (( r = 19 )) ;;
    add) (( r = 999 )) ;;
    fall) (( r = 20 )) ;&
    glob_*) (( r += 30 )) ;;
    cont_*) (( r = 40 )) ;|
    cont_hit) (( r += 5 )) ;;
    alpha_lit) (( r = 60 )) ;;
    bravo_lit) (( r = 61 )) ;;
    charlie_lit) (( r = 62 )) ;;
    *) (( r = 70 )) ;;
  esac
  (( acc += r ))
  return 0
}

integer acc=0 i=0
keys=("" a ab add sub mul div mod and xor start stop restart configure_all uninstall_all benchmark_all translate_all abcdefgh_alpha abcdefgh_bravo fall glob_x cont_hit cont_miss alpha_lit bravo_lit charlie_lit unknown)
integer n=${#keys}
while (( i < 200 )); do
  integer k=$(( (i % n) + 1 ))
  dispatch "${keys[k]}"
  (( i += 1 ))
done
print -r -- "$acc"
"#;

    let mut state = osh_state::ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut vm = osh_vm::ShellVm::new_lazy_jit(true);
    vm.set_runtime_parser(|_| osh_parse::zsh::RUNTIME_PARSER);
    let mut builtins = osh_builtins::BuiltinRegistry::new();
    struct Host;
    impl osh_vm::EvalHost<MockWorld> for Host {
        fn eval_bytes(
            &mut self,
            _s: &mut osh_state::ShellState,
            _w: &mut MockWorld,
            _d: DialectId,
            _src: &[u8],
        ) -> Result<ExitStatus, osh_vm::VmError> {
            Ok(ExitStatus::FAILURE)
        }
        fn source_file(
            &mut self,
            _s: &mut osh_state::ShellState,
            _w: &mut MockWorld,
            _p: &osh_core::SmallBytes,
            _d: Option<DialectId>,
            _a: &[osh_core::SmallBytes],
        ) -> Result<ExitStatus, osh_vm::VmError> {
            Ok(ExitStatus::FAILURE)
        }
        fn exec_hir_unit(
            &mut self,
            _s: &mut osh_state::ShellState,
            _w: &mut MockWorld,
            _u: &osh_hir::HirUnit,
        ) -> Result<ExitStatus, osh_vm::VmError> {
            Ok(ExitStatus::FAILURE)
        }
    }
    let syntax = state.syntax_view();
    let view = osh_parse::SyntaxView::with_options(&syntax);
    let units = osh_parse::zsh::parse_zsh_all(
        script.as_bytes(),
        osh_core::SourceId(0),
        &view,
        std::sync::Arc::make_mut(&mut state.core.interner),
    )
    .expect("valid zsh");
    for u in &units {
        let st = vm
            .exec_hir(&mut state, &mut world, &mut builtins, &mut Host, u)
            .expect("exec ok");
        assert_eq!(st, ExitStatus::SUCCESS);
    }
    assert!(
        vm.func_jit_compiled_count() >= 1,
        "expected dispatch() to compile via Whole-Function JIT, got {}",
        vm.func_jit_compiled_count()
    );

    assert_batched_parity(
        "func_jit_twenty_arm_case_switch_bytes_parity",
        &[("twenty_arm_case", script)],
    );
}
