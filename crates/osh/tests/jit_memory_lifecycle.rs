#![forbid(unsafe_code)]

//! Lifecycle, budget, circuit-breaker, and lock-free slot tests for Tier-2 JIT.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use osh::ShellSession;
use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SourceId};
use osh_frontend::SyntaxView;
use osh_jit_forge::{CompiledJitEntry, ForgeJitBackend, JitBackend, JitCompileError, JitOptTier};
use osh_mir::{MirFuncId, MirFunction};
use osh_parse_zsh::{RUNTIME_PARSER, parse_zsh_all};
use osh_state::ShellState;
use osh_sys::MockWorld;
use osh_vm::{JitDisableReason, NoopEvalHost, ShellVm};

fn run_session(script: &str, jit_enabled: bool) -> (ExitStatus, Vec<u8>, usize, usize, usize) {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess.set_jit_enabled(jit_enabled);
    let status = sess.eval_source(script.as_bytes());
    let out = sess.world.stdout_bytes().to_vec();
    (
        status,
        out,
        sess.osr_compiled_count(),
        sess.func_jit_compiled_count(),
        sess.jit_mapped_bytes(),
    )
}

fn eval_on_vm(vm: &mut ShellVm, state: &mut ShellState, script: &str) -> (ExitStatus, Vec<u8>) {
    let mut world = MockWorld::new();
    let mut builtins = BuiltinRegistry::new();
    let mut host = NoopEvalHost;
    let view = SyntaxView::with_options(&state.syntax);
    let units = parse_zsh_all(
        script.as_bytes(),
        SourceId(0),
        &view,
        Arc::make_mut(&mut state.interner),
    )
    .expect("valid Zsh script");
    let mut status = ExitStatus::SUCCESS;
    for unit in &units {
        status = vm
            .exec_hir(state, &mut world, &mut builtins, &mut host, unit)
            .expect("exec_hir succeeds");
    }
    (status, world.stdout_bytes().to_vec())
}

#[derive(Debug)]
struct ExecMemDeniedMock {
    calls: Arc<AtomicUsize>,
}

impl JitBackend for ExecMemDeniedMock {
    fn compile_function(
        &mut self,
        _id: MirFuncId,
        _mir: &MirFunction,
        _opt_tier: JitOptTier,
    ) -> Result<Arc<dyn CompiledJitEntry>, JitCompileError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Err(JitCompileError::MprotectFailed { errno: 13 })
    }
}

#[derive(Debug)]
struct BudgetExhaustOnceMock {
    inner: ForgeJitBackend,
    calls: Arc<AtomicUsize>,
    fail_on_call: usize,
}

impl JitBackend for BudgetExhaustOnceMock {
    fn compile_function(
        &mut self,
        id: MirFuncId,
        mir: &MirFunction,
        opt_tier: JitOptTier,
    ) -> Result<Arc<dyn CompiledJitEntry>, JitCompileError> {
        let idx = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
        if idx == self.fail_on_call {
            return Err(JitCompileError::BudgetExhausted {
                mapped: 65_536,
                budget: 65_536,
            });
        }
        self.inner.compile_function(id, mir, opt_tier)
    }

    fn mapped_bytes(&self) -> usize {
        self.inner.mapped_bytes()
    }
}

#[derive(Debug)]
struct AlwaysCodegenErrorMock {
    calls: Arc<AtomicUsize>,
}

impl JitBackend for AlwaysCodegenErrorMock {
    fn compile_function(
        &mut self,
        _id: MirFuncId,
        _mir: &MirFunction,
        _opt_tier: JitOptTier,
    ) -> Result<Arc<dyn CompiledJitEntry>, JitCompileError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Err(JitCompileError::Codegen("synthetic backend failure".into()))
    }
}

