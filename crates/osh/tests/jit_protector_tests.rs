#![forbid(unsafe_code)]

//! Integration tests for `JitProtectorKey`, `EpochSet`, `func_frame_depth`, and cached
//! `ScopeLoc` dispatch in Whole-Function Tier-2 Forge JIT.

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, SourceId, Span};
use osh_hir::{AssignScope, HirUnit};
use osh_parse::SyntaxView;
use osh_parse::zsh::{RUNTIME_PARSER, parse_zsh_all};
use osh_state::{OptId, ShellState, TrapAction, TrapTrigger, Value, VarFlags};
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
            Arc::make_mut(&mut state.core.interner),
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
        Arc::make_mut(&mut state.core.interner),
    )
    .expect("valid Zsh script");
    let mut st = ExitStatus::SUCCESS;
    for unit in &units {
        match vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, unit) {
            Ok(s) => st = s,
            Err(VmError::Exit(s))
            | Err(VmError::Control(ControlFlow::Exit(s) | ControlFlow::Return(s))) => {
                st = s;
                break;
            }
            Err(VmError::Runtime(msg) | VmError::Arith(msg)) => {
                let _ = world.write_fd(Fd::STDERR, format!("osh: {msg}\n").as_bytes());
                st = ExitStatus::FAILURE;
                break;
            }
            Err(e) => panic!("unexpected VM error: {e} in script:\n{script}"),
        }
    }
    let out = world.stdout_bytes().to_vec();
    let err = world.stderr_bytes().to_vec();
    (vm, out, err, st)
}

fn assert_jit_parity_compiled(label: &str, script: &str) {
    let (vm_jit, out_jit, err_jit, st_jit) = eval_on_vm(script, true);
    let (_vm_no, out_no, err_no, st_no) = eval_on_vm(script, false);
    assert!(
        vm_jit.func_jit_compiled_count() >= 1,
        "{label}: expected Whole-Function JIT compilation, got 0"
    );
    assert_eq!(st_jit, st_no, "{label}: exit status mismatch");
    assert_eq!(
        out_jit,
        out_no,
        "{label}: stdout mismatch\nJIT: {:?}\nNO:  {:?}",
        String::from_utf8_lossy(&out_jit),
        String::from_utf8_lossy(&out_no)
    );
    assert_eq!(
        err_jit,
        err_no,
        "{label}: stderr mismatch\nJIT: {:?}\nNO:  {:?}",
        String::from_utf8_lossy(&err_jit),
        String::from_utf8_lossy(&err_no)
    );
}

