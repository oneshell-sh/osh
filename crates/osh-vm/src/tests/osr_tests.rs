//! Unit and differential tests for Tier-2 Forge JIT OSR compilation, caching, and deopt.

use osh_core::{ArrayBase, DialectId, ExitStatus, Signal, SmallBytes, SourceId, Span, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, AssignRhs, AssignScope, AssignTarget,
    Assignment, BlockScopeKind, CondExpr, CondId, FlowControl, GlobPart, HirUnit, ListOp, LoopStmt,
    ParamExpand, ParamOp, SimpleCmd, Stmt, StmtId, Subscript, TrimSide, WordExpr, WordId, WordPart,
};
use osh_state::{ShellState, TrapAction, TrapTrigger, Value, VarFlags};
use osh_sys::MockWorld;
use rustc_hash::FxHashMap;
use smallvec::smallvec;
use std::sync::Arc;

use crate::{EvalHost, NoopBuiltins, NoopEvalHost, ShellVm, VmError};

fn span() -> Span {
    Span::new(SourceId(0), 0, 1)
}

use std::cell::RefCell;

struct H(RefCell<HirUnit>);

impl H {
    fn build(dialect: DialectId, f: impl FnOnce(&Self) -> StmtId) -> HirUnit {
        let h = Self(RefCell::new(HirUnit::new(dialect)));
        let root = f(&h);
        let mut u = h.0.into_inner();
        u.set_root(root);
        u
    }
    fn stmt(&self, s: Stmt) -> StmtId {
        self.0.borrow_mut().alloc_stmt(s, span())
    }
    fn arith(&self, a: ArithExpr) -> ArithId {
        self.0.borrow_mut().alloc_arith(a, span())
    }
    fn cond(&self, c: CondExpr) -> CondId {
        self.0.borrow_mut().alloc_cond(c, span())
    }
    fn a_var(&self, s: Symbol) -> ArithId {
        self.arith(ArithExpr::Var(s))
    }
    fn a_int(&self, n: i64) -> ArithId {
        self.arith(ArithExpr::Int(n))
    }
    fn a_bin(&self, op: ArithBinOp, lhs: ArithId, rhs: ArithId) -> ArithId {
        self.arith(ArithExpr::Binary { op, lhs, rhs })
    }
    fn a_assign(&self, op: ArithAssignOp, target: Symbol, value: ArithId) -> ArithId {
        self.arith(ArithExpr::Assign {
            op,
            target,
            index: None,
            value,
        })
    }
    fn s_arith_assign(&self, op: ArithAssignOp, target: Symbol, value: ArithId) -> StmtId {
        self.s_arith(self.a_assign(op, target, value))
    }
    fn s_add_assign(&self, target: Symbol, value: ArithId) -> StmtId {
        self.s_arith_assign(ArithAssignOp::AddAssign, target, value)
    }
    fn s_preinc(&self, var: Symbol) -> StmtId {
        self.s_arith(self.arith(ArithExpr::PreInc { var, index: None }))
    }
    fn s_arith(&self, expr: ArithId) -> StmtId {
        self.stmt(Stmt::ArithCmd {
            expr,
            redirs: smallvec![],
        })
    }
    fn s_cond(&self, expr: CondId) -> StmtId {
        self.stmt(Stmt::CondCmd {
            expr,
            redirs: smallvec![],
        })
    }
    fn s_list(&self, op: ListOp, first: StmtId, second: StmtId) -> StmtId {
        self.stmt(Stmt::List { first, op, second })
    }
    fn s_seq(&self, stmts: &[StmtId]) -> StmtId {
        stmts
            .iter()
            .copied()
            .reduce(|acc, s| self.s_list(ListOp::Seq, acc, s))
            .unwrap_or_else(|| self.stmt(Stmt::Empty))
    }
    fn s_while(&self, cond: StmtId, body: StmtId) -> StmtId {
        self.stmt(Stmt::Loop(LoopStmt::While {
            cond,
            body,
            redirs: smallvec![],
        }))
    }
    fn s_until(&self, cond: StmtId, body: StmtId) -> StmtId {
        self.stmt(Stmt::Loop(LoopStmt::Until {
            cond,
            body,
            redirs: smallvec![],
        }))
    }
    fn s_for_in(&self, var: Symbol, items: WordId, body: StmtId) -> StmtId {
        self.stmt(Stmt::Loop(LoopStmt::ForIn {
            var,
            items: Some(smallvec![items]),
            body,
            redirs: smallvec![],
        }))
    }
    fn s_repeat(&self, count: WordId, body: StmtId) -> StmtId {
        self.stmt(Stmt::Loop(LoopStmt::Repeat {
            count,
            body,
            redirs: smallvec![],
        }))
    }
    fn s_block(&self, body: StmtId) -> StmtId {
        self.stmt(Stmt::Block {
            body,
            scope: BlockScopeKind::Shared,
            redirs: smallvec![],
        })
    }
    fn c_and(&self, a: CondId, b: CondId) -> CondId {
        self.cond(CondExpr::And(a, b))
    }
    fn s_if(&self, branches: &[(StmtId, StmtId)], else_body: Option<StmtId>) -> StmtId {
        self.stmt(Stmt::If {
            branches: branches.iter().copied().collect(),
            else_body,
            redirs: smallvec![],
        })
    }
    fn w_parts(&self, parts: &[WordPart]) -> WordId {
        let w = WordExpr {
            parts: parts.iter().cloned().collect(),
            concat_override: None,
        };
        self.0.borrow_mut().alloc_word(w, span())
    }
    fn w_lit(&self, s: &str, quoted: bool) -> WordId {
        self.0
            .borrow_mut()
            .alloc_word(WordExpr::literal(s, quoted), span())
    }
    fn w_var(&self, sym: Symbol) -> WordId {
        self.w_param(ParamExpand::named(sym))
    }
    fn w_qvar(&self, sym: Symbol) -> WordId {
        let inner = vec![WordPart::Param(Box::new(ParamExpand::named(sym)))];
        self.w_parts(&[WordPart::DoubleQuoted(inner)])
    }
    fn w_arr_at(&self, sym: Symbol) -> WordId {
        let mut p = ParamExpand::named(sym);
        p.subscript = Some(Subscript::At);
        self.w_parts(&[WordPart::DoubleQuoted(vec![WordPart::Param(Box::new(p))])])
    }
    fn w_trim(&self, sym: Symbol, side: TrimSide, pat: &str) -> WordId {
        let mut p = ParamExpand::named(sym);
        p.op = ParamOp::Trim {
            side,
            longest: false,
            pattern: self.w_lit(pat, false),
        };
        self.w_param(p)
    }
    fn w_param(&self, p: ParamExpand) -> WordId {
        self.w_parts(&[WordPart::Param(Box::new(p))])
    }
    fn s_assign(&self, target: AssignTarget, rhs: WordId) -> StmtId {
        let assign = Assignment {
            scope: AssignScope::Default,
            target,
            append: false,
            rhs: AssignRhs::Scalar(rhs),
        };
        self.stmt(Stmt::Simple(SimpleCmd {
            assigns: vec![assign],
            args: smallvec![],
            redirs: smallvec![],
        }))
    }
    fn s_set_var(&self, sym: Symbol, rhs: WordId) -> StmtId {
        self.s_assign(AssignTarget::Var(sym), rhs)
    }
    fn s_set_sub(&self, var: Symbol, index: WordId, rhs: WordId) -> StmtId {
        self.s_assign(AssignTarget::Subscript { var, index }, rhs)
    }
    fn c_unary(&self, op: &str, arg: WordId) -> CondId {
        self.cond(CondExpr::Unary {
            op: SmallBytes::from(op),
            arg,
        })
    }
    fn c_bin(&self, op: &str, lhs: WordId, rhs: WordId) -> CondId {
        self.cond(CondExpr::Binary {
            op: SmallBytes::from(op),
            lhs,
            rhs,
        })
    }
    fn s_cmp_imm(&self, op: ArithBinOp, sym: Symbol, imm: i64) -> StmtId {
        self.s_arith(self.a_bin(op, self.a_var(sym), self.a_int(imm)))
    }
}

