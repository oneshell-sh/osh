//! Deterministic `MockWorld` control-flow, unwind, pipeline, trap, JIT, and recursion tests.

use osh_core::{DialectId, ExitStatus, Signal, SmallBytes};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, AssignRhs, AssignScope, AssignTarget, Assignment,
    CaseArm, CaseTerminator, FlowControl, FuncDefAttrs, HereDocBody, HirUnit, ListOp, LoopStmt,
    OpenMode, ParamExpand, ParamTarget, Redir, RedirFd, RedirKind, SimpleCmd, SpecialParam, Stmt,
    WordExpr, WordPart,
};
use osh_jit_forge::{ForgeJitBackend, JitOptTier};
use osh_mir::MirBuilder;
use osh_state::{ShellState, TrapAction, TrapTrigger, Value};
use osh_sys::{MockWorld, SigDisp, SignalOps};
use smallvec::smallvec;

use crate::error::VmError;
use crate::tests::{TestBuiltins, lit_word, simple_words, span};
use crate::traits::{EvalHost, NoopBuiltins, NoopEvalHost};
use crate::vm::ShellVm;

#[test]
fn loops_case_fallthrough_heredoc_and_fd_restoration() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_item = state.intern_str("item");
    let sym_cnt = state.intern_str("cnt");

    let mut unit = HirUnit::new(DialectId::Zsh);
    // repeat 3 { (( cnt += 1 )) }
    let w3 = lit_word(&mut unit, "3");
    let a1 = unit.alloc_arith(ArithExpr::Int(1), span());
    let inc = unit.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::AddAssign,
            target: sym_cnt,
            index: None,
            value: a1,
        },
        span(),
    );
    let rep_body = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: inc,
            redirs: smallvec![],
        },
        span(),
    );
    let s_repeat = unit.alloc_stmt(
        Stmt::Loop(LoopStmt::Repeat {
            count: w3,
            body: rep_body,
            redirs: smallvec![],
        }),
        span(),
    );

    // case "ab" in a*) echo hit1 ;& b*) echo hit2 ;; esac > /out.txt
    let w_ab = lit_word(&mut unit, "ab");
    let pat_a = lit_word(&mut unit, "a*");
    let pat_b = lit_word(&mut unit, "b*");
    let b1 = simple_words(&mut unit, &["echo", "hit1"]);
    let b2 = simple_words(&mut unit, &["echo", "hit2"]);
    let out_w = lit_word(&mut unit, "/out.txt");
    let r_out = unit.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::File {
                mode: OpenMode::Write,
                target: out_w,
            },
        },
        span(),
    );
    let s_case = unit.alloc_stmt(
        Stmt::Case {
            scrutinee: w_ab,
            arms: vec![
                CaseArm {
                    patterns: smallvec![pat_a],
                    is_group: false,
                    body: b1,
                    terminator: CaseTerminator::Fallthrough,
                },
                CaseArm {
                    patterns: smallvec![pat_b],
                    is_group: false,
                    body: b2,
                    terminator: CaseTerminator::Break,
                },
            ],
            redirs: smallvec![r_out],
        },
        span(),
    );

    // cat <<-EOF  (strip tabs -> restored STDOUT receives it)
    let r_hd = unit.alloc_redir(
        Redir {
            fd: RedirFd::Default,
            kind: RedirKind::HereDoc {
                strip_tabs: true,
                delimiter: SmallBytes::from("EOF"),
                body: HereDocBody::Literal(SmallBytes::from("\thello\n\t\tworld\n")),
            },
        },
        span(),
    );
    let w_cat = lit_word(&mut unit, "cat");
    let s_hd = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![w_cat],
            redirs: smallvec![r_hd],
        }),
        span(),
    );

    // for item in x y; do echo $item; done
    let wx = lit_word(&mut unit, "x");
    let wy = lit_word(&mut unit, "y");
    let w_echo = lit_word(&mut unit, "echo");
    let w_var = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand::named(sym_item)))],
            concat_override: None,
        },
        span(),
    );
    let f_body = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![w_echo, w_var],
            redirs: smallvec![],
        }),
        span(),
    );
    let s_for = unit.alloc_stmt(
        Stmt::Loop(LoopStmt::ForIn {
            var: sym_item,
            items: Some(smallvec![wx, wy]),
            body: f_body,
            redirs: smallvec![],
        }),
        span(),
    );

    let l1 = unit.alloc_stmt(
        Stmt::List {
            first: s_repeat,
            op: ListOp::Seq,
            second: s_case,
        },
        span(),
    );
    let l2 = unit.alloc_stmt(
        Stmt::List {
            first: l1,
            op: ListOp::Seq,
            second: s_hd,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::List {
            first: l2,
            op: ListOp::Seq,
            second: s_for,
        },
        span(),
    );
    unit.set_root(root);

    let mut world = MockWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();

    assert_eq!(
        state
            .scopes
            .get(sym_cnt, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Integer(3))
    );
    assert_eq!(
        world.virtual_file("/out.txt"),
        Some(b"hit1\nhit2\n".as_slice())
    );
    // STDOUT was properly restored after `case > /out.txt`, so heredoc + for loop went to STDOUT.
    assert_eq!(world.stdout_bytes(), b"hello\nworld\nx\ny\n");
}