#[test]
fn jit_protector_key_tracks_every_structural_mutation() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut prev = state.jit_protector_key();

    // Option bit change (errreturn).
    state.core.options.set(OptId::ErrReturn, true);
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "option change must bump protector key");
    assert_ne!(next.option_words, prev.option_words);
    prev = next;

    // Nounset bit change.
    state.core.options.set(OptId::Unset, false);
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "nounset change must bump protector key");
    assert_ne!(next.option_words, prev.option_words);
    prev = next;

    // Trap set and remove.
    state.core.traps.set(
        TrapTrigger::Zerr,
        TrapAction::Run {
            source: SmallBytes::from(":"),
            dialect: DialectId::Zsh,
        },
    );
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "trap set must bump protector key");
    assert_ne!(next.trap_epoch, prev.trap_epoch);
    prev = next;

    state.core.traps.remove(TrapTrigger::Zerr);
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "trap remove must bump protector key");
    assert_ne!(next.trap_epoch, prev.trap_epoch);
    prev = next;

    // Disabled builtins insert/remove (and duplicate no-op).
    state
        .core
        .disabled_builtins
        .insert(SmallBytes::from("echo"));
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "disable builtin must bump protector key");
    assert_ne!(next.disabled_builtins_epoch, prev.disabled_builtins_epoch);
    prev = next;

    state
        .core
        .disabled_builtins
        .insert(SmallBytes::from("echo"));
    assert_eq!(
        state.jit_protector_key(),
        prev,
        "duplicate disable must not bump protector key"
    );

    state.core.disabled_builtins.remove(b"echo".as_slice());
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "enable builtin must bump protector key");
    prev = next;

    // Disabled patterns insert/remove.
    state.core.disabled_patterns.insert(SmallBytes::from("*"));
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "disable -p must bump protector key");
    assert_ne!(next.disabled_patterns_epoch, prev.disabled_patterns_epoch);
    prev = next;

    state.core.disabled_patterns.remove(b"*".as_slice());
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "enable -p must bump protector key");
    prev = next;

    // Function definition, redefinition, and removal.
    let f_sym = state.intern_str("my_fn");
    let hir = Arc::new(HirUnit::new(DialectId::Zsh));
    state.functions_mut().define(
        f_sym,
        DialectId::Zsh,
        Arc::clone(&hir),
        Span::new(SourceId(0), 0, 0),
        None,
    );
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "function define must bump protector key");
    assert_ne!(next.func_epoch, prev.func_epoch);
    prev = next;

    state.functions_mut().define(
        f_sym,
        DialectId::Zsh,
        hir,
        Span::new(SourceId(0), 0, 0),
        None,
    );
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "function redefine must bump protector key");
    assert_ne!(next.func_epoch, prev.func_epoch);
    prev = next;

    state.functions_mut().remove(f_sym);
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "function remove must bump protector key");
    prev = next;

    // Frame push/pop updates both scope_epoch and func_frame_depth in O(1).
    assert_eq!(state.core.scopes.func_frame_depth(), 0);
    state.push_function_frame(f_sym, DialectId::Zsh, Vec::new());
    assert_eq!(state.core.scopes.func_frame_depth(), 1);
    let next = state.jit_protector_key();
    assert_ne!(next, prev, "push_function_frame must bump protector key");
    assert_ne!(next.scope_epoch, prev.scope_epoch);
    prev = next;

    // Local shadowing variable bumps scope_epoch.
    let x_sym = state.intern_str("x");
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(x_sym, Value::Integer(1), AssignScope::Global, &policy)
        .expect("set global x");
    let after_global = state.jit_protector_key();
    assert_ne!(
        after_global, prev,
        "new global slot must bump protector key"
    );

    // Plain value overwrite does NOT bump scope_epoch.
    state
        .core
        .scopes
        .set_var(x_sym, Value::Integer(2), AssignScope::Global, &policy)
        .expect("overwrite global x");
    assert_eq!(state.jit_protector_key(), after_global);

    // Local shadow bumps scope_epoch.
    state
        .core
        .scopes
        .declare_local(x_sym, Some(Value::Integer(99)), VarFlags::empty())
        .expect("declare local shadow");
    let after_local = state.jit_protector_key();
    assert_ne!(
        after_local, after_global,
        "local shadow must bump protector key"
    );

    state.pop_function_frame();
    assert_eq!(state.core.scopes.func_frame_depth(), 0);
    assert_ne!(state.jit_protector_key(), after_local);
}

#[test]
fn invalidation_setopt_errreturn_and_nounset() {
    let script = r#"
f() {
  (( acc += $1 ))
  if (( $1 == 99 )); then
    return 7
  fi
  return 0
}
integer acc=0 i=0
fn=f
while (( i < 24 )); do
  $fn 2
  (( i += 1 ))
done
setopt errreturn
outer() {
  $fn 99
  print -r -- "unreachable"
}
outer
print -r -- "after:$acc:$?"
"#;
    assert_jit_parity_compiled("setopt_errreturn", script);

    let script_nounset = r#"
g() {
  (( acc += $1 ))
}
integer acc=0 i=0
fn=g
while (( i < 24 )); do
  $fn 1
  (( i += 1 ))
done
setopt nounset
$fn 2
$fn 2>/dev/null
rc=$?
print -r -- "done:$acc:$rc"
"#;
    assert_jit_parity_compiled("setopt_nounset", script_nounset);
}

#[test]
fn invalidation_trap_set_and_clear() {
    let script = r#"
f() {
  (( acc += $1 ))
}
integer acc=0 hits=0 i=0
fn=f
while (( i < 24 )); do
  $fn 1
  (( i += 1 ))
done
trap '(( hits += 1 ))' DEBUG
$fn 5
$fn 6
trap - DEBUG
$fn 7
print -r -- "acc=$acc hits=$hits"
"#;
    assert_jit_parity_compiled("trap_debug", script);
}

