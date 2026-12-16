use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
use smallvec::smallvec;

use crate::{
    BuiltinId, CmpOp, CompiledPattern, DeoptPoint, EffectSummary, LocalSlotMeta, MirBuilder,
    MirInst, MirTerm, MirTy, TrimSide, analyze_effects, optimize_mir, verify_mir,
};

fn span() -> Span {
    Span::new(SourceId(0), 0, 1)
}

fn total_insts(func: &crate::MirFunction) -> usize {
    func.blocks.iter().map(|b| b.insts.len()).sum()
}

#[test]
fn const_fold_algebraic_branch_fold_and_dce_reduce_insts_and_verify() {
    let sp = span();
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let slot_x = b.add_local(LocalSlotMeta {
        name: Interner::new().intern_str("x"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: true,
    });

    let entry = b.create_block();
    let then_bb = b.create_block();
    let else_bb = b.create_block();

    b.switch_to_block(entry);
    let two = b.const_int(2, sp);
    let three = b.const_int(3, sp);
    let five = b.iadd(two, three, sp); // folds to 5
    let ten = b.imul(five, two, sp); // folds to 10
    let zero = b.const_int(0, sp);
    let one = b.const_int(1, sp);

    // Algebraic identities on non-constant load: (x + 0) * 1 -> x, x * 0 -> 0.
    let x = b.load_local_int(slot_x, sp);
    let x_plus_0 = b.iadd(x, zero, sp);
    let x_times_1 = b.imul(x_plus_0, one, sp);
    let x_times_0 = b.imul(x, zero, sp);
    let dead_sub = b.isub(ten, two, sp); // unused -> DCE'd
    let _dead_div = b.idiv(dead_sub, two, sp); // constant folded & unused -> DCE'd
    b.store_local_int(slot_x, x_times_1, sp);

    // Constant comparison 10 > 0 => true, folding Branch -> Jump(then_bb).
    let cond = b.icmp(CmpOp::Gt, ten, x_times_0, sp);
    b.branch(cond, then_bb, smallvec![], else_bb, smallvec![]);

    b.switch_to_block(then_bb);
    let st_ok = b.int_to_status(one, sp);
    b.ret(st_ok);

    b.switch_to_block(else_bb);
    let st_bad = b.int_to_status(zero, sp);
    b.ret(st_bad);

    let mut func = b.build_verified().expect("valid before opt");
    let before = total_insts(&func);

    let stats = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));

    let after = total_insts(&func);
    assert!(
        after < before,
        "expected instruction count reduction: before={before}, after={after}"
    );
    assert!(stats.consts_folded >= 5);
    assert_eq!(stats.branches_folded, 1);
    assert!(stats.insts_eliminated >= 5);
    assert!(matches!(
        func.blocks[entry.index()].term,
        MirTerm::Jump { target, .. } if target == then_bb
    ));
    // StoreLocalInt must be preserved and use original `x` directly after copy propagation.
    assert!(func.blocks[entry.index()].insts.iter().any(|(inst, _)| {
        matches!(inst, MirInst::StoreLocalInt { slot, val } if *slot == slot_x && *val == x)
    }));
}

#[test]
fn const_fold_skips_div_by_zero_and_i64_min_overflow() {
    let sp = span();
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let entry = b.create_block();
    b.switch_to_block(entry);

    let ten = b.const_int(10, sp);
    let zero = b.const_int(0, sp);
    let min = b.const_int(i64::MIN, sp);
    let neg1 = b.const_int(-1, sp);
    let twenty = b.const_int(20, sp);
    let four = b.const_int(4, sp);

    // Unsafe divisions must NOT fold or be eliminated by DCE.
    let _div_zero = b.idiv(ten, zero, sp);
    let _div_overflow = b.idiv(min, neg1, sp);
    // Safe division folds cleanly to 5.
    let safe_div = b.idiv(twenty, four, sp);
    let st = b.int_to_status(safe_div, sp);
    b.ret(st);

    let mut func = b.build_verified().expect("valid before opt");
    let stats = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));
    assert_eq!(stats.consts_folded, 1);

    let idiv_count = func.blocks[entry.index()]
        .insts
        .iter()
        .filter(|(inst, _)| matches!(inst, MirInst::IDiv { .. }))
        .count();
    assert_eq!(
        idiv_count, 2,
        "div-by-zero and i64::MIN/-1 must stay intact"
    );
    assert!(func.blocks[entry.index()].insts.iter().any(|(inst, _)| {
        matches!(inst, MirInst::ConstInt { dst, val: 5 } if *dst == safe_div)
    }));
}