#[test]
fn try_always_unwind_and_local_options_and_subshell_isolation() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    assert!(!state.policy.word_split_default);

    let mut unit = HirUnit::new(DialectId::Zsh);
    // fn f() { setopt localoptions shwordsplit; { return 7 } always { echo cleanup } }
    let w_fn_name = lit_word(&mut unit, "f");
    let s_opt = simple_words(&mut unit, &["setopt", "localoptions", "shwordsplit"]);
    let w7 = lit_word(&mut unit, "7");
    let s_ret = unit.alloc_stmt(Stmt::Flow(FlowControl::Return(Some(w7))), span());
    let s_always_body = simple_words(&mut unit, &["echo", "cleanup"]);
    let s_try = unit.alloc_stmt(
        Stmt::TryAlways {
            try_body: s_ret,
            always_body: s_always_body,
        },
        span(),
    );
    let fn_body = unit.alloc_stmt(
        Stmt::List {
            first: s_opt,
            op: ListOp::Seq,
            second: s_try,
        },
        span(),
    );
    let s_def = unit.alloc_stmt(
        Stmt::FuncDef {
            names: smallvec![w_fn_name],
            body: fn_body,
            attrs: FuncDefAttrs::default(),
        },
        span(),
    );
    let s_call = simple_words(&mut unit, &["f"]);
    // Subshell mutation must NOT leak to parent: ( secret=inside )
    let sym_secret = state.intern_str("secret");
    let w_inside = lit_word(&mut unit, "inside");
    let sub_assign = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(sym_secret),
                append: false,
                rhs: AssignRhs::Scalar(w_inside),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );
    let s_subshell = unit.alloc_stmt(
        Stmt::Subshell {
            body: sub_assign,
            redirs: smallvec![],
        },
        span(),
    );
    // Capture $? after `f` into `rc`.
    let sym_rc = state.intern_str("rc");
    let w_status = unit.alloc_word(
        WordExpr {
            parts: smallvec![WordPart::Param(Box::new(ParamExpand {
                target: ParamTarget::Special(SpecialParam::Status),
                ..ParamExpand::named(sym_rc)
            }))],
            concat_override: None,
        },
        span(),
    );
    let s_save_rc = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(sym_rc),
                append: false,
                rhs: AssignRhs::Scalar(w_status),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );

    let l1 = unit.alloc_stmt(
        Stmt::List {
            first: s_def,
            op: ListOp::Seq,
            second: s_call,
        },
        span(),
    );
    let l2 = unit.alloc_stmt(
        Stmt::List {
            first: l1,
            op: ListOp::Seq,
            second: s_save_rc,
        },
        span(),
    );
    let root = unit.alloc_stmt(
        Stmt::List {
            first: l2,
            op: ListOp::Seq,
            second: s_subshell,
        },
        span(),
    );
    unit.set_root(root);

    let mut world = MockWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();

    assert_eq!(world.stdout_bytes(), b"cleanup\n");
    assert_eq!(
        state
            .scopes
            .get(sym_rc, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Scalar(SmallBytes::from("7")))
    );
    // LOCAL_OPTIONS restored SH_WORD_SPLIT back to false on function exit.
    assert!(!state.policy.word_split_default);
    // Subshell variable did not leak to parent.
    assert!(
        state
            .scopes
            .get(sym_secret, state.policy.scope_mode)
            .is_none()
    );
}

