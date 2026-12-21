#![forbid(unsafe_code)]

//! Integration tests for Whole-Function Tier-2 Forge JIT and Monomorphic Call-Site Inlining
//! inside OSR loops: proves native compilation, cache invalidation, deopt safety, and exact
//! byte-for-byte parity with `--no-jit` and `/usr/bin/zsh`.

mod common;

use common::assert_batched_parity;
use osh::ShellSession;
use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, SourceId};
use osh_hir::HirUnit;
use osh_parse::SyntaxView;
use osh_parse::zsh::{RUNTIME_PARSER, parse_zsh_all};
use osh_state::ShellState;
use osh_sys::{FdIo, MockWorld};
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError};

struct TestEvalHost;

impl EvalHost<MockWorld> for TestEvalHost {
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let syntax = state.syntax_view();
        let view = SyntaxView::with_options(&syntax);
        let units = parse_zsh_all(
            source,
            SourceId(0),
            &view,
            std::sync::Arc::make_mut(&mut state.core.interner),
        )
        .map_err(|d| VmError::Runtime(d.message))?;
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_runtime_parser(|_| RUNTIME_PARSER);
        let mut builtins = BuiltinRegistry::new();
        let mut status = ExitStatus::SUCCESS;
        for mut unit in units {
            unit.dialect = dialect;
            status = vm.exec_hir(state, world, &mut builtins, self, &unit)?;
        }
        Ok(status)
    }

    fn source_file(
        &mut self,
        _state: &mut ShellState,
        _world: &mut MockWorld,
        _path: &SmallBytes,
        _dialect: Option<DialectId>,
        _args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        Ok(ExitStatus::FAILURE)
    }

    fn exec_hir_unit(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_runtime_parser(|_| RUNTIME_PARSER);
        let mut builtins = BuiltinRegistry::new();
        vm.exec_hir(state, world, &mut builtins, self, unit)
    }
}

fn eval_on_vm(script: &str, jit_enabled: bool) -> (ShellVm, Vec<u8>, Vec<u8>, ExitStatus) {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut vm = ShellVm::new_lazy_jit(jit_enabled);
    vm.set_runtime_parser(|_| RUNTIME_PARSER);
    let mut builtins = BuiltinRegistry::new();
    let mut host = TestEvalHost;
    let syntax = state.syntax_view();
    let view = SyntaxView::with_options(&syntax);
    let units = parse_zsh_all(
        script.as_bytes(),
        SourceId(0),
        &view,
        std::sync::Arc::make_mut(&mut state.core.interner),
    )
    .expect("valid Zsh script");
    let mut st = ExitStatus::SUCCESS;
    for unit in &units {
        match vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, unit) {
            Ok(s) => st = s,
            Err(VmError::Control(ControlFlow::Exit(s) | ControlFlow::Return(s))) => {
                st = s;
                break;
            }
            Err(VmError::Runtime(msg) | VmError::Arith(msg)) => {
                let _ = world.write_fd(Fd::STDERR, format!("osh: {msg}\n").as_bytes());
                st = ExitStatus::FAILURE;
                break;
            }
            Err(e) => panic!("unexpected exec_hir error: {e:?}"),
        }
    }
    let (out, err) = (world.stdout_bytes().to_vec(), world.stderr_bytes().to_vec());
    (vm, out, err, st)
}

fn assert_jit_parity(
    name: &str,
    script: &str,
    min_osr: usize,
    min_func: usize,
    check_zsh: bool,
) -> (Vec<u8>, Vec<u8>, ExitStatus) {
    let (vm_jit, out_jit, err_jit, st_jit) = eval_on_vm(script, true);
    assert!(
        vm_jit.osr_compiled_count() >= min_osr && vm_jit.func_jit_compiled_count() >= min_func,
        "[{name}] expected osr>={min_osr} func>={min_func}, got osr={} func={}",
        vm_jit.osr_compiled_count(),
        vm_jit.func_jit_compiled_count()
    );
    let (vm_no, out_no, err_no, st_no) = eval_on_vm(script, false);
    assert_eq!(
        (vm_no.osr_compiled_count(), vm_no.func_jit_compiled_count()),
        (0, 0)
    );
    assert_eq!(
        (out_jit.as_slice(), err_jit.as_slice(), st_jit),
        (out_no.as_slice(), err_no.as_slice(), st_no),
        "[{name}] JIT vs Tier-1 mismatch"
    );
    if check_zsh {
        common::assert_single_parity(name, script);
    }
    (out_jit, err_jit, st_jit)
}