#[test]
fn two_hundred_hot_functions_compile_and_match_no_jit() {
    let mut script = String::from("integer acc=0\n");
    for i in 0..200 {
        let _ = writeln!(script, "f{i}() {{ (( acc += {} )); }}", i + 1);
    }
    script.push_str("integer k=0\nwhile (( k < 20 )); do\n  (( k += 1 ))\n");
    for i in 0..200 {
        let _ = writeln!(script, "  fn=f{i}; $fn");
    }
    script.push_str("done\nprint -r -- \"$acc\"\n");

    let (jit_st, jit_out, _osr, func_cnt, mapped) = run_session(&script, true);
    let (vm_st, vm_out, vm_osr, vm_func, vm_mapped) = run_session(&script, false);
    assert_eq!(vm_osr, 0);
    assert_eq!(vm_func, 0);
    assert_eq!(vm_mapped, 0);
    assert_eq!(jit_st, vm_st);
    assert_eq!(jit_out, vm_out);
    assert_eq!(func_cnt, 200);
    let expected_mapped = 200usize.div_ceil(15) * 65_536;
    assert_eq!(
        mapped, expected_mapped,
        "200 small hot functions occupy 1 page each (15 per 64 KiB chunk -> 14 chunks)"
    );
}

#[test]
fn two_hundred_one_shot_eval_loops_match_no_jit_and_drop_slots() {
    let mut script = String::from("integer total=0\n");
    for i in 0..200 {
        let _ = writeln!(
            script,
            "eval 'integer j_{i}=0; while (( j_{i} < 40 )); do (( j_{i} += 1 )); (( total += 1 )); done'"
        );
    }
    script.push_str("print -r -- \"$total\"\n");

    let (jit_st, jit_out, _osr_cnt, _func_cnt, _mapped) = run_session(&script, true);
    let (vm_st, vm_out, vm_osr, vm_func, _vm_mapped) = run_session(&script, false);
    assert_eq!(vm_osr, 0);
    assert_eq!(vm_func, 0);
    assert_eq!(jit_st, vm_st);
    assert_eq!(jit_out, vm_out);
    assert_eq!(jit_out, b"8000\n");

    // Verify dropping a compiled FunctionEntry releases its inline jit_slot handle.
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    assert_eq!(
        sess.eval_source(
            b"integer x=0\ntmp_fn() { (( x += 1 )); }\ninteger k=0\nwhile (( k < 20 )); do (( k += 1 )); fn=tmp_fn; $fn; done\n"
        ),
        ExitStatus::SUCCESS
    );
    let sym = sess
        .state
        .interner
        .lookup(b"tmp_fn")
        .expect("tmp_fn exists");
    let weak_slot = Arc::downgrade(&sess.state.functions.get(sym).expect("entry").jit_slot);
    assert!(weak_slot.upgrade().is_some());
    assert_eq!(sess.eval_source(b"unset -f tmp_fn\n"), ExitStatus::SUCCESS);
    assert!(
        weak_slot.upgrade().is_none(),
        "SharedJitRuntime must not keep dropped FunctionEntry::jit_slot alive"
    );
}