#[test]
fn mock_pipeline_lastpipe_and_signal_traps_and_jit_hook() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut builtins = TestBuiltins;

    // 1. Pipeline with lastpipe: `echo piped-ok | read_into captured`
    let mut unit = HirUnit::new(DialectId::Zsh);
    let st1 = simple_words(&mut unit, &["echo", "piped-ok"]);
    let st2 = simple_words(&mut unit, &["read_into", "captured"]);
    let pipe = unit.alloc_stmt(
        Stmt::Pipeline {
            stages: smallvec![st1, st2],
            pipe_stderr: smallvec![false, false],
            negated: false,
            timed: None,
        },
        span(),
    );
    unit.set_root(pipe);

    let mut host = NoopEvalHost;
    let jit = ForgeJitBackend::new().expect("supported host ISA");
    let mut vm = ShellVm::new(Some(Box::new(jit)));
    assert!(vm.has_jit());
    vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
        .unwrap();
    let sym_cap = state.intern_str("captured");
    assert_eq!(
        state
            .scopes
            .get(sym_cap, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Scalar(SmallBytes::from("piped-ok")))
    );
    assert_eq!(
        state.pipestatus,
        vec![ExitStatus::SUCCESS, ExitStatus::SUCCESS]
    );

    // 2. Verify JIT backend hook compiles a MIR function cleanly through ShellVm.
    let mut mb = MirBuilder::new(None, DialectId::Zsh);
    let bb = mb.create_block();
    mb.switch_to_block(bb);
    let one = mb.const_int(1, span());
    let st = mb.int_to_status(one, span());
    mb.ret(st);
    let mir = mb.build_verified().unwrap();
    let compiled = vm
        .compile_mir_jit(1, &mir, JitOptTier::FastOsr)
        .unwrap()
        .expect("JIT attached");
    assert!(compiled.code_bytes() > 0);

    // 3. Signal trap polling at safepoints.
    struct TrapHost(bool);
    impl EvalHost<MockWorld> for TrapHost {
        fn eval_bytes(
            &mut self,
            _s: &mut ShellState,
            _w: &mut MockWorld,
            _d: DialectId,
            source: &[u8],
        ) -> Result<ExitStatus, VmError> {
            assert_eq!(source, b"on_usr1");
            self.0 = true;
            Ok(ExitStatus::SUCCESS)
        }
        fn source_file(
            &mut self,
            _s: &mut ShellState,
            _w: &mut MockWorld,
            _p: &SmallBytes,
            _d: Option<DialectId>,
            _a: &[SmallBytes],
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
        fn exec_hir_unit(
            &mut self,
            _s: &mut ShellState,
            _w: &mut MockWorld,
            _u: &HirUnit,
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
    }

    let sig = Signal::USR1;
    world.set_signal_disposition(sig, SigDisp::Catch).unwrap();
    state.traps.set(
        TrapTrigger::Signal(sig),
        TrapAction::Run {
            source: SmallBytes::from("on_usr1"),
            dialect: DialectId::Zsh,
        },
    );
    world.inject_signal(sig);

    let mut trap_unit = HirUnit::new(DialectId::Zsh);
    let a = trap_unit.alloc_stmt(Stmt::Empty, span());
    let b = trap_unit.alloc_stmt(Stmt::Empty, span());
    let seq = trap_unit.alloc_stmt(
        Stmt::List {
            first: a,
            op: ListOp::Seq,
            second: b,
        },
        span(),
    );
    trap_unit.set_root(seq);
    let mut thost = TrapHost(false);
    vm.exec_hir(
        &mut state,
        &mut world,
        &mut builtins,
        &mut thost,
        &trap_unit,
    )
    .unwrap();
    assert!(thost.0);
}

#[test]
fn recursive_shell_function_2000_deep_on_default_stack() {
    // Runs a 2,000-deep recursive shell function on the default thread stack without
    // Rust call-stack recursion:
    //   rec() { (( n > 0 )) && { (( n -= 1 )); (( sum += 1 )); rec } }
    //   n=2000; sum=0; rec
    let mut state = ShellState::new(DialectId::Zsh, false);
    state.max_call_depth = 2500;
    let sym_n = state.intern_str("n");
    let sym_sum = state.intern_str("sum");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(sym_n, Value::Integer(2000), AssignScope::Default, &policy)
        .unwrap();
    state
        .scopes
        .set_var(sym_sum, Value::Integer(0), AssignScope::Default, &policy)
        .unwrap();

    let mut unit = HirUnit::new(DialectId::Zsh);
    let vn = unit.alloc_arith(ArithExpr::Var(sym_n), span());
    let z0 = unit.alloc_arith(ArithExpr::Int(0), span());
    let gt0 = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Gt,
            lhs: vn,
            rhs: z0,
        },
        span(),
    );
    let s_cond = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: gt0,
            redirs: smallvec![],
        },
        span(),
    );
    let dec_n = unit.alloc_arith(
        ArithExpr::PreDec {
            var: sym_n,
            index: None,
        },
        span(),
    );
    let s_dec = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: dec_n,
            redirs: smallvec![],
        },
        span(),
    );
    let inc_sum = unit.alloc_arith(
        ArithExpr::PreInc {
            var: sym_sum,
            index: None,
        },
        span(),
    );
    let s_inc = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: inc_sum,
            redirs: smallvec![],
        },
        span(),
    );
    let s_recurse = simple_words(&mut unit, &["rec"]);
    let step1 = unit.alloc_stmt(
        Stmt::List {
            first: s_dec,
            op: ListOp::Seq,
            second: s_inc,
        },
        span(),
    );
    let step2 = unit.alloc_stmt(
        Stmt::List {
            first: step1,
            op: ListOp::Seq,
            second: s_recurse,
        },
        span(),
    );
    let fn_body = unit.alloc_stmt(
        Stmt::If {
            branches: smallvec![(s_cond, step2)],
            else_body: None,
            redirs: smallvec![],
        },
        span(),
    );
    let w_rec = lit_word(&mut unit, "rec");
    let s_def = unit.alloc_stmt(
        Stmt::FuncDef {
            names: smallvec![w_rec],
            body: fn_body,
            attrs: FuncDefAttrs::default(),
        },
        span(),
    );
    let s_call = simple_words(&mut unit, &["rec"]);
    let root = unit.alloc_stmt(
        Stmt::List {
            first: s_def,
            op: ListOp::Seq,
            second: s_call,
        },
        span(),
    );
    unit.set_root(root);

    let mut world = MockWorld::new();
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    assert_eq!(
        vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit)
            .unwrap(),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        state
            .scopes
            .get(sym_n, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Integer(0))
    );
    assert_eq!(
        state
            .scopes
            .get(sym_sum, state.policy.scope_mode)
            .unwrap()
            .value,
        Some(Value::Integer(2000))
    );
}

