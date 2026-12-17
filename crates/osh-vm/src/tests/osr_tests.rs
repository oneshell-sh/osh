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

use crate::{EvalHost, NoopBuiltins, NoopEvalHost, ShellVm, VmError};

fn span() -> Span {
    Span::new(SourceId(0), 0, 1)
}

struct H(HirUnit);

impl H {
    fn new(dialect: DialectId) -> Self {
        Self(HirUnit::new(dialect))
    }
    fn a_var(&mut self, s: Symbol) -> ArithId {
        self.0.alloc_arith(ArithExpr::Var(s), span())
    }
    fn a_int(&mut self, n: i64) -> ArithId {
        self.0.alloc_arith(ArithExpr::Int(n), span())
    }
    fn a_bin(&mut self, op: ArithBinOp, lhs: ArithId, rhs: ArithId) -> ArithId {
        self.0
            .alloc_arith(ArithExpr::Binary { op, lhs, rhs }, span())
    }
    fn s_add_assign(&mut self, target: Symbol, value: ArithId) -> StmtId {
        let a = self.0.alloc_arith(
            ArithExpr::Assign {
                op: ArithAssignOp::AddAssign,
                target,
                index: None,
                value,
            },
            span(),
        );
        self.s_arith(a)
    }
    fn s_preinc(&mut self, var: Symbol) -> StmtId {
        let a = self
            .0
            .alloc_arith(ArithExpr::PreInc { var, index: None }, span());
        self.s_arith(a)
    }
    fn s_arith(&mut self, expr: ArithId) -> StmtId {
        self.0.alloc_stmt(
            Stmt::ArithCmd {
                expr,
                redirs: smallvec![],
            },
            span(),
        )
    }
    fn s_cond(&mut self, expr: CondId) -> StmtId {
        self.0.alloc_stmt(
            Stmt::CondCmd {
                expr,
                redirs: smallvec![],
            },
            span(),
        )
    }
    fn s_list(&mut self, op: ListOp, first: StmtId, second: StmtId) -> StmtId {
        self.0.alloc_stmt(Stmt::List { first, op, second }, span())
    }
    fn s_seq(&mut self, stmts: &[StmtId]) -> StmtId {
        stmts
            .iter()
            .copied()
            .reduce(|acc, s| self.s_list(ListOp::Seq, acc, s))
            .unwrap_or_else(|| self.0.alloc_stmt(Stmt::Empty, span()))
    }
    fn s_while(&mut self, cond: StmtId, body: StmtId) -> StmtId {
        let lp = LoopStmt::While {
            cond,
            body,
            redirs: smallvec![],
        };
        self.0.alloc_stmt(Stmt::Loop(lp), span())
    }
    fn s_until(&mut self, cond: StmtId, body: StmtId) -> StmtId {
        let lp = LoopStmt::Until {
            cond,
            body,
            redirs: smallvec![],
        };
        self.0.alloc_stmt(Stmt::Loop(lp), span())
    }
    fn s_for_in(&mut self, var: Symbol, items: WordId, body: StmtId) -> StmtId {
        let lp = LoopStmt::ForIn {
            var,
            items: Some(smallvec![items]),
            body,
            redirs: smallvec![],
        };
        self.0.alloc_stmt(Stmt::Loop(lp), span())
    }
    fn s_block(&mut self, body: StmtId) -> StmtId {
        self.0.alloc_stmt(
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs: smallvec![],
            },
            span(),
        )
    }
    fn s_repeat(&mut self, count: WordId, body: StmtId) -> StmtId {
        let lp = LoopStmt::Repeat {
            count,
            body,
            redirs: smallvec![],
        };
        self.0.alloc_stmt(Stmt::Loop(lp), span())
    }
    fn c_and(&mut self, a: CondId, b: CondId) -> CondId {
        self.0.alloc_cond(CondExpr::And(a, b), span())
    }
    fn s_if(&mut self, branches: &[(StmtId, StmtId)], else_body: Option<StmtId>) -> StmtId {
        self.0.alloc_stmt(
            Stmt::If {
                branches: branches.iter().copied().collect(),
                else_body,
                redirs: smallvec![],
            },
            span(),
        )
    }
    fn w_parts(&mut self, parts: &[WordPart]) -> WordId {
        self.0.alloc_word(
            WordExpr {
                parts: parts.iter().cloned().collect(),
                concat_override: None,
            },
            span(),
        )
    }
    fn w_lit(&mut self, s: &str, quoted: bool) -> WordId {
        self.0.alloc_word(WordExpr::literal(s, quoted), span())
    }
    fn w_var(&mut self, sym: Symbol) -> WordId {
        self.w_param(ParamExpand::named(sym))
    }
    fn w_qvar(&mut self, sym: Symbol) -> WordId {
        let inner = vec![WordPart::Param(Box::new(ParamExpand::named(sym)))];
        self.w_parts(&[WordPart::DoubleQuoted(inner)])
    }
    fn w_arr_at(&mut self, sym: Symbol) -> WordId {
        let mut p = ParamExpand::named(sym);
        p.subscript = Some(Subscript::At);
        self.w_parts(&[WordPart::DoubleQuoted(vec![WordPart::Param(Box::new(p))])])
    }
    fn w_trim(&mut self, sym: Symbol, side: TrimSide, pat: &str) -> WordId {
        let wp = self.w_lit(pat, false);
        let mut p = ParamExpand::named(sym);
        p.op = ParamOp::Trim {
            side,
            longest: false,
            pattern: wp,
        };
        self.w_param(p)
    }
    fn w_param(&mut self, p: ParamExpand) -> WordId {
        self.w_parts(&[WordPart::Param(Box::new(p))])
    }
    fn s_assign(&mut self, target: AssignTarget, rhs: WordId) -> StmtId {
        let assign = Assignment {
            scope: AssignScope::Default,
            target,
            append: false,
            rhs: AssignRhs::Scalar(rhs),
        };
        self.0.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: smallvec![assign],
                args: smallvec![],
                redirs: smallvec![],
            }),
            span(),
        )
    }
    fn s_set_var(&mut self, sym: Symbol, rhs: WordId) -> StmtId {
        self.s_assign(AssignTarget::Var(sym), rhs)
    }
    fn s_set_sub(&mut self, var: Symbol, index: WordId, rhs: WordId) -> StmtId {
        self.s_assign(AssignTarget::Subscript { var, index }, rhs)
    }
    fn c_unary(&mut self, op: &str, arg: WordId) -> CondId {
        self.0.alloc_cond(
            CondExpr::Unary {
                op: SmallBytes::from(op),
                arg,
            },
            span(),
        )
    }
    fn c_bin(&mut self, op: &str, lhs: WordId, rhs: WordId) -> CondId {
        self.0.alloc_cond(
            CondExpr::Binary {
                op: SmallBytes::from(op),
                lhs,
                rhs,
            },
            span(),
        )
    }
    fn s_cmp_imm(&mut self, op: ArithBinOp, sym: Symbol, imm: i64) -> StmtId {
        let (a, b) = (self.a_var(sym), self.a_int(imm));
        let c = self.a_bin(op, a, b);
        self.s_arith(c)
    }
    fn finish(mut self, root: StmtId) -> HirUnit {
        self.0.set_root(root);
        self.0
    }
}