fn run_vm_expect_func_jit(name: &str, script: &str, min_funcs: usize) -> Vec<u8> {
    let (out, _, st) = assert_jit_parity(name, script, 0, min_funcs, false);
    assert_eq!(st, ExitStatus::SUCCESS, "[{name}] JIT run failed");
    out
}

#[test]
fn whole_func_jit_compiles_highlight_type_cache_and_speculative_fallback() {
    let script = r#"
typeset -A _zsh_highlight_main__command_type_cache
_zsh_highlight_main__command_type_cache[ls]="hashed"
_zsh_highlight_main__command_type_cache[cd]="builtin"
_zsh_highlight_main__command_type_cache[git]="hashed"
_zsh_highlight_main__command_type_cache[ll]="alias"

_zsh_highlight_main__type() {
  if (( ${+_zsh_highlight_main__command_type_cache} )); then
    REPLY=${_zsh_highlight_main__command_type_cache[(e)$1]}
    if [[ -n "$REPLY" ]]; then
      return
    fi
  fi
  REPLY="miss:$1"
  print -r -- "SLOW:$1"
}

integer i=0 hits=0
while (( i < 24 )); do
  _zsh_highlight_main__type "ls"
  [[ $REPLY == hashed ]] && (( hits += 1 ))
  _zsh_highlight_main__type "cd"
  [[ $REPLY == builtin ]] && (( hits += 1 ))
  (( i += 1 ))
done
_zsh_highlight_main__type "unknown_cmd"
print -r -- "hits=$hits last=$REPLY"
"#;
    let out = run_vm_expect_func_jit("highlight_type_speculative", script, 1);
    assert_eq!(out, b"SLOW:unknown_cmd\nhits=48 last=miss:unknown_cmd\n");
}

#[test]
fn whole_func_jit_redefinition_invalidates_by_entry_id() {
    let script = r#"
integer acc=0
step_fn() {
  local -i delta=$1
  (( acc += delta ))
}
integer i=0
while (( i < 20 )); do
  step_fn 1
  (( i += 1 ))
done
integer mid=$acc
step_fn() {
  local -i delta=$1
  (( acc += delta * 10 ))
}
i=0
while (( i < 20 )); do
  step_fn 1
  (( i += 1 ))
done
print -r -- "$mid $acc"
"#;
    // Redefinition prunes the first compiled entry and compiles the replacement -> 1 live entry.
    let out = run_vm_expect_func_jit("redefinition_invalidation", script, 1);
    assert_eq!(out, b"20 220\n");
}

#[test]
fn whole_func_jit_locals_case_inner_loops_and_return_codes() {
    let script = r#"
typeset outer_tmp="keep_me"
integer outer_i=999

classify_case() {
  local outer_tmp="$1"
  local -i outer_i=$#
  case "$outer_tmp" in
    ls|git)
      REPLY="cmd"
      return 0
      ;;
    --*)
      REPLY="flag"
      return 2
      ;;
    *)
      REPLY="other"
      return "$outer_i"
      ;;
  esac
}

sum_up_to() {
  integer n=$1
  local -i k=0 total=0
  while (( k < n )); do
    (( k += 1 ))
    if (( k == 5 )); then
      continue
    fi
    (( total += k ))
  done
  (( REPLY_SUM = total ))
  return 0
}

integer i=0 sum_rc=0 total_acc=0
while (( i < 20 )); do
  classify_case "ls"
  (( sum_rc += $? ))
  classify_case "--verbose"
  (( sum_rc += $? ))
  classify_case "arg" "extra" "third"
  (( sum_rc += $? ))
  sum_up_to 10
  (( total_acc += REPLY_SUM ))
  (( i += 1 ))
done
print -r -- "$outer_tmp|$outer_i|$sum_rc|$total_acc|$REPLY"
"#;
    let out = run_vm_expect_func_jit("locals_case_loops_return", script, 2);
    assert_eq!(out, b"keep_me|999|100|1000|other\n");
}

#[test]
fn whole_func_jit_conditional_writeback_preserves_unset_vars() {
    let script = r#"
unset cond_str cond_int
typeset sc="042"
maybe_write() {
  if [[ $1 == hit ]]; then
    cond_str="written"
    (( cond_int = 7 ))
    (( sc = 9 ))
  fi
}
integer i=0
while (( i < 20 )); do
  maybe_write "miss"
  (( i += 1 ))
done
print -r -- "before:${+cond_str}:${+cond_int}:$sc:${(t)sc}"
maybe_write "hit"
print -r -- "after:${+cond_str}:$cond_str:${+cond_int}:$cond_int:$sc"
"#;
    let out = run_vm_expect_func_jit("conditional_writeback", script, 1);
    assert_eq!(out, b"before:0:0:042:scalar\nafter:1:written:1:7:9\n");
}