fn scalar(s: &str) -> Option<Value> {
    Some(Value::Scalar(SmallBytes::from(s)))
}

fn get_val(state: &ShellState, name: &str) -> Option<Value> {
    let sym = state.core.interner.lookup(name.as_bytes())?;
    state.core.scopes.get(sym).and_then(|s| s.value.clone())
}

fn set_val(state: &mut ShellState, name: &str, val: Value) -> Symbol {
    let sym = state.intern_str(name);
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(sym, val, AssignScope::Default, &policy)
        .unwrap();
    sym
}

fn run_diff(
    base: ArrayBase,
    vars: &[&str],
    build: impl Fn(&mut ShellState) -> HirUnit,
) -> ShellState {
    let (mut s_jit, mut s_t1) = (
        ShellState::new(DialectId::Zsh, false),
        ShellState::new(DialectId::Zsh, false),
    );
    s_jit.core.options.set(
        osh_core::OptId::KshArrays,
        base == osh_core::ArrayBase::ZeroBased,
    );
    s_t1.core.options.set(
        osh_core::OptId::KshArrays,
        base == osh_core::ArrayBase::ZeroBased,
    );

    let (u_jit, u_t1) = (build(&mut s_jit), build(&mut s_t1));
    let (mut w1, mut w2) = (MockWorld::new(), MockWorld::new());
    let (mut b1, mut b2) = (NoopBuiltins, NoopBuiltins);
    let (mut h1, mut h2) = (NoopEvalHost, NoopEvalHost);
    let (mut vm_jit, mut vm_t1) = (ShellVm::new_lazy_jit(true), ShellVm::new_lazy_jit(false));

    let st_jit = vm_jit
        .exec_hir(&mut s_jit, &mut w1, &mut b1, &mut h1, &u_jit)
        .expect("JIT exec");
    let st_t1 = vm_t1
        .exec_hir(&mut s_t1, &mut w2, &mut b2, &mut h2, &u_t1)
        .expect("Tier-1 exec");
    assert_eq!(st_jit, st_t1, "exit status mismatch between JIT and Tier-1");
    assert!(
        vm_jit.osr_compiled_count() >= 1,
        "expected native OSR compilation, got 0"
    );
    assert!(!vm_t1.has_jit());
    for &name in vars {
        assert_eq!(
            get_val(&s_jit, name),
            get_val(&s_t1, name),
            "variable `${name}` diverged"
        );
    }
    s_jit
}