fn scalar(s: &str) -> Option<Value> {
    Some(Value::Scalar(SmallBytes::from(s)))
}

fn get_val(state: &ShellState, name: &str) -> Option<Value> {
    let sym = state.interner.lookup(name.as_bytes())?;
    state
        .scopes
        .get(sym, state.policy.scope_mode)
        .and_then(|s| s.value.clone())
}

fn set_val(state: &mut ShellState, name: &str, val: Value) -> Symbol {
    let sym = state.intern_str(name);
    let policy = state.policy.clone();
    state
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
    std::sync::Arc::make_mut(&mut s_jit.policy).array_base = base;
    std::sync::Arc::make_mut(&mut s_t1.policy).array_base = base;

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
    let mut h = H::new(DialectId::Zsh);
    let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, limit);
    let s_inc = h.s_preinc(sym_i);
    let ai = h.a_var(sym_i);
    let s_acc = h.s_add_assign(sym_sum, ai);
    let body = h.s_seq(&[s_inc, s_acc]);
    let root = h.s_while(s_cond, body);
    h.finish(root)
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
    let mut h = H::new(DialectId::Zsh);
    let w_call = h.w_lit("hot_fn", false);
    let s_call = h.0.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: smallvec![],
            args: smallvec![w_call],
            redirs: smallvec![],
        }),
        span(),
    );
    let call_unit = h.finish(s_call);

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
        let mut h = H::new(DialectId::Zsh);
        let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 200);
        let w1 = h.w_trim(sym_s, TrimSide::Prefix, "foo_");
        let s_a = h.s_set_var(sym_a, w1);
        let w2 = h.w_trim(sym_a, TrimSide::Suffix, "_baz");
        let s_b = h.s_set_var(sym_b, w2);
        let s_inc = h.s_preinc(sym_i);
        let body = h.s_seq(&[s_a, s_b, s_inc]);
        let root = h.s_while(s_cond, body);
        h.finish(root)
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
            let mut h = H::new(DialectId::Zsh);

            let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 200);
            let s_inc = h.s_preinc(sym_i);
            let s_c1 = h.s_cmp_imm(ArithBinOp::Eq, sym_i, 150);
            let s_brk = h.0.alloc_stmt(Stmt::Flow(FlowControl::Break(None)), span());
            let s_c2 = h.s_cmp_imm(ArithBinOp::Eq, sym_i, 100);
            let s_cont =
                h.0.alloc_stmt(Stmt::Flow(FlowControl::Continue(None)), span());

            let (ai, a2, a0) = (h.a_var(sym_i), h.a_int(2), h.a_int(0));
            let rem = h.a_bin(ArithBinOp::Rem, ai, a2);
            let is_even = h.a_bin(ArithBinOp::Eq, rem, a0);
            let s_even_chk = h.s_arith(is_even);
            let (ai4, ai5) = (h.a_var(sym_i), h.a_var(sym_i));
            let (s_ev, s_od) = (h.s_add_assign(sym_even, ai4), h.s_add_assign(sym_odd, ai5));
            let s_and = h.s_list(ListOp::And, s_even_chk, s_ev);
            let s_or = h.s_list(ListOp::Or, s_and, s_od);
            let s_blk = h.s_block(s_or);

            let s_if = h.s_if(&[(s_c1, s_brk), (s_c2, s_cont)], Some(s_blk));
            let s_hit = h.s_preinc(sym_hits);
            let body = h.s_seq(&[s_inc, s_if, s_hit]);
            let root = h.s_while(s_cond, body);
            h.finish(root)
        },
    );
    assert_eq!(get_val(&s_jit, "i"), Some(Value::Integer(150)));
    assert_eq!(get_val(&s_jit, "hits"), Some(Value::Integer(148)));
}

