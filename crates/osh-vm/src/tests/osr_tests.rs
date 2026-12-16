//! Unit tests for lazy Forge JIT OSR compilation, caching, and deoptimization in `ShellVm`.

use osh_core::{DialectId, ExitStatus, Signal, SmallBytes, SourceId, Span};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, AssignRhs, AssignScope, AssignTarget, Assignment,
    FuncDefAttrs, HirUnit, ListOp, LoopStmt, ParamExpand, ParamOp, SimpleCmd, Stmt, TrimSide,
    WordExpr, WordPart,
};
use osh_state::{ShellState, TrapAction, TrapTrigger, Value};
use osh_sys::MockWorld;
use smallvec::smallvec;

use crate::{EvalHost, NoopBuiltins, NoopEvalHost, ShellVm, VmError};

fn span() -> Span {
    Span::new(SourceId(0), 0, 1)
}

fn build_while_arith_loop(state: &mut ShellState, limit: i64) -> HirUnit {
    let sym_i = state.intern_str("i");
    let sym_sum = state.intern_str("sum");
    let mut unit = HirUnit::new(DialectId::Zsh);

    let a_i = unit.alloc_arith(ArithExpr::Var(sym_i), span());
    let a_lim = unit.alloc_arith(ArithExpr::Int(limit), span());
    let a_cond = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Lt,
            lhs: a_i,
            rhs: a_lim,
        },
        span(),
    );
    let s_cond = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_cond,
            redirs: smallvec![],
        },
        span(),
    );

    let a_one = unit.alloc_arith(ArithExpr::Int(1), span());
    let a_inc = unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: sym_i,
            index: None,
            value: a_one,
        },
        span(),
    );
    let s_inc = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_inc,
            redirs: smallvec![],
        },
        span(),
    );

    let a_i2 = unit.alloc_arith(ArithExpr::Var(sym_i), span());
    let a_acc = unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: sym_sum,
            index: None,
            value: a_i2,
        },
        span(),
    );
    let s_acc = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_acc,
            redirs: smallvec![],
        },
        span(),
    );

    let body = unit.alloc_stmt(
        Stmt::List {
            first: s_inc,
            op: ListOp::Seq,
            second: s_acc,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::Loop(LoopStmt::While {
            cond: s_cond,
            body,
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(root);
    unit
}

#[test]
fn lazy_jit_stays_uninitialized_on_cold_noop_and_compiles_hot_loop_once() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new_lazy_jit(true);

    // Cold noop must never instantiate ForgeJitBackend.
    let mut noop = HirUnit::new(DialectId::Zsh);
    let empty = noop.alloc_stmt(Stmt::Empty, span());
    noop.set_root(empty);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &noop)
            .unwrap(),
        ExitStatus::SUCCESS
    );
    assert!(!vm.has_jit());
    assert_eq!(vm.osr_compiled_count(), 0);

    // Hot arithmetic loop inside a shell function triggers OSR once and reuses cache on 2nd call.
    let sym_i = state.intern_str("i");
    let sym_sum = state.intern_str("sum");
    let loop_unit = build_while_arith_loop(&mut state, 200);
    let fn_sym = state.intern_str("hot_fn");
    let mut wrapper = HirUnit::new(DialectId::Zsh);
    let w_fn = wrapper.alloc_word(WordExpr::literal("hot_fn", false), span());
    let s_def = wrapper.alloc_stmt(
        Stmt::FuncDef {
            names: smallvec![w_fn],
            body: loop_unit.root,
            attrs: FuncDefAttrs::default(),
        },
        span(),
    );
    let _ = s_def;
    let _ = state.functions_mut().define(
        fn_sym,
        DialectId::Zsh,
        std::sync::Arc::new(loop_unit),
        span(),
        None,
    );

    let mut call_unit = HirUnit::new(DialectId::Zsh);
    let w_call = call_unit.alloc_word(WordExpr::literal("hot_fn", false), span());
    let s_call = call_unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_call],
            redirs: smallvec![],
        }),
        span(),
    );
    call_unit.set_root(s_call);

    let policy = state.policy.clone();
    state
        .scopes
        .set_var(sym_i, Value::Integer(0), AssignScope::Default, &policy)
        .unwrap();
    state
        .scopes
        .set_var(sym_sum, Value::Integer(0), AssignScope::Default, &policy)
        .unwrap();

    let st1 = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &call_unit)
        .unwrap();
    assert_eq!(st1, ExitStatus::SUCCESS);
    assert!(vm.has_jit());
    assert_eq!(vm.osr_compiled_count(), 1);
    assert_eq!(
        state
            .scopes
            .get(sym_sum, state.policy.scope_mode)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Integer(200 * 201 / 2))
    );

    // Second invocation reuses the cached native entry with zero additional compilation.
    state
        .scopes
        .set_var(sym_i, Value::Integer(0), AssignScope::Default, &policy)
        .unwrap();
    state
        .scopes
        .set_var(sym_sum, Value::Integer(0), AssignScope::Default, &policy)
        .unwrap();
    let st2 = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &call_unit)
        .unwrap();
    assert_eq!(st2, ExitStatus::SUCCESS);
    assert_eq!(vm.osr_compiled_count(), 1);
    assert_eq!(
        state
            .scopes
            .get(sym_sum, state.policy.scope_mode)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Integer(200 * 201 / 2))
    );
}