#[test]
fn invalidation_disable_builtin_and_enable() {
    let script = r#"
f() {
  :
  (( acc += $1 ))
}
integer acc=0 i=0
fn=f
while (( i < 24 )); do
  $fn 1
  (( i += 1 ))
done
disable :
$fn 5 2>/dev/null
rc=$?
enable :
$fn 2
print -r -- "acc=$acc rc=$rc"
"#;
    assert_jit_parity_compiled("disable_enable_builtin", script);
}

#[test]
fn invalidation_disable_pattern_and_enable() {
    let script = r#"
f() {
  if [[ $1 == foo* ]]; then
    (( hits += 1 ))
  fi
}
integer hits=0 i=0
fn=f
while (( i < 24 )); do
  $fn foobar
  (( i += 1 ))
done
disable -p '*'
$fn foobar
$fn 'foo*'
enable -p '*'
$fn foobar
print -r -- "hits=$hits"
"#;
    assert_jit_parity_compiled("disable_enable_pattern", script);
}

#[test]
fn invalidation_function_redefinition() {
    let script = r#"
f() {
  (( acc += $1 ))
}
integer acc=0 i=0
fn=f
while (( i < 24 )); do
  $fn 1
  (( i += 1 ))
done
f() {
  (( acc += $1 * 10 ))
}
$fn 3
$fn 4
print -r -- "acc=$acc"
"#;
    let (vm_jit, out_jit, err_jit, st_jit) = eval_on_vm(script, true);
    let (_vm_no, out_no, err_no, st_no) = eval_on_vm(script, false);
    assert!(
        vm_jit.jit_mapped_bytes() > 0,
        "function_redefinition: expected initial Whole-Function JIT compilation"
    );
    assert_eq!(
        vm_jit.func_jit_compiled_count(),
        0,
        "function_redefinition: redefining f must prune the old live JIT entry"
    );
    assert_eq!(st_jit, st_no, "function_redefinition: exit status mismatch");
    assert_eq!(out_jit, out_no, "function_redefinition: stdout mismatch");
    assert_eq!(err_jit, err_no, "function_redefinition: stderr mismatch");
}

#[test]
fn invalidation_local_shadowing_variable() {
    let script = r#"
f() {
  (( acc += $1 ))
}
integer acc=0 i=0
fn=f
while (( i < 24 )); do
  $fn 1
  (( i += 1 ))
done
outer() {
  local acc=100
  $fn 5
  print -r -- "inner=$acc"
}
outer
$fn 2
print -r -- "outer=$acc"
"#;
    assert_jit_parity_compiled("local_shadowing", script);
}

#[test]
fn invalidation_funcnest_plain_overwrite() {
    let script = r#"
f() {
  (( acc += $1 ))
}
integer acc=0 i=0
fn=f
FUNCNEST=5
while (( i < 24 )); do
  $fn 1
  (( i += 1 ))
done
FUNCNEST=0
$fn 10
rc=$?
unset FUNCNEST
$fn 20
print -r -- "acc=$acc rc=$rc"
"#;
    assert_jit_parity_compiled("funcnest_overwrite", script);
}

#[test]
fn invalidation_readonly_and_uppercase_attr() {
    let script_ro = r#"
f() {
  acc=$1
}
acc=start
integer i=0
fn=f
while (( i < 24 )); do
  $fn "v$i"
  (( i += 1 ))
done
readonly acc
$fn blocked 2>/dev/null
rc=$?
print -r -- "acc=$acc rc=$rc"
"#;
    assert_jit_parity_compiled("readonly_attr", script_ro);

    let script_upper = r#"
f() {
  word=$1
}
word=init
integer i=0
fn=f
while (( i < 24 )); do
  $fn "abc"
  (( i += 1 ))
done
typeset -u word
$fn "xyz"
print -r -- "word=$word"
"#;
    assert_jit_parity_compiled("uppercase_attr", script_upper);
}