#[test]
fn dce_preserves_safepoint_loop_tick_guards_stores_and_calls() {
    let sp = span();
    let mut interner = Interner::new();
    let sym_f = interner.intern_str("helper");
    let sym_v = interner.intern_str("v");

    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let entry = b.create_block();
    let slot = b.add_local(LocalSlotMeta {
        name: sym_v,
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    b.switch_to_block(entry);
    let epoch = b.const_int(7, sp);
    let one = b.const_int(1, sp);
    let dead_a = b.const_int(99, sp);
    let _dead_sum = b.iadd(dead_a, one, sp);

    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: smallvec![(0, one)],
    });
    b.safepoint(deopt, sp);
    b.loop_backedge_tick(0, deopt, sp);
    b.guard_epoch(epoch, deopt, sp);
    let dyn_v = b.load_dyn_var(sym_v, 0, sp);
    let _guarded_i = b.guard_int(dyn_v, deopt, sp);
    b.store_local_int(slot, one, sp);
    let argv = b.word_build(0, MirTy::Fields, sp);
    let _unused_call = b.call_shell_func(sym_f, argv, sp);
    let st = b.int_to_status(one, sp);
    b.ret(st);

    let mut func = b.build_verified().expect("valid before opt");
    let stats = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));
    assert!(stats.insts_eliminated >= 2);

    let insts = &func.blocks[entry.index()].insts;
    assert!(
        insts
            .iter()
            .any(|(i, _)| matches!(i, MirInst::Safepoint { .. }))
    );
    assert!(
        insts
            .iter()
            .any(|(i, _)| matches!(i, MirInst::LoopBackedgeTick { .. }))
    );
    assert!(
        insts
            .iter()
            .any(|(i, _)| matches!(i, MirInst::GuardEpoch { .. }))
    );
    assert!(
        insts
            .iter()
            .any(|(i, _)| matches!(i, MirInst::GuardInt { .. }))
    );
    assert!(
        insts
            .iter()
            .any(|(i, _)| matches!(i, MirInst::StoreLocalInt { .. }))
    );
    assert!(
        insts
            .iter()
            .any(|(i, _)| matches!(i, MirInst::CallShellFunc { .. }))
    );
}

