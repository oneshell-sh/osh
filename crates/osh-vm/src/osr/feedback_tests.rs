//! ShellVm-level integration tests for feedback-guided retry and blacklisting.

use std::sync::Arc;

use osh_core::{DialectId, SmallBytes, SourceId, Span};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, HirUnit, LoopStmt, SimpleCmd, Stmt, WordExpr, WordPart,
};
use osh_jit::JitExitCode;
use osh_jit::osr::feedback::{
    BailoutFeedback, MAX_FRUITLESS_BEFORE_BLACKLIST, MAX_FRUITLESS_BEFORE_RETRY,
};
use osh_jit::osr::func_lower::DEOPT_FALLBACK_ID;
use osh_state::{FunctionEntry, ShellState};
use smallvec::smallvec;

use crate::bytecode::compile_hir;
use crate::osr::native::CodeSettings;
use crate::osr::runtime::{self, JitSlotTarget};
use crate::vm::ShellVm;

fn sp() -> Span {
    Span::new(SourceId(0), 0, 1)
}

#[test]
fn non_actionable_loop_bailout_blacklists_without_recompile() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let i_sym = Arc::make_mut(&mut state.core.interner).intern(b"i");
    let mut u = HirUnit::new(DialectId::Zsh);
    let iv = u.alloc_arith(ArithExpr::Var(i_sym), sp());
    let lim = u.alloc_arith(ArithExpr::Int(100), sp());
    let cond = u.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Lt,
            lhs: iv,
            rhs: lim,
        },
        sp(),
    );
    let one = u.alloc_arith(ArithExpr::Int(1), sp());
    let inc = u.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: i_sym,
            index: None,
            value: one,
        },
        sp(),
    );
    let body = u.alloc_stmt(
        Stmt::ArithCmd {
            expr: inc,
            redirs: smallvec![],
        },
        sp(),
    );
    let cond_stmt = u.alloc_stmt(
        Stmt::ArithCmd {
            expr: cond,
            redirs: smallvec![],
        },
        sp(),
    );
    let lp = u.alloc_stmt(
        Stmt::Loop(LoopStmt::While {
            cond: cond_stmt,
            body,
            redirs: smallvec![],
        }),
        sp(),
    );
    u.set_root(lp);
    let chunk = compile_hir(Arc::new(u)).expect("compile loop");
    let mut vm = ShellVm::new_lazy_jit(true);
    let settings = CodeSettings::of(&state);
    let slot_target = JitSlotTarget::Osr(Arc::downgrade(&chunk.loop_slots[0].osr));
    let compiled = vm
        .compile_osr_loop(
            &chunk,
            0,
            &state,
            settings,
            BailoutFeedback::default(),
            1,
            slot_target,
        )
        .expect("loop compiles");
    assert_eq!(compiled.compile_count, 1);

    let next = vm.handle_loop_bailout(
        &chunk,
        0,
        &state,
        settings,
        &compiled,
        JitExitCode::DeoptRuntimeError,
        0,
    );
    assert!(next.is_none());
    assert_eq!(compiled.compile_count, 1);
    assert!(!compiled.feedback.deopted_once);

    let should_blacklist = |fruitless: u32| {
        (compiled.feedback.deopted_once && fruitless >= MAX_FRUITLESS_BEFORE_RETRY)
            || fruitless >= MAX_FRUITLESS_BEFORE_BLACKLIST
    };
    assert!(!should_blacklist(MAX_FRUITLESS_BEFORE_RETRY));
    assert!(!should_blacklist(MAX_FRUITLESS_BEFORE_BLACKLIST - 1));
    assert!(should_blacklist(MAX_FRUITLESS_BEFORE_BLACKLIST));
}