fn build_while_arith_loop(state: &mut ShellState, limit: i64) -> HirUnit {
    let (sym_i, sym_sum) = (state.intern_str("i"), state.intern_str("sum"));
    H::build(DialectId::Zsh, |h| {
        let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, limit);
        let s_inc = h.s_preinc(sym_i);
        let s_acc = h.s_add_assign(sym_sum, h.a_var(sym_i));
        h.s_while(s_cond, h.s_seq(&[s_inc, s_acc]))
    })
}

#[test]
fn lazy_jit_stays_uninitialized_on_cold_noop_and_compiles_hot_loop_once() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let (mut world, mut builtins, mut host) = (MockWorld::new(), NoopBuiltins, NoopEvalHost);
    let mut vm = ShellVm::new_lazy_jit(true);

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

    let loop_unit = build_while_arith_loop(&mut state, 200);
    let fn_sym = state.intern_str("hot_fn");
    let _ = state.functions_mut().define(
        fn_sym,
        DialectId::Zsh,
        std::sync::Arc::new(loop_unit),
        span(),
        None,
    );
    let call_unit = H::build(DialectId::Zsh, |h| {
        h.stmt(Stmt::Simple(SimpleCmd {
            assigns: vec![],
            args: smallvec![h.w_lit("hot_fn", false)],
            redirs: smallvec![],
        }))
    });

    for _ in 0..2 {
        set_val(&mut state, "i", Value::Integer(0));
        set_val(&mut state, "sum", Value::Integer(0));
        assert_eq!(
            vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &call_unit)
                .unwrap(),
            ExitStatus::SUCCESS
        );
        assert!(vm.has_jit());
        assert_eq!(vm.osr_compiled_count(), 1);
        assert_eq!(get_val(&state, "sum"), Some(Value::Integer(200 * 201 / 2)));
    }
}