#[test]
fn effect_analysis_distinguishes_pure_arith_pure_inprocess_and_impure() {
    let sp = span();

    // 1. Pure arithmetic function.
    let mut b_arith = MirBuilder::new(None, DialectId::Zsh);
    let bb = b_arith.create_block();
    b_arith.switch_to_block(bb);
    let x = b_arith.const_int(3, sp);
    let y = b_arith.const_int(4, sp);
    let sum = b_arith.iadd(x, y, sp);
    let st = b_arith.int_to_status(sum, sp);
    b_arith.ret(st);
    let mut fn_arith = b_arith.build_verified().expect("valid pure_arith");
    analyze_effects(&mut fn_arith);
    assert_eq!(
        fn_arith.effects,
        EffectSummary {
            pure_arith: true,
            pure_inprocess: true,
            spawns_external: false,
            mutates_process_state: false,
            dynamic_eval: false,
            jit_eligible: true,
        }
    );

    // 2. Pure in-process function (TrimFast + echo builtin) nested inside a parent ExecSubshell.
    let mut b_sub = MirBuilder::new(None, DialectId::Zsh);
    let sb = b_sub.create_block();
    let lit = b_sub.add_literal("foo_bar");
    let pat = b_sub.add_pattern(CompiledPattern::Literal(SmallBytes::from("foo_")));
    b_sub.switch_to_block(sb);
    let s = b_sub.const_bytes(lit, sp);
    let _trimmed = b_sub.trim_fast(s, pat, TrimSide::Prefix, false, sp);
    let argv = b_sub.word_build(0, MirTy::Fields, sp);
    let echo_st = b_sub.exec_builtin_fast(BuiltinId::Echo, argv, sp);
    b_sub.ret(echo_st);
    let sub_pure = b_sub.build_verified().expect("valid pure subshell");

    // Impure child subshell containing ExecSimple.
    let mut b_impure_sub = MirBuilder::new(None, DialectId::Zsh);
    let isb = b_impure_sub.create_block();
    b_impure_sub.switch_to_block(isb);
    let imp_argv = b_impure_sub.word_build(0, MirTy::Fields, sp);
    let imp_st = b_impure_sub.exec_simple(None, imp_argv, None, sp);
    b_impure_sub.ret(imp_st);
    let sub_impure = b_impure_sub
        .build_verified()
        .expect("valid impure subshell");

    // Parent invoking pure subshell -> ExecSubshell::inprocess_pure becomes true.
    let mut b_parent_pure = MirBuilder::new(None, DialectId::Zsh);
    let sub_id = b_parent_pure.add_sub_func(sub_pure);
    let pb = b_parent_pure.create_block();
    b_parent_pure.switch_to_block(pb);
    let res = b_parent_pure.exec_subshell(sub_id, false, None, sp);
    b_parent_pure.ret(res);
    let mut fn_parent_pure = b_parent_pure.build_verified().expect("valid parent");
    let stats = optimize_mir(&mut fn_parent_pure);
    assert_eq!(verify_mir(&fn_parent_pure), Ok(()));
    assert_eq!(stats.subshells_inlined, 1);
    assert!(fn_parent_pure.sub_funcs[0].effects.pure_inprocess);
    assert!(!fn_parent_pure.sub_funcs[0].effects.pure_arith);
    assert!(fn_parent_pure.effects.pure_inprocess);
    assert!(!fn_parent_pure.effects.spawns_external);
    assert!(matches!(
        fn_parent_pure.blocks[0].insts[0].0,
        MirInst::ExecSubshell {
            inprocess_pure: true,
            ..
        }
    ));

    // Parent invoking impure subshell -> stays inprocess_pure = false, spawns_external = true.
    let mut b_parent_impure = MirBuilder::new(None, DialectId::Zsh);
    let imp_id = b_parent_impure.add_sub_func(sub_impure);
    let ipb = b_parent_impure.create_block();
    b_parent_impure.switch_to_block(ipb);
    let imp_res = b_parent_impure.exec_subshell(imp_id, false, None, sp);
    b_parent_impure.ret(imp_res);
    let mut fn_parent_impure = b_parent_impure
        .build_verified()
        .expect("valid impure parent");
    analyze_effects(&mut fn_parent_impure);
    assert!(!fn_parent_impure.effects.pure_inprocess);
    assert!(fn_parent_impure.effects.spawns_external);
    assert!(fn_parent_impure.sub_funcs[0].effects.spawns_external);
    assert!(fn_parent_impure.sub_funcs[0].effects.mutates_process_state);
    assert!(matches!(
        fn_parent_impure.blocks[0].insts[0].0,
        MirInst::ExecSubshell {
            inprocess_pure: false,
            ..
        }
    ));
}