#[test]
fn osr_while_cond_until_and_repeat_loop_headers() {
    // (b1) while [[ $i -lt 120 && ! $stop == "yes" ]]
    let s_w = run_diff(ArrayBase::OneBased, &["i", "acc"], |state| {
        let sym_i = set_val(state, "i", Value::Integer(0));
        let sym_acc = set_val(state, "acc", Value::Integer(0));
        let sym_stop = set_val(state, "stop", Value::Scalar(SmallBytes::from("no")));
        let mut h = H::new(DialectId::Zsh);
        let (wi, w120) = (h.w_var(sym_i), h.w_lit("120", false));
        let c_lt = h.c_bin("-lt", wi, w120);
        let (wstop, wyes) = (h.w_var(sym_stop), h.w_lit("yes", true));
        let c_eq = h.c_bin("==", wstop, wyes);
        let c_not = h.0.alloc_cond(CondExpr::Not(c_eq), span());
        let c_and = h.c_and(c_lt, c_not);
        let s_cond = h.s_cond(c_and);
        let s_inc = h.s_preinc(sym_i);
        let ai = h.a_var(sym_i);
        let s_add = h.s_add_assign(sym_acc, ai);
        let body = h.s_seq(&[s_inc, s_add]);
        let root = h.s_while(s_cond, body);
        h.finish(root)
    });
    assert_eq!(get_val(&s_w, "acc"), Some(Value::Integer(120 * 121 / 2)));

    // (b2) until (( i >= 100 )) and until [[ $j -ge 80 ]]
    let s_u = run_diff(ArrayBase::OneBased, &["i"], |state| {
        let sym_i = set_val(state, "i", Value::Integer(0));
        let mut h = H::new(DialectId::Zsh);
        let s_cond = h.s_cmp_imm(ArithBinOp::Ge, sym_i, 100);
        let body = h.s_preinc(sym_i);
        let root = h.s_until(s_cond, body);
        h.finish(root)
    });
    assert_eq!(get_val(&s_u, "i"), Some(Value::Integer(100)));

    let s_uc = run_diff(ArrayBase::OneBased, &["j"], |state| {
        let sym_j = set_val(state, "j", Value::Integer(0));
        let mut h = H::new(DialectId::Zsh);
        let (wj, w80) = (h.w_var(sym_j), h.w_lit("80", false));
        let c = h.c_bin("-ge", wj, w80);
        let s_cond = h.s_cond(c);
        let body = h.s_preinc(sym_j);
        let root = h.s_until(s_cond, body);
        h.finish(root)
    });
    assert_eq!(get_val(&s_uc, "j"), Some(Value::Integer(80)));

    // (b3) repeat 100
    let s_r = run_diff(ArrayBase::OneBased, &["cnt"], |state| {
        let sym_cnt = set_val(state, "cnt", Value::Integer(0));
        let mut h = H::new(DialectId::Zsh);
        let count = h.w_lit("100", false);
        let a3 = h.a_int(3);
        let body = h.s_add_assign(sym_cnt, a3);
        let root = h.s_repeat(count, body);
        h.finish(root)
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
            let sym_n = state.intern_str("n");
            let sym_s = set_val(state, "s", Value::Scalar(SmallBytes::from("pat_hello")));
            let sym_ref = set_val(state, "ref", Value::Scalar(SmallBytes::from("pat_hello")));
            let (sym_copy, sym_tag) = (state.intern_str("copy"), state.intern_str("tag"));
            let mut h = H::new(DialectId::Zsh);

            let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 120);
            let lit = |s: &str| WordPart::Literal {
                bytes: SmallBytes::from(s),
                quoted: false,
            };
            let w_pat_star = h.w_parts(&[lit("pat"), WordPart::Glob(GlobPart::Star)]);
            let w_pat_q =
                h.w_parts(&[lit("pat"), WordPart::Glob(GlobPart::Question), lit("hello")]);
            let (ws1, ws2) = (h.w_var(sym_s), h.w_var(sym_s));
            let (ws3, ws4) = (h.w_var(sym_s), h.w_var(sym_s));
            let c_star = h.c_bin("==", ws1, w_pat_star);
            let c_glob = h.c_bin("==", ws2, w_pat_q);
            let w_qref = h.w_qvar(sym_ref);
            let c_eq = h.c_bin("==", ws3, w_qref);
            let c_nonempty = h.c_unary("-n", ws4);
            let (c_12, c_34) = (h.c_and(c_star, c_glob), h.c_and(c_eq, c_nonempty));
            let c_all = h.c_and(c_12, c_34);
            let s_if_cond = h.s_cond(c_all);

            let mut p_len = ParamExpand::named(sym_s);
            p_len.op = ParamOp::Length;
            let w_len = h.w_param(p_len);
            let s_n = h.s_set_var(sym_n, w_len);
            let an = h.a_var(sym_n);
            let s_tot = h.s_add_assign(sym_total, an);
            let s_m = h.s_preinc(sym_matched);
            let ws_cp = h.w_var(sym_s);
            let s_copy = h.s_set_var(sym_copy, ws_cp);
            let w_ok = h.w_lit("ok", true);
            let s_tag = h.s_set_var(sym_tag, w_ok);
            let then_body = h.s_seq(&[s_n, s_tot, s_m, s_copy, s_tag]);

            let s_if = h.s_if(&[(s_if_cond, then_body)], None);
            let s_inc = h.s_preinc(sym_i);
            let body = h.s_seq(&[s_if, s_inc]);
            let root = h.s_while(s_cond, body);
            h.finish(root)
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
            let sym_assoc = set_val(state, "assoc", Value::AssocArray(Box::new(init_map)));
            let (sym_x, sym_v) = (state.intern_str("x"), state.intern_str("v"));
            let sym_last = state.intern_str("last_elem");
            let start = i64::from(matches!(base, ArrayBase::OneBased));
            let sym_idx = set_val(state, "idx", Value::Integer(start));

            let mut h = H::new(DialectId::Zsh);
            let w_items = h.w_arr_at(sym_arr);
            let wx1 = h.w_var(sym_x);
            let mut p_aget = ParamExpand::named(sym_assoc);
            p_aget.subscript = Some(Subscript::Key(wx1));
            let w_aget = h.w_param(p_aget);
            let s_v = h.s_set_var(sym_v, w_aget);

            let wv = h.w_var(sym_v);
            let c_z = h.c_unary("-z", wv);
            let s_cz = h.s_cond(c_z);
            let (wx2, wx3) = (h.w_var(sym_x), h.w_var(sym_x));
            let s_aset = h.s_set_sub(sym_assoc, wx2, wx3);
            let s_if = h.s_if(&[(s_cz, s_aset)], None);

            let a_idx = h.a_var(sym_idx);
            let mut p_elem = ParamExpand::named(sym_arr);
            p_elem.subscript = Some(Subscript::Index(a_idx));
            let w_elem = h.w_param(p_elem);
            let s_elem = h.s_set_var(sym_last, w_elem);
            let s_inc = h.s_preinc(sym_idx);

            let body = h.s_seq(&[s_v, s_if, s_elem, s_inc]);
            let root = h.s_for_in(sym_x, w_items, body);
            h.finish(root)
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
        .scopes
        .declare_local(
            sym_ro,
            Some(Value::AssocArray(Box::default())),
            VarFlags::ASSOC | VarFlags::READONLY,
        )
        .unwrap();
    let sym_i = set_val(&mut state, "i", Value::Integer(0));
    let mut h = H::new(DialectId::Zsh);
    let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 60);
    let (wk, wv) = (h.w_lit("k", false), h.w_lit("v", false));
    let (s_set, s_inc) = (h.s_set_sub(sym_ro, wk, wv), h.s_preinc(sym_i));
    let body = h.s_seq(&[s_set, s_inc]);
    let root = h.s_while(s_cond, body);
    let unit = h.finish(root);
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
    let mut h = H::new(DialectId::Zsh);
    let s_cond = h.s_cmp_imm(ArithBinOp::Lt, sym_i, 60);
    let s_inc = h.s_preinc(sym_i);
    let (a40, ai2) = (h.a_int(40), h.a_var(sym_i));
    let a_sub = h.a_bin(ArithBinOp::Sub, a40, ai2);
    let a_d = h.0.alloc_arith(
        ArithExpr::Assign {
            op: ArithAssignOp::Assign,
            target: sym_d,
            index: None,
            value: a_sub,
        },
        span(),
    );
    let s_d = h.s_arith(a_d);
    let (ax, ad) = (h.a_var(sym_x), h.a_var(sym_d));
    let a_div = h.a_bin(ArithBinOp::Div, ax, ad);
    let s_div = h.s_arith(a_div);
    let body = h.s_seq(&[s_inc, s_d, s_div]);
    let root = h.s_while(s_cond, body);
    let u = h.finish(root);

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
    state2.traps.set(
        TrapTrigger::Signal(Signal(10)),
        TrapAction::Run {
            source: SmallBytes::from("sig"),
            dialect: DialectId::Zsh,
        },
    );
    let elems: Vec<SmallBytes> = (0..120)
        .map(|k| SmallBytes::from(format!("e{k}")))
        .collect();
    let sym_arr = set_val(&mut state2, "arr", Value::DenseArray(elems));
    let sym_assoc = set_val(&mut state2, "m", Value::AssocArray(Box::default()));
    let sym_x = state2.intern_str("x");
    let sym_cnt = set_val(&mut state2, "cnt", Value::Integer(0));
    let mut h2 = H::new(DialectId::Zsh);
    let w_items = h2.w_arr_at(sym_arr);
    let (wx1, wx2) = (h2.w_var(sym_x), h2.w_var(sym_x));
    let (s_set, s_inc) = (h2.s_set_sub(sym_assoc, wx1, wx2), h2.s_preinc(sym_cnt));
    let body = h2.s_seq(&[s_set, s_inc]);
    let root = h2.s_for_in(sym_x, w_items, body);
    let u2 = h2.finish(root);

    let mut w2 = MockWorld::new();
    w2.inject_signal(Signal(10));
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