#[test]
fn osr_trim_loop_matches_no_jit_and_compiles_pattern() {
    let s_jit = run_diff(ArrayBase::OneBased, &["i", "a", "b"], |state| {
        let sym_s = set_val(
            state,
            "s",
            Value::Scalar(SmallBytes::from("foo_payload_longer_than_22_bytes_baz")),
        );
        let (sym_a, sym_b) = (state.intern_str("a"), state.intern_str("b"));
        let sym_i = set_val(state, "i", Value::Integer(0));
        H::build(DialectId::Zsh, |h| {
            let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 200);
            let s_a = h.s_set_var(sym_a, h.w_trim(sym_s, TrimSide::Prefix, "foo_"));
            let s_b = h.s_set_var(sym_b, h.w_trim(sym_a, TrimSide::Suffix, "_baz"));
            h.s_while(s_cond, h.s_seq(&[s_a, s_b, h.s_preinc(sym_i)]))
        })
    });
    assert_eq!(get_val(&s_jit, "b"), scalar("payload_longer_than_22_bytes"));
}

#[test]
fn osr_structured_if_elif_else_and_or_continue_break() {
    // (a) while (( i < 200 )) with shared block, if/elif/else, &&/||, continue, and break at 150.
    let s_jit = run_diff(
        ArrayBase::OneBased,
        &["i", "even", "odd", "hits"],
        |state| {
            let sym_i = set_val(state, "i", Value::Integer(0));
            let sym_even = set_val(state, "even", Value::Integer(0));
            let sym_odd = set_val(state, "odd", Value::Integer(0));
            let sym_hits = set_val(state, "hits", Value::Integer(0));
            H::build(DialectId::Zsh, |h| {
                let (s_cond, s_inc) = (h.s_cmp_imm(ArithBinOp::Lt, sym_i, 200), h.s_preinc(sym_i));
                let (s_c1, s_c2) = (
                    h.s_cmp_imm(ArithBinOp::Eq, sym_i, 150),
                    h.s_cmp_imm(ArithBinOp::Eq, sym_i, 100),
                );
                let s_brk = h.stmt(Stmt::Flow(FlowControl::Break(None)));
                let s_cont = h.stmt(Stmt::Flow(FlowControl::Continue(None)));
                let rem = h.a_bin(ArithBinOp::Rem, h.a_var(sym_i), h.a_int(2));
                let s_even_chk = h.s_arith(h.a_bin(ArithBinOp::Eq, rem, h.a_int(0)));
                let s_ev = h.s_add_assign(sym_even, h.a_var(sym_i));
                let s_od = h.s_add_assign(sym_odd, h.a_var(sym_i));
                let s_blk =
                    h.s_block(h.s_list(ListOp::Or, h.s_list(ListOp::And, s_even_chk, s_ev), s_od));
                let s_if = h.s_if(&[(s_c1, s_brk), (s_c2, s_cont)], Some(s_blk));
                h.s_while(s_cond, h.s_seq(&[s_inc, s_if, h.s_preinc(sym_hits)]))
            })
        },
    );
    assert_eq!(get_val(&s_jit, "i"), Some(Value::Integer(150)));
    assert_eq!(get_val(&s_jit, "hits"), Some(Value::Integer(148)));
}