#[test]
fn guard_epoch_hoisted_out_of_pure_loop_and_preserved_after_impure_call() {
    let sp = span();
    let mut interner = Interner::new();
    let sym_i = interner.intern_str("i");
    let sym_callee = interner.intern_str("mutate_scope");

    // 1. Pure loop with duplicate GuardEpoch in header and body (using header phi in deopt).
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let slot_i = b.add_local(LocalSlotMeta {
        name: sym_i,
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: true,
    });
    let entry = b.create_block();
    let header = b.create_loop_header();
    let body = b.create_block();
    let exit = b.create_block();

    let i_phi = b.add_block_param(header, MirTy::Int64);
    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 4,
        live_mappings: smallvec![(0, i_phi)],
    });

    b.switch_to_block(entry);
    let zero = b.const_int(0, sp);
    let one = b.const_int(1, sp);
    let limit = b.const_int(10, sp);
    let epoch = b.const_int(1, sp);
    b.jump(header, smallvec![zero]);

    b.switch_to_block(header);
    b.safepoint(deopt, sp);
    b.guard_epoch(epoch, deopt, sp);
    let cond = b.icmp(CmpOp::Lt, i_phi, limit, sp);
    b.branch(cond, body, smallvec![], exit, smallvec![]);

    b.switch_to_block(body);
    b.guard_epoch(epoch, deopt, sp);
    let next_i = b.iadd(i_phi, one, sp);
    b.store_local_int(slot_i, next_i, sp);
    b.loop_backedge_tick(0, deopt, sp);
    b.jump(header, smallvec![next_i]);

    b.switch_to_block(exit);
    let st = b.int_to_status(one, sp);
    b.ret(st);

    let mut pure_loop = b.build_verified().expect("valid pure loop");
    let stats = optimize_mir(&mut pure_loop);
    assert_eq!(verify_mir(&pure_loop), Ok(()));
    assert_eq!(stats.guards_hoisted, 1);
    assert_eq!(stats.guards_eliminated, 2);
    assert_eq!(stats.locals_promoted, 1);
    assert!(!pure_loop.local_slots[0].escapes_to_dynamic);

    let count_guards = |bb: crate::MirBlockId, f: &crate::MirFunction| {
        f.blocks[bb.index()]
            .insts
            .iter()
            .filter(|(inst, _)| matches!(inst, MirInst::GuardEpoch { .. }))
            .count()
    };
    assert_eq!(count_guards(entry, &pure_loop), 1);
    assert_eq!(count_guards(header, &pure_loop), 0);
    assert_eq!(count_guards(body, &pure_loop), 0);

    // 2. Impure loop with CallShellFunc between guards: post-call guard must stay intact.
    let mut bi = MirBuilder::new(None, DialectId::Zsh);
    let _slot_esc = bi.add_local(LocalSlotMeta {
        name: sym_i,
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let e2 = bi.create_block();
    let h2 = bi.create_loop_header();
    let body2 = bi.create_block();
    let x2 = bi.create_block();
    let p2 = bi.add_block_param(h2, MirTy::Int64);
    let d2 = bi.add_deopt_point(DeoptPoint {
        tier1_pc: 8,
        live_mappings: smallvec![(0, p2)],
    });

    bi.switch_to_block(e2);
    let z2 = bi.const_int(0, sp);
    let o2 = bi.const_int(1, sp);
    let lim2 = bi.const_int(5, sp);
    let ep2 = bi.const_int(1, sp);
    bi.jump(h2, smallvec![z2]);

    bi.switch_to_block(h2);
    bi.guard_epoch(ep2, d2, sp);
    let c2 = bi.icmp(CmpOp::Lt, p2, lim2, sp);
    bi.branch(c2, body2, smallvec![], x2, smallvec![]);

    bi.switch_to_block(body2);
    // Redundant pre-call guard should be removed; post-call guard must be preserved.
    bi.guard_epoch(ep2, d2, sp);
    let argv = bi.word_build(0, MirTy::Fields, sp);
    let _call = bi.call_shell_func(sym_callee, argv, sp);
    bi.guard_epoch(ep2, d2, sp);
    let ni2 = bi.iadd(p2, o2, sp);
    bi.jump(h2, smallvec![ni2]);

    bi.switch_to_block(x2);
    let st2 = bi.int_to_status(o2, sp);
    bi.ret(st2);

    let mut impure_loop = bi.build_verified().expect("valid impure loop");
    let stats_imp = optimize_mir(&mut impure_loop);
    assert_eq!(verify_mir(&impure_loop), Ok(()));
    assert_eq!(stats_imp.guards_hoisted, 0);
    assert_eq!(count_guards(e2, &impure_loop), 0);
    assert_eq!(count_guards(body2, &impure_loop), 1);
    // CallShellFunc forces escapes_to_dynamic = true.
    assert!(impure_loop.local_slots[0].escapes_to_dynamic);
}

#[test]
fn pattern_specialization_upgrades_simple_globs_and_keeps_complex_globs() {
    let sp = span();
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let p_lit = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("foo")));
    let p_pre = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("*baz")));
    let p_suf = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("foo*")));
    let p_mid = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("*mid*")));
    let p_cls = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("[a-z]")));
    let p_in = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("a*b")));
    let p_q = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("foo?")));
    let p_ext = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("foo*~bar")));

    let bb = b.create_block();
    b.switch_to_block(bb);
    let z = b.const_int(0, sp);
    let st = b.int_to_status(z, sp);
    b.ret(st);

    let mut func = b.build_verified().expect("valid pattern fn");
    let stats = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));
    assert_eq!(stats.patterns_specialized, 4);

    assert_eq!(
        func.patterns[p_lit as usize],
        CompiledPattern::Literal(SmallBytes::from("foo"))
    );
    assert_eq!(
        func.patterns[p_pre as usize],
        CompiledPattern::PrefixWildcard {
            suffix: SmallBytes::from("baz")
        }
    );
    assert_eq!(
        func.patterns[p_suf as usize],
        CompiledPattern::SuffixWildcard {
            prefix: SmallBytes::from("foo")
        }
    );
    assert_eq!(
        func.patterns[p_mid as usize],
        CompiledPattern::Contains(SmallBytes::from("mid"))
    );
    assert_eq!(
        func.patterns[p_cls as usize],
        CompiledPattern::Glob(SmallBytes::from("[a-z]"))
    );
    assert_eq!(
        func.patterns[p_in as usize],
        CompiledPattern::Glob(SmallBytes::from("a*b"))
    );
    assert_eq!(
        func.patterns[p_q as usize],
        CompiledPattern::Glob(SmallBytes::from("foo?"))
    );
    assert_eq!(
        func.patterns[p_ext as usize],
        CompiledPattern::Glob(SmallBytes::from("foo*~bar"))
    );
}