#[test]
fn nested_eval_reuses_outer_compiled_function_slot() {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let script = r#"
integer sum=0
hot_outer() { (( sum += $1 )); }
fn=hot_outer
integer k=0
while (( k < 20 )); do
  (( k += 1 ))
  $fn 1
done
"#;
    assert_eq!(sess.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(sess.func_jit_compiled_count(), 1);
    let sym = sess
        .state
        .interner
        .lookup(b"hot_outer")
        .expect("hot_outer exists");
    let before = sess
        .state
        .functions
        .get(sym)
        .expect("entry")
        .jit_slot
        .load_full()
        .expect("compiled slot present");

    let nested = r#"
eval 'fn=hot_outer; integer n=0; while (( n < 30 )); do (( n += 1 )); $fn 2; done'
print -r -- "$sum"
"#;
    assert_eq!(sess.eval_source(nested.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(sess.world.stdout_bytes(), b"80\n");
    assert_eq!(sess.func_jit_compiled_count(), 1);
    let after = sess
        .state
        .functions
        .get(sym)
        .expect("entry")
        .jit_slot
        .load_full()
        .expect("compiled slot still present");
    assert!(Arc::ptr_eq(&before, &after));
}

#[test]
fn exec_mem_denied_disables_jit_once_and_falls_back_to_tier1() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut vm = ShellVm::new(Some(Box::new(ExecMemDeniedMock {
        calls: Arc::clone(&calls),
    })));
    vm.set_runtime_parser(|_| RUNTIME_PARSER);
    let mut state = ShellState::new(DialectId::Zsh, false);

    let script = r#"
integer acc=0
f_denied() { (( acc += 3 )); }
fn=f_denied
integer k=0
while (( k < 40 )); do
  (( k += 1 ))
  $fn
done
print -r -- "$acc"
"#;
    let (st, out) = eval_on_vm(&mut vm, &mut state, script);
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(out, b"120\n");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        vm.jit_disable_reason(),
        Some(JitDisableReason::ExecMemDenied)
    );
    assert!(!vm.jit_enabled());

    // User re-enable must not clear OS exec-memory denial.
    vm.set_jit_enabled(true);
    assert!(!vm.jit_enabled());
    assert_eq!(
        vm.jit_disable_reason(),
        Some(JitDisableReason::ExecMemDenied)
    );

    let (st2, out2) = eval_on_vm(
        &mut vm,
        &mut state,
        "fn=f_denied; $fn; print -r -- \"$acc\"\n",
    );
    assert_eq!(st2, ExitStatus::SUCCESS);
    assert_eq!(out2, b"123\n");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn budget_exhausted_flushes_live_slots_and_retries_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let inner = ForgeJitBackend::new_with_runtime().expect("supported host ISA");
    let mut vm = ShellVm::new(Some(Box::new(BudgetExhaustOnceMock {
        inner,
        calls: Arc::clone(&calls),
        fail_on_call: 2,
    })));
    vm.set_runtime_parser(|_| RUNTIME_PARSER);
    let mut state = ShellState::new(DialectId::Zsh, false);

    let first = r#"
integer a=0
f_first() { (( a += 1 )); }
fn=f_first
integer k=0
while (( k < 20 )); do (( k += 1 )); $fn; done
"#;
    let (st1, _) = eval_on_vm(&mut vm, &mut state, first);
    assert_eq!(st1, ExitStatus::SUCCESS);
    assert_eq!(vm.func_jit_compiled_count(), 1);
    let sym_first = state.interner.lookup(b"f_first").expect("f_first");
    assert!(
        state
            .functions
            .get(sym_first)
            .expect("entry")
            .jit_slot
            .load_full()
            .is_some()
    );

    let second = r#"
integer b=0
f_second() { (( b += 2 )); }
fn=f_second
integer k=0
while (( k < 20 )); do (( k += 1 )); $fn; done
print -r -- "$a:$b"
"#;
    let (st2, out2) = eval_on_vm(&mut vm, &mut state, second);
    assert_eq!(st2, ExitStatus::SUCCESS);
    assert_eq!(out2, b"20:40\n");
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(vm.jit_flush_count(), 1);
    assert!(
        state
            .functions
            .get(sym_first)
            .expect("entry")
            .jit_slot
            .load_full()
            .is_none(),
        "budget flush must clear prior live slot"
    );
    assert_eq!(vm.func_jit_compiled_count(), 1);
}

#[test]
fn oversized_loop_exceeding_mir_budget_skips_jit_with_parity() {
    let mut script = String::from("integer i=0\ninteger s=0\nwhile (( i < 40 )); do\n");
    for _ in 0..4200 {
        script.push_str("  (( s += 1 ))\n");
    }
    script.push_str("  (( i += 1 ))\ndone\nprint -r -- \"$s\"\n");

    let run = move || {
        let (jit_st, jit_out, osr_cnt, _func_cnt, _mapped) = run_session(&script, true);
        let (vm_st, vm_out, vm_osr, vm_func, _vm_mapped) = run_session(&script, false);
        assert_eq!(vm_osr, 0);
        assert_eq!(vm_func, 0);
        assert_eq!(jit_st, vm_st);
        assert_eq!(jit_out, vm_out);
        assert_eq!(jit_out, b"168000\n");
        assert_eq!(osr_cnt, 0);
    };
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(run)
        .expect("spawn test thread")
        .join()
        .expect("oversized loop test");
}

#[test]
fn compile_error_circuit_breaker_trips_after_16_backend_failures() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut vm = ShellVm::new(Some(Box::new(AlwaysCodegenErrorMock {
        calls: Arc::clone(&calls),
    })));
    vm.set_runtime_parser(|_| RUNTIME_PARSER);
    let mut state = ShellState::new(DialectId::Zsh, false);

    let mut script = String::from("integer s=0\n");
    for i in 0..20 {
        let _ = writeln!(script, "bf{i}() {{ (( s += 1 )); }}");
    }
    script.push_str("integer k=0\nwhile (( k < 20 )); do (( k += 1 ))\n");
    for i in 0..20 {
        let _ = writeln!(script, "  fn=bf{i}; $fn");
    }
    script.push_str("done\nprint -r -- \"$s\"\n");

    let (st, out) = eval_on_vm(&mut vm, &mut state, &script);
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(out, b"400\n");
    assert_eq!(calls.load(Ordering::Relaxed), 16);
    assert_eq!(
        vm.jit_disable_reason(),
        Some(JitDisableReason::CompileErrorCircuitBreaker)
    );
    assert!(!vm.jit_enabled());
}

