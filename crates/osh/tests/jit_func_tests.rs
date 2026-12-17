#![forbid(unsafe_code)]

//! Integration tests for Whole-Function Tier-2 Forge JIT and Monomorphic Call-Site Inlining
//! inside OSR loops: proves native compilation, cache invalidation, deopt safety, and exact
//! byte-for-byte parity with `--no-jit` and `/usr/bin/zsh`.

#[expect(
    dead_code,
    reason = "shared test harness exports helpers used by other integration tests"
)]
mod common;

use common::assert_batched_parity;
use osh::ShellSession;
use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SmallBytes, SourceId};
use osh_frontend::SyntaxView;
use osh_hir::HirUnit;
use osh_parse_zsh::{parse_arith_str, parse_zsh_all};
use osh_state::ShellState;
use osh_sys::MockWorld;
use osh_vm::{EvalHost, ShellVm, VmError};

struct TestEvalHost;

impl EvalHost<MockWorld> for TestEvalHost {
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let view = SyntaxView::with_options(&state.syntax);
        let units = parse_zsh_all(
            source,
            SourceId(0),
            &view,
            std::sync::Arc::make_mut(&mut state.interner),
        )
        .map_err(|d| VmError::Runtime(d.message))?;
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_arith_parser(parse_arith_str);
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
        vm.set_arith_parser(parse_arith_str);
        let mut builtins = BuiltinRegistry::new();
        vm.exec_hir(state, world, &mut builtins, self, unit)
    }
}

fn eval_on_vm(script: &str, jit_enabled: bool) -> (ShellVm, Vec<u8>, ExitStatus) {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut vm = ShellVm::new_lazy_jit(jit_enabled);
    vm.set_arith_parser(parse_arith_str);
    let mut builtins = BuiltinRegistry::new();
    let mut host = TestEvalHost;
    let view = SyntaxView::with_options(&state.syntax);
    let units = parse_zsh_all(
        script.as_bytes(),
        SourceId(0),
        &view,
        std::sync::Arc::make_mut(&mut state.interner),
    )
    .expect("valid Zsh script");
    let mut st = ExitStatus::SUCCESS;
    for unit in &units {
        st = vm
            .exec_hir(&mut state, &mut world, &mut builtins, &mut host, unit)
            .expect("exec_hir");
    }
    (vm, world.stdout_bytes().to_vec(), st)
}

fn run_vm_expect_func_jit(name: &str, script: &str, min_funcs: usize) -> Vec<u8> {
    let (vm_jit, out_jit, st_jit) = eval_on_vm(script, true);
    assert_eq!(st_jit, ExitStatus::SUCCESS, "[{name}] JIT run failed");
    assert!(
        vm_jit.func_jit_compiled_count() >= min_funcs,
        "[{name}] expected >= {min_funcs} compiled Whole-Function JIT entries, got {}",
        vm_jit.func_jit_compiled_count()
    );

    let (vm_no_jit, out_no_jit, st_no_jit) = eval_on_vm(script, false);
    assert_eq!(
        st_no_jit,
        ExitStatus::SUCCESS,
        "[{name}] --no-jit run failed"
    );
    assert_eq!(vm_no_jit.func_jit_compiled_count(), 0);
    assert_eq!(
        out_jit, out_no_jit,
        "[{name}] Whole-Function JIT vs Tier-1 stdout mismatch"
    );
    out_jit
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
    // Both definitions reach >= 16 calls -> 2 distinct `entry.id` compiled functions.
    let out = run_vm_expect_func_jit("redefinition_invalidation", script, 2);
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