#[test]
fn osr_while_cond_until_and_repeat_loop_headers() {
    // (b1) while [[ $i -lt 120 && ! $stop == "yes" ]]
    let s_w = run_diff(ArrayBase::OneBased, &["i", "acc"], |state| {
        let (sym_i, sym_acc) = (
            set_val(state, "i", Value::Integer(0)),
            set_val(state, "acc", Value::Integer(0)),
        );
        let sym_stop = set_val(state, "stop", Value::Scalar(SmallBytes::from("no")));
        H::build(DialectId::Zsh, |h| {
            let c_lt = h.c_bin("-lt", h.w_var(sym_i), h.w_lit("120", false));
            let c_eq = h.c_bin("==", h.w_var(sym_stop), h.w_lit("yes", true));
            let s_cond = h.s_cond(h.c_and(c_lt, h.cond(CondExpr::Not(c_eq))));
            let body = h.s_seq(&[h.s_preinc(sym_i), h.s_add_assign(sym_acc, h.a_var(sym_i))]);
            h.s_while(s_cond, body)
        })
    });
    assert_eq!(get_val(&s_w, "acc"), Some(Value::Integer(120 * 121 / 2)));

    // (b2) until (( i >= 100 )) and until [[ $j -ge 80 ]]
    let s_u = run_diff(ArrayBase::OneBased, &["i"], |state| {
        let sym_i = set_val(state, "i", Value::Integer(0));
        H::build(DialectId::Zsh, |h| {
            h.s_until(h.s_cmp_imm(ArithBinOp::Ge, sym_i, 100), h.s_preinc(sym_i))
        })
    });
    assert_eq!(get_val(&s_u, "i"), Some(Value::Integer(100)));

    let s_uc = run_diff(ArrayBase::OneBased, &["j"], |state| {
        let sym_j = set_val(state, "j", Value::Integer(0));
        H::build(DialectId::Zsh, |h| {
            let s_cond = h.s_cond(h.c_bin("-ge", h.w_var(sym_j), h.w_lit("80", false)));
            h.s_until(s_cond, h.s_preinc(sym_j))
        })
    });
    assert_eq!(get_val(&s_uc, "j"), Some(Value::Integer(80)));

    // (b3) repeat 100
    let s_r = run_diff(ArrayBase::OneBased, &["cnt"], |state| {
        let sym_cnt = set_val(state, "cnt", Value::Integer(0));
        H::build(DialectId::Zsh, |h| {
            h.s_repeat(h.w_lit("100", false), h.s_add_assign(sym_cnt, h.a_int(3)))
        })
    });
    assert_eq!(get_val(&s_r, "cnt"), Some(Value::Integer(300)));
}

#[test]
fn osr_pattern_match_bytes_eq_len_and_scalar_copy() {
    // (c) [[ $s == pat* && $s == pat?hello && $s == "$ref" && -n $s ]] + n=${#s} + copy=$s + tag="ok"
    let s_jit = run_diff(
        ArrayBase::OneBased,
        &["i", "matched", "total_len", "n", "copy", "tag"],
        |state| {
            let sym_i = set_val(state, "i", Value::Integer(0));
            let sym_matched = set_val(state, "matched", Value::Integer(0));
            let sym_total = set_val(state, "total_len", Value::Integer(0));
            let (sym_n, sym_copy, sym_tag) = (
                state.intern_str("n"),
                state.intern_str("copy"),
                state.intern_str("tag"),
            );
            let sym_s = set_val(state, "s", Value::Scalar(SmallBytes::from("pat_hello")));
            let sym_ref = set_val(state, "ref", Value::Scalar(SmallBytes::from("pat_hello")));
            H::build(DialectId::Zsh, |h| {
                let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 120);
                let lit = |s: &str| WordPart::Literal {
                    bytes: SmallBytes::from(s),
                    quoted: false,
                };
                let w_star = h.w_parts(&[lit("pat"), WordPart::Glob(GlobPart::Star)]);
                let w_q =
                    h.w_parts(&[lit("pat"), WordPart::Glob(GlobPart::Question), lit("hello")]);
                let c_12 = h.c_and(
                    h.c_bin("==", h.w_var(sym_s), w_star),
                    h.c_bin("==", h.w_var(sym_s), w_q),
                );
                let c_34 = h.c_and(
                    h.c_bin("==", h.w_var(sym_s), h.w_qvar(sym_ref)),
                    h.c_unary("-n", h.w_var(sym_s)),
                );
                let mut p_len = ParamExpand::named(sym_s);
                p_len.op = ParamOp::Length;
                let then_body = h.s_seq(&[
                    h.s_set_var(sym_n, h.w_param(p_len)),
                    h.s_add_assign(sym_total, h.a_var(sym_n)),
                    h.s_preinc(sym_matched),
                    h.s_set_var(sym_copy, h.w_var(sym_s)),
                    h.s_set_var(sym_tag, h.w_lit("ok", true)),
                ]);
                let s_if = h.s_if(&[(h.s_cond(h.c_and(c_12, c_34)), then_body)], None);
                h.s_while(s_cond, h.s_seq(&[s_if, h.s_preinc(sym_i)]))
            })
        },
    );
    assert_eq!(get_val(&s_jit, "matched"), Some(Value::Integer(120)));
    assert_eq!(get_val(&s_jit, "total_len"), Some(Value::Integer(120 * 9)));
    assert_eq!(get_val(&s_jit, "n"), scalar("9"));
    assert_eq!(get_val(&s_jit, "copy"), scalar("pat_hello"));
    assert_eq!(get_val(&s_jit, "tag"), scalar("ok"));
}