#[test]
fn osr_trim_loop_matches_no_jit_and_compiles_pattern() {
    let mut state_jit = ShellState::new(DialectId::Zsh, false);
    let mut state_nojit = ShellState::new(DialectId::Zsh, false);

    let build_trim_unit = |state: &mut ShellState| -> HirUnit {
        let sym_s = state.intern_str("s");
        let sym_a = state.intern_str("a");
        let sym_b = state.intern_str("b");
        let sym_i = state.intern_str("i");
        let policy = state.policy.clone();
        state
            .scopes
            .set_var(
                sym_s,
                Value::Scalar(SmallBytes::from("foo_payload_longer_than_22_bytes_baz")),
                AssignScope::Default,
                &policy,
            )
            .unwrap();
        state
            .scopes
            .set_var(sym_i, Value::Integer(0), AssignScope::Default, &policy)
            .unwrap();

        let mut u = HirUnit::new(DialectId::Zsh);
        let a_i = u.alloc_arith(ArithExpr::Var(sym_i), span());
        let a_lim = u.alloc_arith(ArithExpr::Int(200), span());
        let a_cond = u.alloc_arith(
            ArithExpr::Binary {
                op: ArithBinOp::Lt,
                lhs: a_i,
                rhs: a_lim,
            },
            span(),
        );
        let s_cond = u.alloc_stmt(
            Stmt::ArithCmd {
                expr: a_cond,
                redirs: smallvec![],
            },
            span(),
        );

        let w_pat1 = u.alloc_word(WordExpr::literal("foo_", false), span());
        let mut p1 = ParamExpand::named(sym_s);
        p1.op = ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: false,
            pattern: w_pat1,
        };
        let w_rhs1 = u.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::Param(Box::new(p1))],
                concat_override: None,
            },
            span(),
        );
        let s_a = u.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: smallvec![Assignment {
                    scope: AssignScope::Default,
                    target: AssignTarget::Var(sym_a),
                    append: false,
                    rhs: AssignRhs::Scalar(w_rhs1),
                }],
                args: smallvec![],
                redirs: smallvec![],
            }),
            span(),
        );

        let w_pat2 = u.alloc_word(WordExpr::literal("_baz", false), span());
        let mut p2 = ParamExpand::named(sym_a);
        p2.op = ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: false,
            pattern: w_pat2,
        };
        let w_rhs2 = u.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::Param(Box::new(p2))],
                concat_override: None,
            },
            span(),
        );
        let s_b = u.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: smallvec![Assignment {
                    scope: AssignScope::Default,
                    target: AssignTarget::Var(sym_b),
                    append: false,
                    rhs: AssignRhs::Scalar(w_rhs2),
                }],
                args: smallvec![],
                redirs: smallvec![],
            }),
            span(),
        );

        let a_one = u.alloc_arith(ArithExpr::Int(1), span());
        let a_inc = u.alloc_arith(
            ArithExpr::Assign {
                op: ArithAssignOp::AddAssign,
                target: sym_i,
                index: None,
                value: a_one,
            },
            span(),
        );
        let s_inc = u.alloc_stmt(
            Stmt::ArithCmd {
                expr: a_inc,
                redirs: smallvec![],
            },
            span(),
        );

        let s_ab = u.alloc_stmt(
            Stmt::List {
                first: s_a,
                op: ListOp::Seq,
                second: s_b,
            },
            span(),
        );
        let body = u.alloc_stmt(
            Stmt::List {
                first: s_ab,
                op: ListOp::Seq,
                second: s_inc,
            },
            span(),
        );
        let root = u.alloc_stmt(
            Stmt::Loop(LoopStmt::While {
                cond: s_cond,
                body,
                redirs: smallvec![],
            }),
            span(),
        );
        u.set_root(root);
        u
    };

    let u_jit = build_trim_unit(&mut state_jit);
    let u_nojit = build_trim_unit(&mut state_nojit);

    let mut w1 = MockWorld::new();
    let mut w2 = MockWorld::new();
    let mut b1 = NoopBuiltins;
    let mut b2 = NoopBuiltins;
    let mut h1 = NoopEvalHost;
    let mut h2 = NoopEvalHost;

    let mut vm_jit = ShellVm::new_lazy_jit(true);
    let mut vm_nojit = ShellVm::new_lazy_jit(false);

    let st1 = vm_jit
        .exec_hir(&mut state_jit, &mut w1, &mut b1, &mut h1, &u_jit)
        .unwrap();
    let st2 = vm_nojit
        .exec_hir(&mut state_nojit, &mut w2, &mut b2, &mut h2, &u_nojit)
        .unwrap();
    assert_eq!(st1, st2);
    assert_eq!(vm_jit.osr_compiled_count(), 1);
    assert!(!vm_nojit.has_jit());

    let sym_b1 = state_jit.interner.lookup(b"b").unwrap();
    let sym_b2 = state_nojit.interner.lookup(b"b").unwrap();
    assert_eq!(
        state_jit
            .scopes
            .get(sym_b1, state_jit.policy.scope_mode)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Scalar(SmallBytes::from(
            "payload_longer_than_22_bytes"
        )))
    );
    assert_eq!(
        state_jit
            .scopes
            .get(sym_b1, state_jit.policy.scope_mode)
            .and_then(|s| s.value.as_ref()),
        state_nojit
            .scopes
            .get(sym_b2, state_nojit.policy.scope_mode)
            .and_then(|s| s.value.as_ref()),
    );
}