#[test]
fn dead_impure_branch_folded_enables_pure_arith_and_opt_is_idempotent() {
    let sp = span();
    let mut interner = Interner::new();
    let sym_v = interner.intern_str("v");
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let slot = b.add_local(LocalSlotMeta {
        name: sym_v,
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: true,
    });
    let entry = b.create_block();
    let dead_impure = b.create_block();
    let live_pure = b.create_block();

    b.switch_to_block(entry);
    let x = b.load_local_int(slot, sp);
    let one = b.const_int(1, sp);
    let x_div_1 = b.idiv(x, one, sp); // simplifies to x
    let x_minus_x = b.isub(x_div_1, x, sp); // simplifies to 0
    let always_false = b.icmp(CmpOp::Lt, x, x, sp); // folds to false
    b.store_local_int(slot, x_minus_x, sp);
    b.branch(
        always_false,
        dead_impure,
        smallvec![],
        live_pure,
        smallvec![],
    );

    b.switch_to_block(dead_impure);
    let argv = b.word_build(0, MirTy::Fields, sp);
    let imp_st = b.exec_simple(None, argv, None, sp);
    b.ret(imp_st);

    b.switch_to_block(live_pure);
    let st1 = b.int_to_status(one, sp);
    let two = b.const_int(2, sp);
    let st2 = b.int_to_status(two, sp); // same truthy constant status as st1 -> deduped
    let _ = st1;
    b.ret(st2);

    let mut func = b.build_verified().expect("valid before opt");
    let stats1 = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));
    assert_eq!(stats1.branches_folded, 1);
    assert!(func.effects.pure_arith);
    assert!(func.effects.pure_inprocess);
    assert!(func.effects.jit_eligible);
    assert!(!func.effects.spawns_external);
    assert!(!func.local_slots[0].escapes_to_dynamic);

    // Running optimize_mir a second time must be a strict no-op (idempotent).
    let stats2 = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));
    assert_eq!(stats2.total_changes(), 0);
}

#[test]
fn guard_epoch_preserved_after_store_dyn_var_and_eval_marks_dynamic_eval() {
    let sp = span();
    let mut interner = Interner::new();
    let sym_k = interner.intern_str("k");
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let _slot = b.add_local(LocalSlotMeta {
        name: sym_k,
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let entry = b.create_block();
    b.switch_to_block(entry);
    let epoch = b.const_int(3, sp);
    let val = b.const_int(9, sp);
    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: smallvec![(0, val)],
    });

    b.guard_epoch(epoch, deopt, sp);
    b.guard_epoch(epoch, deopt, sp); // duplicate before mutation -> eliminated
    b.store_dyn_var(sym_k, val, 0, sp);
    b.guard_epoch(epoch, deopt, sp); // after StoreDynVar -> must stay
    let argv = b.word_build(0, MirTy::Fields, sp);
    let st = b.exec_builtin_fast(BuiltinId::Eval, argv, sp);
    b.guard_epoch(epoch, deopt, sp); // after ExecBuiltinFast -> must stay
    b.ret(st);

    let mut func = b.build_verified().expect("valid before opt");
    let stats = optimize_mir(&mut func);
    assert_eq!(verify_mir(&func), Ok(()));
    assert_eq!(stats.guards_eliminated, 1);

    let remaining_guards = func.blocks[entry.index()]
        .insts
        .iter()
        .filter(|(i, _)| matches!(i, MirInst::GuardEpoch { .. }))
        .count();
    assert_eq!(remaining_guards, 3);
    assert!(func.effects.dynamic_eval);
    assert!(!func.effects.pure_inprocess);
    assert!(func.local_slots[0].escapes_to_dynamic);
}