#[test]
fn osr_for_in_dense_array_with_assoc_lookup_store_and_array_get() {
    // (d) for x in "${arr[@]}" + assoc[$x] lookup/store + arr[$idx] under 1-based and 0-based ArrayBase.
    for base in [ArrayBase::OneBased, ArrayBase::ZeroBased] {
        let s_jit = run_diff(base, &["x", "v", "last_elem", "idx", "assoc"], |state| {
            let elems: Vec<SmallBytes> = (0..100)
                .map(|k| SmallBytes::from(format!("k{k}")))
                .collect();
            let sym_arr = set_val(state, "arr", Value::DenseArray(elems));
            let mut init_map = FxHashMap::default();
            init_map.insert(SmallBytes::from("k50"), SmallBytes::from("seed50"));
            let sym_assoc = set_val(state, "assoc", Value::AssocArray(Arc::new(init_map)));
            let (sym_x, sym_v) = (state.intern_str("x"), state.intern_str("v"));
            let sym_last = state.intern_str("last_elem");
            let start = i64::from(matches!(base, ArrayBase::OneBased));
            let sym_idx = set_val(state, "idx", Value::Integer(start));

            H::build(DialectId::Zsh, |h| {
                let mut p_aget = ParamExpand::named(sym_assoc);
                p_aget.subscript = Some(Subscript::Key(h.w_var(sym_x)));
                let s_v = h.s_set_var(sym_v, h.w_param(p_aget));
                let s_cz = h.s_cond(h.c_unary("-z", h.w_var(sym_v)));
                let s_if = h.s_if(
                    &[(s_cz, h.s_set_sub(sym_assoc, h.w_var(sym_x), h.w_var(sym_x)))],
                    None,
                );
                let mut p_elem = ParamExpand::named(sym_arr);
                p_elem.subscript = Some(Subscript::Index(h.a_var(sym_idx)));
                let body = h.s_seq(&[
                    s_v,
                    s_if,
                    h.s_set_var(sym_last, h.w_param(p_elem)),
                    h.s_preinc(sym_idx),
                ]);
                h.s_for_in(sym_x, h.w_arr_at(sym_arr), body)
            })
        });
        assert_eq!(get_val(&s_jit, "last_elem"), scalar("k99"));
        let Some(Value::AssocArray(map)) = get_val(&s_jit, "assoc") else {
            panic!("expected AssocArray");
        };
        assert_eq!(map.len(), 100);
        assert_eq!(
            map.get(b"k50".as_slice()).map(SmallBytes::as_bytes),
            Some(b"seed50".as_slice())
        );
        assert_eq!(
            map.get(b"k99".as_slice()).map(SmallBytes::as_bytes),
            Some(b"k99".as_slice())
        );
    }

    // Readonly associative array must be guarded out of OSR (never mutated in-place).
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_ro = state.intern_str("ro_map");
    state
        .core
        .scopes
        .declare_local(
            sym_ro,
            Some(Value::AssocArray(Arc::default())),
            VarFlags::ASSOC | VarFlags::READONLY,
        )
        .unwrap();
    let sym_i = set_val(&mut state, "i", Value::Integer(0));
    let unit = H::build(DialectId::Zsh, |h| {
        let s_set = h.s_set_sub(sym_ro, h.w_lit("k", false), h.w_lit("v", false));
        h.s_while(
            h.s_cmp_imm(ArithBinOp::Lt, sym_i, 60),
            h.s_seq(&[s_set, h.s_preinc(sym_i)]),
        )
    });
    let (mut world, mut builtins, mut host) = (MockWorld::new(), NoopBuiltins, NoopEvalHost);
    let mut vm = ShellVm::new_lazy_jit(true);
    let _ = vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit);
    assert!(matches!(get_val(&state, "ro_map"), Some(Value::AssocArray(m)) if m.is_empty()));
}

