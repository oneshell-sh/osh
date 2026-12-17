//! Additional tests for C-for/while/break/continue, pathname globbing, 126/127 exit codes,
//! and in-place subscript/append assignment semantics.

use osh_core::{DialectId, ExitStatus, NulFreeBytes, ScopeLookupMode, SmallBytes};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArrayInitItem, AssignRhs, AssignScope, AssignTarget,
    Assignment, FlowControl, GlobPart, HirUnit, ListOp, LoopStmt, SimpleCmd, Stmt, WordExpr,
    WordPart,
};
use osh_state::{ShellState, Value, VarFlags};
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

#[test]
fn in_place_subscript_append_readonly_and_local_shadowing() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut builtins = TestBuiltins;
    let mut host = NoopEvalHost;
    let mut vm = ShellVm::new(None);
    let policy = state.policy.clone();

    let sym_comps = state.intern_str("_comps");
    let sym_arr = state.intern_str("arr");
    let sym_assoc = state.intern_str("assoc");
    let sym_fn = state.intern_str("shadow_fn");

    let run_unit = |state: &mut ShellState,
                    world: &mut MockWorld,
                    builtins: &mut TestBuiltins,
                    host: &mut NoopEvalHost,
                    vm: &mut ShellVm,
                    assign: Assignment,
                    mut unit: HirUnit| {
        let root = unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: smallvec![assign],
                args: smallvec![],
                redirs: smallvec![],
            }),
            span(),
        );
        unit.set_root(root);
        vm.exec_hir(state, world, builtins, host, &unit)
    };

    let sub_scalar = |var, key: &str, val: &str, append: bool, scope: AssignScope| {
        let mut unit = HirUnit::new(DialectId::Zsh);
        let index = lit_word(&mut unit, key);
        let rhs = AssignRhs::Scalar(lit_word(&mut unit, val));
        (
            Assignment {
                target: AssignTarget::Subscript { var, index },
                rhs,
                append,
                scope,
            },
            unit,
        )
    };

    let var_array = |var, vals: &[&str], append: bool, scope: AssignScope| {
        let mut unit = HirUnit::new(DialectId::Zsh);
        let items = vals
            .iter()
            .map(|s| ArrayInitItem::Value(lit_word(&mut unit, s)))
            .collect();
        (
            Assignment {
                target: AssignTarget::Var(var),
                rhs: AssignRhs::Array(items),
                append,
                scope,
            },
            unit,
        )
    };

    // `_comps[git]=_git`, `_comps[ls]=_ls`, `_comps[git]+=2`, plus invalid slice rollback.
    state
        .scopes
        .set_var(
            sym_comps,
            Value::AssocArray(Box::default()),
            AssignScope::Assoc,
            &policy,
        )
        .unwrap();
    for (k, v, append) in [
        ("git", "_git", false),
        ("ls", "_ls", false),
        ("git", "2", true),
    ] {
        let (a, u) = sub_scalar(sym_comps, k, v, append, AssignScope::Default);
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u,
        )
        .unwrap();
    }
    let (a, u) = sub_scalar(sym_comps, "(I)foo", "bar", false, AssignScope::Default);
    assert!(
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u
        )
        .is_err()
    );
    let comps_val = state
        .scopes
        .get(sym_comps, ScopeLookupMode::Dynamic)
        .and_then(|s| s.value.as_ref())
        .unwrap();
    assert_eq!(comps_val.len_elements(), 2);
    assert_eq!(comps_val.get_assoc(b"git"), Some(SmallBytes::from("_git2")));
    assert_eq!(comps_val.get_assoc(b"ls"), Some(SmallBytes::from("_ls")));

    // `arr=(a b)`, `arr[2]=B`, `arr[2]+=!`, `arr+=(c d)`, `arr+=e`, plus invalid `arr[0]=bad`.
    state
        .scopes
        .set_var(
            sym_arr,
            Value::DenseArray(vec![SmallBytes::from("a"), SmallBytes::from("b")]),
            AssignScope::Array,
            &policy,
        )
        .unwrap();
    for (idx, val, append) in [("2", "B", false), ("2", "!", true)] {
        let (a, u) = sub_scalar(sym_arr, idx, val, append, AssignScope::Default);
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u,
        )
        .unwrap();
    }
    let (a, u) = var_array(sym_arr, &["c", "d"], true, AssignScope::Default);
    run_unit(
        &mut state,
        &mut world,
        &mut builtins,
        &mut host,
        &mut vm,
        a,
        u,
    )
    .unwrap();
    {
        let mut unit = HirUnit::new(DialectId::Zsh);
        let w_e = lit_word(&mut unit, "e");
        let a = Assignment {
            target: AssignTarget::Var(sym_arr),
            rhs: AssignRhs::Scalar(w_e),
            append: true,
            scope: AssignScope::Default,
        };
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            unit,
        )
        .unwrap();
    }
    let (a, u) = sub_scalar(sym_arr, "0", "bad", false, AssignScope::Default);
    assert!(
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u
        )
        .is_err()
    );
    assert_eq!(
        state
            .scopes
            .get(sym_arr, ScopeLookupMode::Dynamic)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::DenseArray(vec![
            "a".into(),
            "B!".into(),
            "c".into(),
            "d".into(),
            "e".into(),
        ]))
    );

    // `assoc+=(k1 v1 k2 v2)`, `assoc+=([k1]+=x [k3]=v3)`, plus odd-pair rollback.
    state
        .scopes
        .set_var(
            sym_assoc,
            Value::AssocArray(Box::default()),
            AssignScope::Assoc,
            &policy,
        )
        .unwrap();
    let (a, u) = var_array(
        sym_assoc,
        &["k1", "v1", "k2", "v2"],
        true,
        AssignScope::Default,
    );
    run_unit(
        &mut state,
        &mut world,
        &mut builtins,
        &mut host,
        &mut vm,
        a,
        u,
    )
    .unwrap();
    {
        let mut unit = HirUnit::new(DialectId::Zsh);
        let k1 = lit_word(&mut unit, "k1");
        let vx = lit_word(&mut unit, "x");
        let k3 = lit_word(&mut unit, "k3");
        let v3 = lit_word(&mut unit, "v3");
        let a = Assignment {
            target: AssignTarget::Var(sym_assoc),
            rhs: AssignRhs::Array(smallvec![
                ArrayInitItem::Keyed {
                    key: k1,
                    value: vx,
                    append: true,
                },
                ArrayInitItem::Keyed {
                    key: k3,
                    value: v3,
                    append: false,
                },
            ]),
            append: true,
            scope: AssignScope::Default,
        };
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            unit,
        )
        .unwrap();
    }
    let (a, u) = var_array(sym_assoc, &["odd_only"], true, AssignScope::Default);
    assert!(
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u
        )
        .is_err()
    );
    let assoc_val = state
        .scopes
        .get(sym_assoc, ScopeLookupMode::Dynamic)
        .and_then(|s| s.value.as_ref())
        .unwrap();
    assert_eq!(assoc_val.len_elements(), 3);
    assert_eq!(assoc_val.get_assoc(b"k1"), Some(SmallBytes::from("v1x")));
    assert_eq!(assoc_val.get_assoc(b"k2"), Some(SmallBytes::from("v2")));
    assert_eq!(assoc_val.get_assoc(b"k3"), Some(SmallBytes::from("v3")));

    // Local shadowing must not mutate outer frame arrays or assoc maps.
    state.push_function_frame(sym_fn, DialectId::Zsh, vec![]);
    let (a, u) = var_array(sym_arr, &["local_only"], true, AssignScope::Local);
    run_unit(
        &mut state,
        &mut world,
        &mut builtins,
        &mut host,
        &mut vm,
        a,
        u,
    )
    .unwrap();
    let (a, u) = sub_scalar(sym_assoc, "k_local", "v_local", false, AssignScope::Local);
    run_unit(
        &mut state,
        &mut world,
        &mut builtins,
        &mut host,
        &mut vm,
        a,
        u,
    )
    .unwrap();
    assert_eq!(
        state
            .scopes
            .get(sym_arr, ScopeLookupMode::Dynamic)
            .and_then(|s| s.value.as_ref())
            .map(Value::len_elements),
        Some(6)
    );
    assert_eq!(
        state
            .scopes
            .get(sym_assoc, ScopeLookupMode::Dynamic)
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(b"k_local")),
        Some(SmallBytes::from("v_local"))
    );
    state.pop_function_frame();
    assert_eq!(
        state
            .scopes
            .get(sym_arr, ScopeLookupMode::Dynamic)
            .and_then(|s| s.value.as_ref())
            .map(Value::len_elements),
        Some(5)
    );
    assert_eq!(
        state
            .scopes
            .get(sym_assoc, ScopeLookupMode::Dynamic)
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(b"k_local")),
        None
    );

    // Readonly error preservation across subscript and append mutations.
    state
        .scopes
        .declare_local(sym_arr, None, VarFlags::READONLY)
        .unwrap();
    state
        .scopes
        .declare_local(sym_assoc, None, VarFlags::READONLY)
        .unwrap();
    let (a, u) = sub_scalar(sym_arr, "1", "nope", false, AssignScope::Default);
    assert!(
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u
        )
        .is_err()
    );
    let (a, u) = var_array(sym_arr, &["nope"], true, AssignScope::Default);
    assert!(
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u
        )
        .is_err()
    );
    let (a, u) = sub_scalar(sym_assoc, "k1", "nope", false, AssignScope::Default);
    assert!(
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u
        )
        .is_err()
    );
    let (a, u) = var_array(sym_assoc, &["k1", "nope"], true, AssignScope::Default);
    assert!(
        run_unit(
            &mut state,
            &mut world,
            &mut builtins,
            &mut host,
            &mut vm,
            a,
            u
        )
        .is_err()
    );
    assert_eq!(
        state
            .scopes
            .get(sym_arr, ScopeLookupMode::Dynamic)
            .and_then(|s| s.value.as_ref()),
        Some(&Value::DenseArray(vec![
            "a".into(),
            "B!".into(),
            "c".into(),
            "d".into(),
            "e".into(),
        ]))
    );
    assert_eq!(
        state
            .scopes
            .get(sym_assoc, ScopeLookupMode::Dynamic)
            .and_then(|s| s.value.as_ref())
            .and_then(|v| v.get_assoc(b"k1")),
        Some(SmallBytes::from("v1x"))
    );
}