#[test]
fn osr_inlines_arith_arg_for_case_and_math_with_single_eval() {
    let run_dialect = |dialect: DialectId, script: &str, jit: bool| {
        let mut sess = ShellSession::new_fast(MockWorld::new(), dialect, false);
        sess.set_jit_enabled(jit);
        let st = sess.eval_source(script.as_bytes());
        let out = sess.world.stdout_bytes().to_vec();
        (st, out, sess.osr_compiled_count())
    };

    // 1. `work $((i % 6))` using `$1` in both `case "$1"` (bytes) and arithmetic (int).
    let fn_case = "\
work() {
  case \"$1\" in
    0) s=$((s + $1)) ;;
    1) s=$((s + $1 * 2)) ;;
    2) s=$((s + $1 * 3)) ;;
    *) s=$((s + $1 + 1)) ;;
  esac
}
i=0; s=0
while [ \"$i\" -lt 200 ]; do
  work $((i % 6))
  i=$((i + 1))
done
printf '%d\\n' \"$s\"
";
    for dialect in [DialectId::Posix, DialectId::Zsh] {
        let (j_st, j_out, j_osr) = run_dialect(dialect, fn_case, true);
        let (v_st, v_out, v_osr) = run_dialect(dialect, fn_case, false);
        assert_eq!(v_osr, 0);
        assert!(
            j_osr > 0,
            "{dialect:?}: expected OSR compile for arith arg inline"
        );
        assert_eq!(j_st, v_st);
        assert_eq!(j_out, v_out);
    }

    // 2. Side-effecting `$((++c))` must evaluate strictly once per call.
    let single_eval = "\
work() {
  case \"$1\" in
    *) s=$((s + $1)) ;;
  esac
}
i=0; c=0; s=0
while [ \"$i\" -lt 100 ]; do
  work $((c = c + 1))
  i=$((i + 1))
done
printf '%d:%d\\n' \"$c\" \"$s\"
";
    let (j_st, j_out, j_osr) = run_dialect(DialectId::Posix, single_eval, true);
    let (v_st, v_out, _) = run_dialect(DialectId::Posix, single_eval, false);
    assert!(j_osr > 0, "expected OSR compile for single-eval arith arg");
    assert_eq!(j_st, v_st);
    assert_eq!(j_out, v_out);
    assert_eq!(j_out, b"100:5050\n");

    // 3. Fallible `$((10 / d))` with `d=0` deoptimizes cleanly and matches Tier-1.
    let div_zero = "\
work() {
  case \"$1\" in
    *) s=$((s + $1)) ;;
  esac
}
i=0; d=2; s=0
while [ \"$i\" -lt 100 ]; do
  if [ \"$i\" -eq 90 ]; then d=0; fi
  work $((10 / d))
  i=$((i + 1))
done
printf '%d\\n' \"$s\"
";
    let (j_st, j_out, _) = run_dialect(DialectId::Posix, div_zero, true);
    let (v_st, v_out, _) = run_dialect(DialectId::Posix, div_zero, false);
    assert_eq!(j_st, v_st);
    assert_eq!(j_out, v_out);

    // 4. POSIX `IFS=0` splits unquoted `$((i % 6))` and must preserve Tier-1 parity.
    let ifs_split = "\
work() {
  case \"$1\" in
    0) s=$((s + 1000)) ;;
    *) s=$((s + ${1:-7})) ;;
  esac
}
IFS=0; i=0; s=0
while [ \"$i\" -lt 100 ]; do
  work $((i % 6))
  i=$((i + 1))
done
printf '%d\\n' \"$s\"
";
    let (j_st, j_out, _) = run_dialect(DialectId::Posix, ifs_split, true);
    let (v_st, v_out, _) = run_dialect(DialectId::Posix, ifs_split, false);
    assert_eq!(j_st, v_st);
    assert_eq!(j_out, v_out);
}