#[test]
fn osr_overflow_and_signal_deopt_preserve_slots_and_assoc_writes() {
    // (e1) div-by-zero / i64::MIN / -1 deopt cleanly to Tier-1.
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym_i = set_val(&mut state, "i", Value::Integer(0));
    let sym_x = set_val(&mut state, "x", Value::Integer(i64::MIN));
    let sym_d = set_val(&mut state, "d", Value::Integer(1));
    let u = H::build(DialectId::Zsh, |h| {
        let s_d = h.s_arith_assign(
            ArithAssignOp::Assign,
            sym_d,
            h.a_bin(ArithBinOp::Sub, h.a_int(40), h.a_var(sym_i)),
        );
        let s_div = h.s_arith(h.a_bin(ArithBinOp::Div, h.a_var(sym_x), h.a_var(sym_d)));
        h.s_while(
            h.s_cmp_imm(ArithBinOp::Lt, sym_i, 60),
            h.s_seq(&[h.s_preinc(sym_i), s_d, s_div]),
        )
    });

    let (mut world, mut builtins, mut host) = (MockWorld::new(), NoopBuiltins, NoopEvalHost);
    let mut vm = ShellVm::new_lazy_jit(true);
    let st = vm
        .exec_hir(&mut state, &mut world, &mut builtins, &mut host, &u)
        .expect("div0 deopt resumes Tier-1 cleanly");
    assert_eq!(st, ExitStatus::SUCCESS);
    assert!(String::from_utf8_lossy(world.stderr_bytes()).contains("division by zero"));
    assert_eq!(vm.osr_compiled_count(), 1);
    assert_eq!(get_val(&state, "i"), Some(Value::Integer(60)));

    // (e2) Signal deopt inside a hot `for x in "${arr[@]}"` + assoc-write loop preserves
    // modified scalar slots AND assoc writes across trap handling and Tier-1 resume.
    struct TrapHost(Vec<Vec<u8>>);
    impl EvalHost<MockWorld> for TrapHost {
        fn eval_bytes(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: DialectId,
            src: &[u8],
        ) -> Result<ExitStatus, VmError> {
            self.0.push(src.to_vec());
            Ok(ExitStatus::SUCCESS)
        }
        fn source_file(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: &SmallBytes,
            _: Option<DialectId>,
            _: &[SmallBytes],
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
        fn exec_hir_unit(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: &HirUnit,
        ) -> Result<ExitStatus, VmError> {
            Ok(ExitStatus::SUCCESS)
        }
    }

    let mut state2 = ShellState::new(DialectId::Zsh, false);
    state2.core.traps.set(
        TrapTrigger::Signal(Signal::USR1),
        TrapAction::Run {
            source: SmallBytes::from("sig"),
            dialect: DialectId::Zsh,
        },
    );
    let elems: Vec<SmallBytes> = (0..120)
        .map(|k| SmallBytes::from(format!("e{k}")))
        .collect();
    let sym_arr = set_val(&mut state2, "arr", Value::DenseArray(elems));
    let sym_assoc = set_val(&mut state2, "m", Value::AssocArray(Arc::default()));
    let sym_x = state2.intern_str("x");
    let sym_cnt = set_val(&mut state2, "cnt", Value::Integer(0));
    let u2 = H::build(DialectId::Zsh, |h| {
        let s_set = h.s_set_sub(sym_assoc, h.w_var(sym_x), h.w_var(sym_x));
        h.s_for_in(
            sym_x,
            h.w_arr_at(sym_arr),
            h.s_seq(&[s_set, h.s_preinc(sym_cnt)]),
        )
    });

    let mut w2 = MockWorld::new();
    w2.inject_signal(Signal::USR1);
    let mut trap_host = TrapHost(Vec::new());
    let mut vm2 = ShellVm::new_lazy_jit(true);
    let st2 = vm2
        .exec_hir(&mut state2, &mut w2, &mut builtins, &mut trap_host, &u2)
        .unwrap();
    assert_eq!(st2, ExitStatus::SUCCESS);
    assert_eq!(trap_host.0, vec![b"sig".to_vec()]);
    assert_eq!(vm2.osr_compiled_count(), 1);
    assert_eq!(get_val(&state2, "cnt"), Some(Value::Integer(120)));
    let Some(Value::AssocArray(m)) = get_val(&state2, "m") else {
        panic!("expected AssocArray m");
    };
    assert_eq!(m.len(), 120);
    assert_eq!(
        m.get(&SmallBytes::from("e119")).map(SmallBytes::as_bytes),
        Some(b"e119".as_slice())
    );
}

#[test]
fn osr_conditional_assignment_writeback_preserves_unset_and_scalar_types() {
    let build = |state: &mut ShellState, fire_at: i64| -> HirUnit {
        let sym_i = set_val(state, "i", Value::Integer(0));
        let sym_sc = set_val(state, "sc", Value::Scalar(SmallBytes::from("42")));
        let (sym_x, sym_s, sym_u) = (
            state.intern_str("x"),
            state.intern_str("s"),
            state.intern_str("u"),
        );
        H::build(DialectId::Zsh, |h| {
            let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 200);
            let s_if_cond = h.s_cmp_imm(ArithBinOp::Eq, sym_i, fire_at);
            let then_body = h.s_seq(&[
                h.s_arith_assign(ArithAssignOp::Assign, sym_x, h.a_int(7)),
                h.s_arith_assign(ArithAssignOp::Assign, sym_sc, h.a_int(9)),
                h.s_set_var(sym_s, h.w_lit("hit", true)),
            ]);
            let s_if = h.s_if(&[(s_if_cond, then_body)], None);
            let a_cmp = h.a_bin(ArithBinOp::Eq, h.a_var(sym_i), h.a_int(fire_at));
            let a_u = h.a_assign(ArithAssignOp::Assign, sym_u, h.a_int(5));
            let s_sc_and = h.s_arith(h.a_bin(ArithBinOp::LogAnd, a_cmp, a_u));
            h.s_while(s_cond, h.s_seq(&[s_if, s_sc_and, h.s_preinc(sym_i)]))
        })
    };

    // Never-taken branch: unset vars stay None and `sc` stays `Scalar("42")` (not `Integer(42)`).
    let s_never = run_diff(ArrayBase::OneBased, &["i", "x", "s", "u", "sc"], |st| {
        build(st, -1)
    });
    assert_eq!(
        (
            get_val(&s_never, "x"),
            get_val(&s_never, "s"),
            get_val(&s_never, "u")
        ),
        (None, None, None)
    );
    assert_eq!(get_val(&s_never, "sc"), scalar("42"));

    // Taken on iteration 100 (inside OSR): all conditional writes commit exact values.
    let s_hit = run_diff(ArrayBase::OneBased, &["i", "x", "s", "u", "sc"], |st| {
        build(st, 100)
    });
    assert_eq!(get_val(&s_hit, "x"), Some(Value::Integer(7)));
    assert_eq!(get_val(&s_hit, "s"), scalar("hit"));
    assert_eq!(get_val(&s_hit, "u"), Some(Value::Integer(5)));
    assert_eq!(get_val(&s_hit, "sc"), scalar("9"));
}