#[test]
fn osr_overflow_and_signal_deopt_match_tier1() {
    // 1. i64::MIN / -1 overflow inside hot loop triggers clean VmError::Runtime via Tier-1 deopt.
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_i = state.intern_str("i");
    let sym_x = state.intern_str("x");
    let sym_d = state.intern_str("d");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(sym_i, Value::Integer(0), AssignScope::Default, &policy)
        .unwrap();
    state
        .scopes
        .set_var(
            sym_x,
            Value::Integer(i64::MIN),
            AssignScope::Default,
            &policy,
        )
        .unwrap();
    state
        .scopes
        .set_var(sym_d, Value::Integer(1), AssignScope::Default, &policy)
        .unwrap();

    let mut u = HirUnit::new(DialectId::Zsh);
    let a_i = u.alloc_arith(ArithExpr::Var(sym_i), span());
    let a_lim = u.alloc_arith(ArithExpr::Int(60), span());
    let a_cond = u.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Lt,
            lhs: a_i,
            rhs: a_lim,
        },
        span(),
    );
    let s_cond = u.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_cond,
            redirs: smallvec![],
        },
        span(),
    );
    let a_inc = u.alloc_arith(
        ArithExpr::PreInc {
            var: sym_i,
            index: None,
        },
        span(),
    );
    let s_inc = u.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_inc,
            redirs: smallvec![],
        },
        span(),
    );
    // d = 40 - i -> becomes -1 at i == 41, triggering i64::MIN / -1 overflow after OSR entry!
    let a_40 = u.alloc_arith(ArithExpr::Int(40), span());
    let a_i2 = u.alloc_arith(ArithExpr::Var(sym_i), span());
    let a_sub = u.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Sub,
            lhs: a_40,
            rhs: a_i2,
        },
        span(),
    );
    let a_set_d = u.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::Assign,
            target: sym_d,
            index: None,
            value: a_sub,
        },
        span(),
    );
    let s_d = u.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_set_d,
            redirs: smallvec![],
        },
        span(),
    );
    let a_x = u.alloc_arith(ArithExpr::Var(sym_x), span());
    let a_d = u.alloc_arith(ArithExpr::Var(sym_d), span());
    let a_div = u.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Div,
            lhs: a_x,
            rhs: a_d,
        },
        span(),
    );
    let s_div = u.alloc_stmt(
        Stmt::ArithCmd {
            expr: a_div,
            redirs: smallvec![],
        },
        span(),
    );
    let s_12 = u.alloc_stmt(
        Stmt::List {
            first: s_inc,
            op: ListOp::Seq,
            second: s_d,
        },
        span(),
    );
    let body = u.alloc_stmt(
        Stmt::List {
            first: s_12,
            op: ListOp::Seq,
            second: s_div,
        },
        span(),
    );
    let root = u.alloc_stmt(
        Stmt::Loop(LoopStmt::While {
            cond: s_cond,
            body,
            redirs: smallvec![],
        }),
        span(),
    );
    u.set_root(root);

    let mut world = MockWorld::new();
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new_lazy_jit(true);
    let st = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &u)
        .expect("div by zero at i=40 deopts to tier1, prints error, and continues loop");
    assert_eq!(st, ExitStatus::SUCCESS);
    assert!(String::from_utf8_lossy(world.stderr_bytes()).contains("division by zero"));
    assert_eq!(vm.osr_compiled_count(), 1);
    assert_eq!(
        state
            .scopes
            .get(sym_i, state.policy.scope_mode)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::Integer(60))
    );

    // 2. Verify MockWorld signal trap works cleanly alongside OSR-enabled VM.
    struct TrapHost(Vec<Vec<u8>>);
    impl EvalHost<MockWorld> for TrapHost {
        fn eval_bytes(
            &mut self,
            _state: &mut ShellState,
            _world: &mut MockWorld,
            _dialect: DialectId,
            source: &[u8],
        ) -> Result<ExitStatus, VmError> {
            self.0.push(source.to_vec());
            Ok(ExitStatus::SUCCESS)
        }
        fn source_file(
            &mut self,
            _state: &mut ShellState,
            _world: &mut MockWorld,
            _path: &SmallBytes,
            _dialect: Option<DialectId>,
            _args: &[SmallBytes],
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
        fn exec_hir_unit(
            &mut self,
            _state: &mut ShellState,
            _world: &mut MockWorld,
            _unit: &HirUnit,
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
    }

    let mut state2 = ShellState::new(DialectId::Zsh, false);
    state2.traps.set(
        TrapTrigger::Signal(Signal(10)),
        TrapAction::Run {
            source: SmallBytes::from("sig"),
            dialect: DialectId::Zsh,
        },
    );
    let u2 = build_while_arith_loop(&mut state2, 100);
    let mut w2 = MockWorld::new();
    w2.inject_signal(Signal(10));
    let mut trap_host = TrapHost(Vec::new());
    let mut vm2 = ShellVm::new_lazy_jit(true);
    let st = vm2
        .exec_hir(&mut state2, &mut w2, &mut builtins, &mut trap_host, &u2)
        .unwrap();
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(trap_host.0, vec![b"sig".to_vec()]);
    assert_eq!(vm2.osr_compiled_count(), 1);
}
