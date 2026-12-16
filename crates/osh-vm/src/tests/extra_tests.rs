//! Additional tests for C-for/while/break/continue, pathname globbing, and 126/127 exit codes.

use osh_core::{DialectId, ExitStatus, NulFreeBytes, SmallBytes};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, FlowControl, GlobPart, HirUnit, ListOp, LoopStmt,
    SimpleCmd, Stmt, WordExpr, WordPart,
};
use osh_state::{ShellState, Value};
use osh_sys::{MockWorld, OsWorld};
use smallvec::smallvec;

use crate::tests::{TestBuiltins, lit_word, span};
use crate::traits::NoopEvalHost;
use crate::vm::ShellVm;

#[test]
fn cfor_break_continue_pathname_glob_and_not_found_status() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_i = state.intern_str("i");
    let sym_acc = state.intern_str("acc");

    // for (( i = 0; i < 10; i++ )); do
    //   if (( i == 3 )); then continue; fi
    //   if (( i == 6 )); then break; fi
    //   (( acc += i ))
    // done
    // Expected acc = 0 + 1 + 2 + 4 + 5 = 12.
    let mut unit = HirUnit::new(DialectId::Zsh);
    let a0 = unit.alloc_arith(ArithExpr::Int(0), span());
    let init = unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::Assign,
            target: sym_i,
            index: None,
            value: a0,
        },
        span(),
    );
    let vi = unit.alloc_arith(ArithExpr::Var(sym_i), span());
    let a10 = unit.alloc_arith(ArithExpr::Int(10), span());
    let cond = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Lt,
            lhs: vi,
            rhs: a10,
        },
        span(),
    );
    let step = unit.alloc_arith(
        ArithExpr::PostInc {
            var: sym_i,
            index: None,
        },
        span(),
    );

    let a3 = unit.alloc_arith(ArithExpr::Int(3), span());
    let eq3 = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Eq,
            lhs: vi,
            rhs: a3,
        },
        span(),
    );
    let c_eq3 = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: eq3,
            redirs: smallvec![],
        },
        span(),
    );
    let s_cont = unit.alloc_stmt(Stmt::Flow(FlowControl::Continue(None)), span());
    let if_cont = unit.alloc_stmt(
        Stmt::If {
            branches: smallvec![(c_eq3, s_cont)],
            else_body: None,
            redirs: smallvec![],
        },
        span(),
    );

    let a6 = unit.alloc_arith(ArithExpr::Int(6), span());
    let eq6 = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Eq,
            lhs: vi,
            rhs: a6,
        },
        span(),
    );
    let c_eq6 = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: eq6,
            redirs: smallvec![],
        },
        span(),
    );
    let s_brk = unit.alloc_stmt(Stmt::Flow(FlowControl::Break(None)), span());
    let if_brk = unit.alloc_stmt(
        Stmt::If {
            branches: smallvec![(c_eq6, s_brk)],
            else_body: None,
            redirs: smallvec![],
        },
        span(),
    );

    let add_acc = unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: sym_acc,
            index: None,
            value: vi,
        },
        span(),
    );
    let s_add = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: add_acc,
            redirs: smallvec![],
        },
        span(),
    );

    let b1 = unit.alloc_stmt(
        Stmt::List {
            first: if_cont,
            op: ListOp::Seq,
            second: if_brk,
        },
        span(),
    );
    let body = unit.alloc_stmt(
        Stmt::List {
            first: b1,
            op: ListOp::Seq,
            second: s_add,
        },
        span(),
    );
    let cfor = unit.alloc_stmt(
        Stmt::Loop(LoopStmt::CFor {
            init: Some(init),
            cond: Some(cond),
            step: Some(step),
            body,
            redirs: smallvec![],
        }),
        span(),
    );
    unit.set_root(cfor);

    let mut world = MockWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();
    assert_eq!(
        state
            .scopes
            .get(sym_acc, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Integer(12))
    );

    // Pathname globbing via MockWorld: echo *.rs
    world.add_dir("/src");
    world.add_file("/src/a.rs", b"");
    world.add_file("/src/b.rs", b"");
    world.add_file("/src/c.txt", b"");
    world.chdir(&NulFreeBytes::new("/src").unwrap()).unwrap();

    let mut gunit = HirUnit::new(DialectId::Zsh);
    let w_echo = lit_word(&mut gunit, "echo");
    let w_glob = gunit.alloc_word(
        WordExpr {
            parts: smallvec![
                WordPart::Glob(GlobPart::Star),
                WordPart::Literal {
                    bytes: SmallBytes::from(".rs"),
                    quoted: false,
                },
            ],
            concat_override: None,
        },
        span(),
    );
    let groot = gunit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_echo, w_glob],
            redirs: smallvec![],
        }),
        span(),
    );
    gunit.set_root(groot);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &gunit)
        .unwrap();
    assert_eq!(world.stdout_bytes(), b"a.rs b.rs\n");

    // Non-existent command sets exit status 127 cleanly.
    let mut nf_unit = HirUnit::new(DialectId::Zsh);
    let w_missing = lit_word(&mut nf_unit, "definitely_missing_cmd_xyz");
    let nf_root = nf_unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_missing],
            redirs: smallvec![],
        }),
        span(),
    );
    nf_unit.set_root(nf_root);
    let status = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &nf_unit)
        .unwrap();
    assert_eq!(status, ExitStatus::NOT_FOUND);
}