#[test]
fn whole_func_jit_assoc_exists_and_trim_and_set() {
    let script = r#"
typeset -A tbl
tbl[alpha]="one"
tbl[beta]="two"
lookup_or_tag() {
  local key="${1#pre_}"
  if (( ${+tbl[(e)$key]} )); then
    REPLY="${tbl[(e)$key]}"
    return 0
  fi
  tbl[(e)$key]="added"
  REPLY="new"
  return 1
}
integer i=0 hits=0 misses=0
while (( i < 20 )); do
  if lookup_or_tag "pre_alpha"; then
    (( hits += 1 ))
  else
    (( misses += 1 ))
  fi
  (( i += 1 ))
done
if lookup_or_tag "pre_gamma"; then
  (( hits += 1 ))
else
  (( misses += 1 ))
fi
if lookup_or_tag "pre_gamma"; then
  (( hits += 1 ))
else
  (( misses += 1 ))
fi
print -r -- "$hits|$misses|$REPLY|${tbl[gamma]}"
"#;
    let out = run_vm_expect_func_jit("assoc_exists_trim_set", script, 1);
    assert_eq!(out, b"21|1|added|added\n");
}

#[test]
fn monomorphic_inlining_inside_osr_loops_compiles_and_handles_deopt_and_redef() {
    let script = r#"
typeset -A _cache
_cache[ls]="hashed"
_cache[cd]="builtin"

_lookup_type() {
  if (( ${+_cache} )); then
    REPLY=${_cache[(e)$1]}
    if [[ -n "$REPLY" ]]; then
      return 0
    fi
  fi
  REPLY="miss:$1"
  return 1
}

typeset -a toks
integer k=0
while (( k < 60 )); do
  toks+=("ls" "cd")
  (( k += 1 ))
done
toks+=("unseen_cmd")
toks+=("ls" "cd")

integer hits=0 misses=0
for t in "${toks[@]}"; do
  _lookup_type "$t"
  if [[ $REPLY == hashed || $REPLY == builtin ]]; then
    (( hits += 1 ))
  else
    (( misses += 1 ))
  fi
done
print -r -- "hits=$hits misses=$misses last=$REPLY"
"#;

    let mut sess_jit = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let st_jit = sess_jit.eval_source(script.as_bytes());
    assert_eq!(st_jit, ExitStatus::SUCCESS);
    assert!(
        sess_jit.osr_compiled_count() >= 1,
        "expected OSR loop with inlined `_lookup_type` to compile natively"
    );

    let mut sess_vm = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess_vm.set_jit_enabled(false);
    let st_vm = sess_vm.eval_source(script.as_bytes());
    assert_eq!(st_vm, ExitStatus::SUCCESS);
    assert_eq!(sess_jit.world.stdout_bytes(), sess_vm.world.stdout_bytes());
    assert_eq!(
        sess_jit.world.stdout_bytes(),
        b"hits=122 misses=1 last=builtin\n"
    );
}