#[test]
fn func_bailout_recompiles_once_with_no_inlining_then_blacklists() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let helper_sym = Arc::make_mut(&mut state.core.interner).intern(b"helper");
    let outer_sym = Arc::make_mut(&mut state.core.interner).intern(b"outer");
    let x_sym = Arc::make_mut(&mut state.core.interner).intern(b"x");

    let mut hu = HirUnit::new(DialectId::Zsh);
    let one = hu.alloc_arith(ArithExpr::Int(1), sp());
    let h_inc = hu.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: x_sym,
            index: None,
            value: one,
        },
        sp(),
    );
    let h_root = hu.alloc_stmt(
        Stmt::ArithCmd {
            expr: h_inc,
            redirs: smallvec![],
        },
        sp(),
    );
    hu.set_root(h_root);
    let h_entry = FunctionEntry::new_loaded(
        1,
        helper_sym,
        DialectId::Zsh,
        Arc::new(hu),
        h_root,
        None,
        sp(),
        None,
    );
    Arc::make_mut(&mut state.core.functions).insert_entry(helper_sym, Arc::new(h_entry));

    let mut ou = HirUnit::new(DialectId::Zsh);
    let xv = ou.alloc_arith(ArithExpr::Var(x_sym), sp());
    let zero = ou.alloc_arith(ArithExpr::Int(0), sp());
    let cond_e = ou.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Lt,
            lhs: xv,
            rhs: zero,
        },
        sp(),
    );
    let cond_s = ou.alloc_stmt(
        Stmt::ArithCmd {
            expr: cond_e,
            redirs: smallvec![],
        },
        sp(),
    );
    let helper_w = ou.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Literal {
                bytes: SmallBytes::from_slice(b"helper"),
                quoted: false,
            }],
            concat_override: None,
        },
        sp(),
    );
    let call_s = ou.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![helper_w],
            redirs: smallvec![],
        }),
        sp(),
    );
    let two = ou.alloc_arith(ArithExpr::Int(2), sp());
    let else_inc = ou.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: x_sym,
            index: None,
            value: two,
        },
        sp(),
    );
    let else_s = ou.alloc_stmt(
        Stmt::ArithCmd {
            expr: else_inc,
            redirs: smallvec![],
        },
        sp(),
    );
    let o_root = ou.alloc_stmt(
        Stmt::If {
            branches: smallvec![(cond_s, call_s)],
            else_body: Some(else_s),
            redirs: smallvec![],
        },
        sp(),
    );
    ou.set_root(o_root);
    let o_entry = FunctionEntry::new_loaded(
        2,
        outer_sym,
        DialectId::Zsh,
        Arc::new(ou),
        o_root,
        None,
        sp(),
        None,
    );

    let mut vm = ShellVm::new_lazy_jit(true);
    let settings = CodeSettings::of(&state);
    let slot_target = JitSlotTarget::Func;
    let compiled = vm
        .compile_jit_function(
            &o_entry,
            &state,
            settings,
            BailoutFeedback::default(),
            1,
            slot_target,
        )
        .expect("outer compiles");
    assert_eq!(compiled.compile_count, 1);
    assert!(!compiled.layout.inlined_funcs.is_empty());

    let retry = vm.handle_func_bailout(
        &o_entry,
        &state,
        settings,
        &compiled,
        JitExitCode::DeoptScopeEpochChanged,
        DEOPT_FALLBACK_ID,
    );
    let Some(runtime::FuncJitSlot::Compiled(recompiled)) = retry else {
        panic!("expected feedback-guided recompile, got {retry:?}");
    };
    assert_eq!(recompiled.compile_count, 2);
    assert!(recompiled.feedback.no_inlining);
    assert!(recompiled.feedback.deopted_once);
    assert!(recompiled.layout.inlined_funcs.is_empty());

    let final_retry = vm.handle_func_bailout(
        &o_entry,
        &state,
        settings,
        &recompiled,
        JitExitCode::DeoptScopeEpochChanged,
        DEOPT_FALLBACK_ID,
    );
    assert!(final_retry.is_none());
    assert!(recompiled.feedback.deopted_once);
}