#[test]
fn last_err_aborted_is_isolated_per_shell_vm() {
    let mut vm_a = ShellVm::new(None);
    let vm_b = ShellVm::new(None);
    assert!(!vm_a.last_err_aborted);
    assert!(!vm_b.last_err_aborted);

    vm_a.last_err_aborted = true;
    assert!(vm_a.last_err_aborted);
    assert!(!vm_b.last_err_aborted);

    // A `try { ... } always { ... }` runtime error in `vm_a` must not leak into `vm_b`.
    let mut unit = HirUnit::new(DialectId::Zsh);
    let mut state = ShellState::new(DialectId::Zsh, false);
    let ro = state.intern_str("RO");
    state
        .scopes
        .declare_local(
            ro,
            Some(Value::Scalar("init".into())),
            osh_state::VarFlags::READONLY,
        )
        .unwrap();
    let w_boom = lit_word(&mut unit, "boom");
    let assign = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(ro),
                append: false,
                rhs: AssignRhs::Scalar(w_boom),
            }],
            args: smallvec![],
            redirs: smallvec![],
        }),
        span(),
    );
    let always_body = unit.alloc_stmt(Stmt::Empty, span());
    let root = unit.alloc_stmt(
        Stmt::TryAlways {
            try_body: assign,
            always_body,
        },
        span(),
    );
    unit.set_root(root);

    let mut world = MockWorld::new();
    let mut builtins = NoopBuiltins;
    let mut host = NoopEvalHost;
    vm_a.last_err_aborted = false;
    let _ = vm_a.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit);
    assert!(vm_a.last_err_aborted);
    assert!(!vm_b.last_err_aborted);
}