#[test]
fn whole_func_jit_and_inlining_zsh_parity_suite() {
    assert_batched_parity(
        "whole_func_jit_parity",
        &[
            (
                "highlight_type_cache_hit_and_miss",
                r#"
typeset -A _zsh_highlight_main__command_type_cache
_zsh_highlight_main__command_type_cache[ls]="hashed"
_zsh_highlight_main__command_type_cache[cd]="builtin"
_zsh_highlight_main__command_type_cache[echo]="builtin"
_zsh_highlight_main__type() {
  if (( ${+_zsh_highlight_main__command_type_cache} )); then
    REPLY=${_zsh_highlight_main__command_type_cache[(e)$1]}
    if [[ -n "$REPLY" ]]; then
      return
    fi
  fi
  REPLY="miss:$1"
}
integer i=0 h=0 m=0
while (( i < 60 )); do
  _zsh_highlight_main__type "ls"
  [[ $REPLY == hashed ]] && (( h += 1 ))
  _zsh_highlight_main__type "cd"
  [[ $REPLY == builtin ]] && (( h += 1 ))
  (( i += 1 ))
done
_zsh_highlight_main__type "notfound"
[[ $REPLY == miss:notfound ]] && (( m += 1 ))
print -r -- "$h $m $REPLY"
"#,
            ),
            (
                "numeric_leaf_inlined_in_osr_loop",
                r#"
integer acc=0
add_weighted() {
  local -i x=$1 w=$2
  (( acc += x * w ))
}
integer i=0
while (( i < 120 )); do
  add_weighted "$i" 3
  (( i += 1 ))
done
print -r -- "$acc"
"#,
            ),
            (
                "inlined_func_redefinition_invalidates_osr",
                r#"
integer total=0
bump() { (( total += 1 )); }
run_loop() {
  integer i=0
  while (( i < 80 )); do
    bump
    (( i += 1 ))
  done
}
run_loop
integer first=$total
bump() { (( total += 5 )); }
run_loop
print -r -- "$first $total"
"#,
            ),
            (
                "case_fallthrough_and_continue_test",
                r#"
classify() {
  local -i hits=0
  case "$1" in
    a*)
      (( hits += 1 ))
      ;|
    *b)
      (( hits += 2 ))
      ;&
    never_match)
      (( hits += 4 ))
      ;;
    *)
      (( hits += 8 ))
      ;;
  esac
  (( LAST_HITS = hits ))
}
integer i=0 sum=0
while (( i < 25 )); do
  classify "ab"
  (( sum += LAST_HITS ))
  classify "ax"
  (( sum += LAST_HITS ))
  classify "zz"
  (( sum += LAST_HITS ))
  (( i += 1 ))
done
print -r -- "$sum"
"#,
            ),
            (
                "deopt_guards_readonly_shadowed_return_and_temp_env",
                r#"
typeset -r RO_VAL="fixed"
typeset X="global_x"
get_x() {
  REPLY="$X"
}
integer i=0
while (( i < 20 )); do
  get_x
  (( i += 1 ))
done
X="temp_override" get_x
print -r -- "temp=$REPLY global=$X ro=$RO_VAL"

# Empty function returns 0 even after false.
empty_fn() { :; }
ret_incoming() { return; }
i=0
while (( i < 20 )); do
  empty_fn
  ret_incoming
  (( i += 1 ))
done
false
empty_fn
integer r1=$?
(exit 7)
ret_incoming
integer r2=$?
print -r -- "r1=$r1 r2=$r2"
"#,
            ),
            (
                "shadowed_return_and_local_fall_back_safely",
                r#"
integer ret_calls=0
f() {
  return 3
}
integer i=0
while (( i < 20 )); do
  f
  (( i += 1 ))
done
integer before=$?
return() { (( ret_calls += 1 )); }
f
integer after=$?
unfunction return
print -r -- "$before $after $ret_calls"
"#,
            ),
            (
                "inner_loop_inside_whole_func_jit",
                r#"
fib_iter() {
  local -i n=$1 a=0 b=1 k=0 tmp=0
  while (( k < n )); do
    (( tmp = a + b, a = b, b = tmp, ++k ))
  done
  (( FIB_RES = a ))
}
integer i=0 acc=0
while (( i < 25 )); do
  fib_iter 15
  (( acc += FIB_RES ))
  (( i += 1 ))
done
print -r -- "$FIB_RES $acc"
"#,
            ),
        ],
    );
}

#[test]
fn hot_opt_any_guards_each_option_independently_before_and_after_warmup() {
    let check = |name, script, (osr, func), zsh, out_exp: &str, err_sub: &str| {
        let (out, err, _) = assert_jit_parity(name, script, osr, func, zsh);
        if !out_exp.is_empty() {
            assert_eq!(out, out_exp.as_bytes(), "[{name}] stdout mismatch");
        }
        if !err_sub.is_empty() {
            assert!(
                String::from_utf8_lossy(&err).contains(err_sub),
                "[{name}] missing {err_sub:?} in stderr: {:?}",
                String::from_utf8_lossy(&err)
            );
        }
    };
    let er_post = "f() { false; x=bad; }\ninteger i=0\nwhile (( i < 20 )); do f; (( i += 1 )); done\nx=ok; () { setopt local_options err_return; f; }; print -r -- \"post:$?:$x\"\n";
    let er_pre = "f() { false; x=bad; }\nx=ok; () { setopt local_options err_return; integer i=0; while (( i < 20 )); do f; (( i += 1 )); done; }; print -r -- \"pre:$?:$x\"\n";
    let er_osr = "f() { false; x=bad; }\nrun_loop() { integer i=0; while (( i < 50 )); do f; (( i += 1 )); done; }\nrun_loop\nx=ok; () { setopt local_options err_return; run_loop; }; print -r -- \"osr:$?:$x\"\n";
    let xt_post = "f() { REPLY=ok; true; }\ninteger i=0\nwhile (( i < 20 )); do f; (( i += 1 )); done\nsetopt xtrace; f; unsetopt xtrace\nprint -r -- \"$REPLY\"\n";
    let xt_pre = "f() { REPLY=ok; true; }\nsetopt xtrace\ninteger i=0\nwhile (( i < 20 )); do f; (( i += 1 )); done\nunsetopt xtrace\nprint -r -- \"$REPLY\"\n";
    let xt_osr = "f() { REPLY=ok; true; }\nrun_loop() { integer i=0; while (( i < 50 )); do f; (( i += 1 )); done; }\nrun_loop\nsetopt xtrace; run_loop; unsetopt xtrace\n";
    let wnv_post = "f() { x=2; }\nouter() { local x=1; f; }\ninteger i=0\nwhile (( i < 20 )); do outer; (( i += 1 )); done\nsetopt warn_nested_var; outer; unsetopt warn_nested_var\n";
    let wnv_pre = "f() { x=2; }\nouter() { local x=1; f; }\nsetopt warn_nested_var\ninteger i=0\nwhile (( i < 20 )); do outer; (( i += 1 )); done\nunsetopt warn_nested_var\n";
    let wcg_post = "f() { gvar=1; }\ninteger i=0\nwhile (( i < 20 )); do f; (( i += 1 )); done\nunset gvar; setopt warn_create_global; f; unsetopt warn_create_global\n";
    let wcg_pre = "f() { gvar=1; }\nsetopt warn_create_global\ninteger i=0\nwhile (( i < 20 )); do unset gvar; f; (( i += 1 )); done\nunsetopt warn_create_global\n";
    check(
        "err_return_post_func",
        er_post,
        (0, 1),
        true,
        "post:1:ok\n",
        "",
    );
    check(
        "err_return_pre_func",
        er_pre,
        (0, 0),
        true,
        "pre:1:ok\n",
        "",
    );
    check(
        "err_return_post_osr",
        er_osr,
        (1, 0),
        true,
        "osr:1:ok\n",
        "",
    );
    check("xtrace_post_func", xt_post, (0, 1), false, "ok\n", "true");
    check("xtrace_pre_func", xt_pre, (0, 0), false, "ok\n", "true");
    check("xtrace_post_osr", xt_osr, (1, 0), false, "", "true");
    check("warn_nested_var_post", wnv_post, (0, 1), true, "", "x");
    check("warn_nested_var_pre", wnv_pre, (0, 0), true, "", "x");
    check(
        "warn_create_global_post",
        wcg_post,
        (0, 1),
        true,
        "",
        "gvar",
    );
    check("warn_create_global_pre", wcg_pre, (0, 0), true, "", "gvar");
}

#[test]
fn inlined_call_preserves_unused_arg_side_effects_and_fallible_traps() {
    let (out, _, _) = assert_jit_parity(
        "unused_arg_side_effect",
        "sink() { :; }\ninteger i=0 hits=0 a=0 b=0\nwhile (( i < 200 )); do\n  sink \"$((++hits))\" \"$((a += 1))\" \"$((b = a * 2))\"\n  (( i += 1 ))\ndone\nprint -r -- \"$hits|$a|$b\"\n",
        1,
        0,
        true,
    );
    assert_eq!(out, b"200|200|400\n");

    let (out, _, _) = assert_jit_parity(
        "unused_arg_mutates_iv",
        "sink() { :; }\ninteger i=0 steps=0\nwhile (( i < 200 )); do\n  sink \"$((++i))\"\n  (( i += 1 ))\n  (( steps += 1 ))\ndone\nprint -r -- \"$i|$steps\"\n",
        1,
        0,
        true,
    );
    assert_eq!(out, b"200|100\n");

    let div_zero = "sink() { :; }\ninteger i=0 d=1\nwhile (( i < 60 )); do\n  if (( i == 45 )); then d=0; fi\n  sink \"$((1 / d))\"\n  (( i += 1 ))\ndone\nprint -r -- \"after:$i\"\n";
    let (out, err, st) = assert_jit_parity("unused_arg_div_zero", div_zero, 1, 0, false);
    assert_eq!((out.as_slice(), st), (b"".as_slice(), ExitStatus::FAILURE));
    assert!(String::from_utf8_lossy(&err).contains("division by zero"));
    let (z_out, z_err, z_rc) = common::run_cmd(common::ZSH_BIN, &["-fc", div_zero]);
    assert_eq!((z_out.as_slice(), z_rc), (b"".as_slice(), 1));
    assert!(String::from_utf8_lossy(&z_err).contains("division by zero"));
}

#[test]
fn inlined_call_preserves_exact_return_codes_and_boolean_short_circuit() {
    let (out, _, _) = assert_jit_parity(
        "inlined_ret_7",
        "f() { return 7; }\ninteger i=0\nwhile (( i < 200 )); do (( i += 1 )); f; done\necho $?\n",
        1,
        0,
        true,
    );
    assert_eq!(out, b"7\n");

    let (out, _, _) = assert_jit_parity(
        "inlined_dynamic_rc",
        "f() { return $1; }\nfor code in 0 1 42 255; do\n  integer i=0 ok=0 fail=0 inv=0\n  while (( i < 50 )); do\n    (( i += 1 ))\n    f \"$code\" && (( ok += 1 ))\n    f \"$code\" || (( fail += 1 ))\n    ! f \"$code\" && (( inv += 1 ))\n    f \"$code\"\n  done\n  print -r -- \"c=$code rc=$? ok=$ok fail=$fail inv=$inv\"\ndone\n",
        1,
        0,
        true,
    );
    assert_eq!(
        out,
        b"c=0 rc=0 ok=50 fail=0 inv=0\nc=1 rc=1 ok=0 fail=50 inv=50\nc=42 rc=42 ok=0 fail=50 inv=50\nc=255 rc=255 ok=0 fail=50 inv=50\n"
    );
}

#[test]
fn inlined_call_revalidates_functions_trace_and_funcnest() {
    let trace_script = "f() { true; (( acc += 1 )); }\nrun_loop() { integer i=0; while (( i < 50 )); do f; (( i += 1 )); done; }\ninteger acc=0\nrun_loop\nfunctions -t f\nrun_loop\nfunctions +t f\nrun_loop\nprint -r -- \"acc=$acc\"\n";
    let (out, err, _) = assert_jit_parity("inlined_functions_trace", trace_script, 1, 0, false);
    assert_eq!(out, b"acc=150\n");
    let traced_lines = String::from_utf8_lossy(&err)
        .lines()
        .filter(|l| l.contains("true"))
        .count();
    assert_eq!(traced_lines, 50, "expected all 50 traced calls on stderr");
    let (z_out, z_err, z_rc) = common::run_cmd(common::ZSH_BIN, &["-fc", trace_script]);
    let (o_out, o_err, o_rc) = common::run_cmd(common::OSH_BIN, &["zsh", "-fc", trace_script]);
    assert_eq!((o_out, o_rc), (z_out, z_rc));
    assert_eq!(
        String::from_utf8_lossy(&o_err)
            .lines()
            .filter(|l| l.contains("true"))
            .count(),
        String::from_utf8_lossy(&z_err)
            .lines()
            .filter(|l| l.contains("true"))
            .count(),
    );

    let funcnest_osr = "f() { (( acc += 1 )); }\nrun_loop() { integer i=0; while (( i < 50 )); do f; (( i += 1 )); done; }\nouter() { run_loop; }\ninteger acc=0\nFUNCNEST=2\nrun_loop\nouter\nprint -r -- \"after:$acc\"\n";
    let (out, err, _) = assert_jit_parity("inlined_funcnest_osr", funcnest_osr, 1, 0, false);
    assert_eq!(out, b"after:50\n");
    assert!(String::from_utf8_lossy(&err).contains("maximum nested function level reached"));
    let (_, z_err, _) = common::run_cmd(common::ZSH_BIN, &["-fc", funcnest_osr]);
    assert!(String::from_utf8_lossy(&z_err).contains("maximum nested function level reached"));

    let funcnest_zero = "f() { (( acc += 1 )); }\ninteger i=0 acc=0\nwhile (( i < 20 )); do f; (( i += 1 )); done\nFUNCNEST=0\nf\nprint -r -- \"zero:$acc\"\n";
    let (_, err, _) = assert_jit_parity("func_jit_funcnest_zero", funcnest_zero, 0, 1, false);
    assert!(String::from_utf8_lossy(&err).contains("maximum nested function level reached"));
}
