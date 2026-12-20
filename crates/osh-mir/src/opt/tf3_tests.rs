//! Targeted unit tests and 512-case 4-environment translation validation for TF-3
//! (`SwitchBytes` constant folding, dominator-scoped GVN, and pure loop-header LICM).

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
use osh_hir::TrimSide;
use proptest::prop_assert_eq;
use smallvec::{SmallVec, smallvec};

use crate::opt::optimize_mir;
use crate::{
    BuiltinId, CmpOp, CompiledPattern, DeoptPoint, LocalSlotMeta, MirBlockId, MirBuilder,
    MirFunction, MirInst, MirTerm, MirTy, SwitchTable, verify_mir,
};

fn sp() -> Span {
    Span::new(SourceId(0), 0, 1)
}

fn slot_meta(name: &str, ty: MirTy, escapes: bool) -> LocalSlotMeta {
    LocalSlotMeta {
        name: Interner::new().intern_str(name),
        speculated_ty: ty,
        escapes_to_dynamic: escapes,
    }
}

fn count_inst(func: &MirFunction, bb: MirBlockId, pred: impl Fn(&MirInst) -> bool) -> usize {
    func.blocks[bb.index()]
        .insts
        .iter()
        .filter(|(i, _)| pred(i))
        .count()
}

#[test]
fn switch_bytes_folds_first_match_default_and_skips_dynamic() {
    let s = sp();
    let build = |key: &str, dup: bool| {
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        let arm_a = b.create_block();
        let arm_b = b.create_block();
        let arm_def = b.create_block();
        let lit = b.add_literal(key);

        let mut table = SwitchTable::default();
        table.arms.push((SmallBytes::from("alpha"), arm_a));
        if dup {
            table.arms.push((SmallBytes::from("alpha"), arm_b));
        } else {
            table.arms.push((SmallBytes::from("beta"), arm_b));
        }
        let tbl = b.add_switch_table(table);

        b.switch_to_block(entry);
        let scrut = b.const_bytes(lit, s);
        b.switch_bytes(scrut, tbl, arm_def);

        for (bb, val) in [(arm_a, 1), (arm_b, 2), (arm_def, 3)] {
            b.switch_to_block(bb);
            let v = b.const_int(val, s);
            let st = b.int_to_status(v, s);
            b.ret(st);
        }
        b.build_verified().expect("valid switch MIR")
    };

    // Duplicate literal picks FIRST matching arm (`arm_a`).
    let mut f_dup = build("alpha", true);
    let stats_dup = optimize_mir(&mut f_dup);
    assert_eq!(verify_mir(&f_dup), Ok(()));
    assert_eq!(stats_dup.switches_folded, 1);
    assert!(matches!(
        f_dup.blocks[0].term,
        MirTerm::Jump { target: MirBlockId(1), ref args } if args.is_empty()
    ));

    // Unmatched literal falls through to `default_bb` (`arm_def`).
    let mut f_miss = build("gamma", false);
    let stats_miss = optimize_mir(&mut f_miss);
    assert_eq!(verify_mir(&f_miss), Ok(()));
    assert_eq!(stats_miss.switches_folded, 1);
    assert!(matches!(
        f_miss.blocks[0].term,
        MirTerm::Jump { target: MirBlockId(3), ref args } if args.is_empty()
    ));

    // Dynamic scrutinee (loaded from local slot) must NOT be folded.
    let mut bd = MirBuilder::new(None, DialectId::Zsh);
    let sl = bd.add_local(slot_meta("k", MirTy::Bytes, false));
    let entry = bd.create_block();
    let arm_a = bd.create_block();
    let arm_def = bd.create_block();
    let mut tbl = SwitchTable::default();
    tbl.arms.push((SmallBytes::from("alpha"), arm_a));
    let tid = bd.add_switch_table(tbl);
    bd.switch_to_block(entry);
    let k = bd.load_local_bytes(sl, s);
    bd.switch_bytes(k, tid, arm_def);
    for bb in [arm_a, arm_def] {
        bd.switch_to_block(bb);
        let z = bd.const_int(0, s);
        let st = bd.int_to_status(z, s);
        bd.ret(st);
    }
    let mut f_dyn = bd.build_verified().expect("valid dyn switch");
    assert_eq!(optimize_mir(&mut f_dyn).switches_folded, 0);
    assert!(matches!(f_dyn.blocks[0].term, MirTerm::SwitchBytes { .. }));
}

#[test]
fn gvn_canonicalizes_commutative_respects_dominance_and_skips_idiv() {
    let s = sp();
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    let sx = b.add_local(slot_meta("x", MirTy::Int64, false));
    let sy = b.add_local(slot_meta("y", MirTy::Int64, false));
    let ss = b.add_local(slot_meta("s", MirTy::Bytes, false));
    let st_slot = b.add_local(slot_meta("t", MirTy::Bytes, false));
    let pat = b.add_pattern(CompiledPattern::Literal(SmallBytes::from("foo")));
    let entry = b.create_block();
    let then_bb = b.create_block();
    let else_bb = b.create_block();
    let merge = b.create_block();
    let res_p = b.add_block_param(merge, MirTy::Int64);

    b.switch_to_block(entry);
    let x = b.load_local_int(sx, s);
    let y = b.load_local_int(sy, s);
    let sb = b.load_local_bytes(ss, s);
    let tb = b.load_local_bytes(st_slot, s);
    let add1 = b.iadd(x, y, s);
    let mul1 = b.imul(x, y, s);
    let sub1 = b.isub(x, y, s);
    let eq1 = b.icmp(CmpOp::Eq, x, y, s);
    let ne1 = b.icmp(CmpOp::Ne, x, y, s);
    let beq1 = b.bytes_eq(sb, tb, s);
    let len1 = b.bytes_len(sb, s);
    let pm1 = b.pattern_match(sb, pat, s);
    let tr1 = b.trim_fast(sb, pat, TrimSide::Prefix, false, s);
    let d1 = b.idiv(x, y, s);
    let d2 = b.idiv(x, y, s);
    let de0 = b.add_deopt_point(DeoptPoint {
        tier1_pc: 1,
        live_mappings: smallvec![(0, sub1), (1, eq1), (2, ne1), (3, beq1), (4, pm1), (5, tr1),],
    });
    b.safepoint(de0, s);
    let cond = b.icmp(CmpOp::Lt, x, y, s);
    b.branch(cond, then_bb, smallvec![], else_bb, smallvec![]);

    b.switch_to_block(then_bb);
    // Commutative duplicates of entry expressions MUST be eliminated.
    let add2 = b.iadd(y, x, s);
    let mul2 = b.imul(y, x, s);
    let eq2 = b.icmp(CmpOp::Eq, y, x, s);
    let ne2 = b.icmp(CmpOp::Ne, y, x, s);
    let beq2 = b.bytes_eq(tb, sb, s);
    let len2 = b.bytes_len(sb, s);
    let pm2 = b.pattern_match(sb, pat, s);
    let tr2 = b.trim_fast(sb, pat, TrimSide::Prefix, false, s);
    let de1 = b.add_deopt_point(DeoptPoint {
        tier1_pc: 2,
        live_mappings: smallvec![(1, eq2), (2, ne2), (3, beq2), (4, pm2), (5, tr2)],
    });
    b.safepoint(de1, s);
    // Non-commutative `y - x` must NOT alias `x - y`.
    let sib = b.isub(y, x, s);
    let t_sum = b.iadd(add2, mul2, s);
    let t_sum2 = b.iadd(t_sum, len2, s);
    let t_sum3 = b.iadd(t_sum2, sib, s);
    let t_sum4 = b.iadd(t_sum3, d1, s);
    b.jump(merge, smallvec![t_sum4]);

    b.switch_to_block(else_bb);
    // Sibling branch computes the same `y - x`: must NOT reuse `then_bb`'s `sib`.
    let sib_else = b.isub(y, x, s);
    let e_sum = b.iadd(add1, mul1, s);
    let e_sum2 = b.iadd(e_sum, len1, s);
    let e_sum3 = b.iadd(e_sum2, sib_else, s);
    let e_sum4 = b.iadd(e_sum3, d2, s);
    b.jump(merge, smallvec![e_sum4]);

    b.switch_to_block(merge);
    let st = b.int_to_status(res_p, s);
    b.ret(st);

    let mut f = b.build_verified().expect("valid GVN MIR");
    let stats = optimize_mir(&mut f);
    assert_eq!(verify_mir(&f), Ok(()));
    assert_eq!(stats.gvn_eliminated, 8, "got {stats:?}");
    // All 8 dominating pure duplicates in `then_bb` vanished, while `y - x` stayed in both.
    assert_eq!(
        count_inst(&f, then_bb, |i| matches!(
            i,
            MirInst::BytesLen { .. }
                | MirInst::BytesEq { .. }
                | MirInst::PatternMatch { .. }
                | MirInst::TrimFast { .. }
        )),
        0
    );
    assert_eq!(
        count_inst(&f, then_bb, |i| matches!(i, MirInst::ISub { .. })),
        1
    );
    assert_eq!(
        count_inst(&f, else_bb, |i| matches!(i, MirInst::ISub { .. })),
        1
    );
    // Potentially trapping `IDiv` must NEVER be CSE'd across entry.
    assert_eq!(
        count_inst(&f, entry, |i| matches!(i, MirInst::IDiv { .. })),
        2
    );

    // Ping-pong safety: 2 intervening TrimFast calls on same `pat` must block CSE.
    let mut bt = MirBuilder::new(None, DialectId::Zsh);
    let s1 = bt.add_local(slot_meta("a", MirTy::Bytes, false));
    let s2 = bt.add_local(slot_meta("b", MirTy::Bytes, false));
    let s3 = bt.add_local(slot_meta("c", MirTy::Bytes, false));
    let p0 = bt.add_pattern(CompiledPattern::Literal(SmallBytes::from("x")));
    let eb = bt.create_block();
    bt.switch_to_block(eb);
    let va = bt.load_local_bytes(s1, s);
    let vb = bt.load_local_bytes(s2, s);
    let vc = bt.load_local_bytes(s3, s);
    let t1 = bt.trim_fast(va, p0, TrimSide::Prefix, false, s);
    let t2 = bt.trim_fast(vb, p0, TrimSide::Prefix, false, s);
    let t3 = bt.trim_fast(vc, p0, TrimSide::Prefix, false, s);
    let t4 = bt.trim_fast(va, p0, TrimSide::Prefix, false, s);
    let l1 = bt.bytes_len(t1, s);
    let l2 = bt.bytes_len(t2, s);
    let l3 = bt.bytes_len(t3, s);
    let l4 = bt.bytes_len(t4, s);
    let sm1 = bt.iadd(l1, l2, s);
    let sm2 = bt.iadd(l3, l4, s);
    let sm = bt.iadd(sm1, sm2, s);
    let ret = bt.int_to_status(sm, s);
    bt.ret(ret);
    let mut ft = bt.build_verified().expect("valid ping-pong MIR");
    let _ = optimize_mir(&mut ft);
    assert_eq!(verify_mir(&ft), Ok(()));
    assert_eq!(
        count_inst(&ft, eb, |i| matches!(i, MirInst::TrimFast { .. })),
        4
    );
}

#[test]
fn pure_licm_hoists_header_invariants_and_respects_branches_and_purity() {
    let s = sp();
    let build_loop = |in_branch: bool, impure: bool, write_s: bool| {
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let ss = b.add_local(slot_meta("s", MirTy::Bytes, false));
        let sk = b.add_local(slot_meta("k", MirTy::Int64, false));
        let pat = b.add_pattern(CompiledPattern::Literal(SmallBytes::from("foo")));
        let entry = b.create_block();
        let header = b.create_loop_header();
        let body = b.create_block();
        let exit = b.create_block();
        let i_phi = b.add_block_param(header, MirTy::Int64);
        let acc_phi = b.add_block_param(header, MirTy::Int64);
        let s_phi = b.add_block_param(header, MirTy::Bytes);

        b.switch_to_block(entry);
        let z = b.const_int(0, s);
        let o = b.const_int(1, s);
        let lim = b.const_int(5, s);
        let s0 = b.load_local_bytes(ss, s);
        let k0 = b.load_local_int(sk, s);
        b.jump(header, smallvec![z, k0, s0]);

        b.switch_to_block(header);
        let mut h_acc = acc_phi;
        if !in_branch {
            let slen = b.bytes_len(s_phi, s);
            let tr = b.trim_fast(s_phi, pat, TrimSide::Prefix, false, s);
            let tlen = b.bytes_len(tr, s);
            let both = b.iadd(slen, tlen, s);
            h_acc = b.iadd(h_acc, both, s);
        }
        let cond = b.icmp(CmpOp::Lt, i_phi, lim, s);
        b.branch(cond, body, smallvec![], exit, smallvec![]);

        b.switch_to_block(body);
        let mut next_acc = h_acc;
        let mut next_s = s_phi;
        if in_branch {
            let slen = b.bytes_len(s_phi, s);
            let tr = b.trim_fast(s_phi, pat, TrimSide::Prefix, false, s);
            let tlen = b.bytes_len(tr, s);
            let both = b.iadd(slen, tlen, s);
            next_acc = b.iadd(next_acc, both, s);
        }
        if write_s {
            let lit = b.add_literal("bar");
            let bval = b.const_bytes(lit, s);
            next_s = b.bytes_copy(bval, ss, s);
        }
        if impure {
            let argv = b.word_build(0, MirTy::Fields, s);
            let _ = b.exec_builtin_fast(BuiltinId::True, argv, s);
        }
        let next_i = b.iadd(i_phi, o, s);
        b.jump(header, smallvec![next_i, next_acc, next_s]);

        b.switch_to_block(exit);
        let st = b.int_to_status(h_acc, s);
        b.ret(st);
        let _ = pat;
        (
            b.build_verified().expect("valid LICM MIR"),
            entry,
            header,
            body,
        )
    };

    // Header-guaranteed pure invariants hoist cleanly out of loop header into preheader.
    let (mut f_ok, entry, header, _body) = build_loop(false, false, false);
    let stats_ok = optimize_mir(&mut f_ok);
    assert_eq!(verify_mir(&f_ok), Ok(()));
    assert!(stats_ok.pure_hoisted >= 4, "got {stats_ok:?}");
    assert_eq!(
        count_inst(&f_ok, header, |i| matches!(
            i,
            MirInst::BytesLen { .. } | MirInst::TrimFast { .. }
        )),
        0
    );
    assert_eq!(
        count_inst(&f_ok, entry, |i| matches!(i, MirInst::TrimFast { .. })),
        1
    );
    assert_eq!(
        count_inst(&f_ok, entry, |i| matches!(i, MirInst::BytesLen { .. })),
        2
    );
    // Idempotent on second run.
    assert_eq!(optimize_mir(&mut f_ok).total_changes(), 0);

    // Conditional branch body must NOT be speculatively hoisted.
    let (mut f_br, _, _, body_br) = build_loop(true, false, false);
    assert_eq!(optimize_mir(&mut f_br).pure_hoisted, 0);
    assert_eq!(
        count_inst(&f_br, body_br, |i| matches!(i, MirInst::BytesLen { .. })),
        2
    );

    // Epoch-impure loop must NOT hoist pure ops.
    let (mut f_imp, _, _, _) = build_loop(false, true, false);
    assert_eq!(optimize_mir(&mut f_imp).pure_hoisted, 0);

    // Mutated bytes slot must NOT hoist BytesLen/TrimFast.
    let (mut f_ws, _, hdr_ws, _) = build_loop(false, false, true);
    let _ = optimize_mir(&mut f_ws);
    assert_eq!(verify_mir(&f_ws), Ok(()));
    assert_eq!(
        count_inst(&f_ws, hdr_ws, |i| matches!(
            i,
            MirInst::BytesLen { .. } | MirInst::TrimFast { .. }
        )),
        3
    );

    // Counted-loop topology: `entry -> header -> pre -> body -> latch -> mark_ran -> header`.
    let mut bc = MirBuilder::new(None, DialectId::Zsh);
    let cs = bc.add_local(slot_meta("s", MirTy::Bytes, false));
    let cp = bc.add_pattern(CompiledPattern::Literal(SmallBytes::from("foo")));
    let [ce, cpre, clatch, cmr, cex] = [0; 5].map(|_| bc.create_block());
    let (ch, cbody) = (bc.create_loop_header(), bc.create_loop_header());
    let [hs, bs, ls, ms] = [ch, cbody, clatch, cmr].map(|bb| bc.add_block_param(bb, MirTy::Bytes));
    let [hi, bi, li, mi] = [ch, cbody, clatch, cmr].map(|bb| bc.add_block_param(bb, MirTy::Int64));
    bc.switch_to_block(ce);
    let (z, o, lim) = (bc.const_int(0, s), bc.const_int(1, s), bc.const_int(4, s));
    let s0 = bc.load_local_bytes(cs, s);
    bc.jump(ch, smallvec![s0, z]);
    bc.switch_to_block(ch);
    let hc = bc.icmp(CmpOp::Lt, hi, lim, s);
    bc.branch(hc, cpre, smallvec![], cex, smallvec![]);
    bc.switch_to_block(cpre);
    bc.jump(cbody, smallvec![hs, hi]);
    bc.switch_to_block(cbody);
    let tr = bc.trim_fast(bs, cp, TrimSide::Prefix, false, s);
    let tl = bc.bytes_len(tr, s);
    let ni = bc.iadd(bi, tl, s);
    bc.jump(clatch, smallvec![bs, ni]);
    bc.switch_to_block(clatch);
    let lc = bc.icmp(CmpOp::Lt, li, lim, s);
    bc.branch(lc, cbody, smallvec![ls, li], cmr, smallvec![ls, li]);
    bc.switch_to_block(cmr);
    bc.jump(ch, smallvec![ms, mi]);
    bc.switch_to_block(cex);
    let st = bc.int_to_status(o, s);
    bc.ret(st);
    let mut fc = bc.build_verified().expect("valid counted LICM MIR");
    let sc = optimize_mir(&mut fc);
    assert_eq!(verify_mir(&fc), Ok(()));
    assert!(sc.pure_hoisted >= 2, "got {sc:?}");
    assert_eq!(
        count_inst(&fc, cbody, |i| matches!(
            i,
            MirInst::TrimFast { .. } | MirInst::BytesLen { .. }
        )),
        0
    );
    assert_eq!(
        count_inst(&fc, cpre, |i| matches!(i, MirInst::TrimFast { .. })),
        1
    );
    assert_eq!(
        count_inst(&fc, cpre, |i| matches!(i, MirInst::BytesLen { .. })),
        1
    );
}

#[derive(Clone, Eq, PartialEq, Debug)]
enum BvVal {
    Int(i64),
    Bool(bool),
    Status(i32),
    Bytes(Vec<u8>),
}

#[derive(Clone, Eq, PartialEq, Debug)]
enum BvOutcome {
    Ret(i32, Vec<i64>),
    Deopt(u32, Vec<i64>),
    DivDeopt,
}

fn get_i(vals: &[Option<BvVal>], v: crate::MirVal) -> i64 {
    match vals[v.index()] {
        Some(BvVal::Int(n)) => n,
        _ => panic!("expected Int"),
    }
}

fn get_b(vals: &[Option<BvVal>], v: crate::MirVal) -> &[u8] {
    match &vals[v.index()] {
        Some(BvVal::Bytes(b)) => b,
        _ => panic!("expected Bytes"),
    }
}

fn eval_bytes_mir(
    func: &MirFunction,
    init_slots: &[i64],
    init_bytes: &[&[u8]],
    scope_epoch: i64,
    pending_sig: u64,
) -> BvOutcome {
    let mut vals: Vec<Option<BvVal>> = vec![None; func.val_types.len()];
    let mut slots = init_slots.to_vec();
    let mut bslots: Vec<Vec<u8>> = init_bytes.iter().map(|b| b.to_vec()).collect();
    let mut bb = MirBlockId(0);
    let jump = |vals: &mut [Option<BvVal>], target: MirBlockId, args: &[crate::MirVal]| {
        let ev: SmallVec<[BvVal; 4]> = args
            .iter()
            .map(|a| vals[a.index()].clone().expect("def"))
            .collect();
        for (&(p, _), v) in func.blocks[target.index()].params.iter().zip(ev) {
            vals[p.index()] = Some(v);
        }
        target
    };
    for _ in 0..512 {
        let block = &func.blocks[bb.index()];
        for (inst, _) in &block.insts {
            match *inst {
                MirInst::ConstInt { dst, val } => vals[dst.index()] = Some(BvVal::Int(val)),
                MirInst::ConstBytes { dst, lit } => {
                    let bytes = func.literals[lit as usize].as_bytes().to_vec();
                    vals[dst.index()] = Some(BvVal::Bytes(bytes));
                }
                MirInst::LoadLocalInt { dst, slot } => {
                    vals[dst.index()] = Some(BvVal::Int(slots[slot.index()]));
                }
                MirInst::StoreLocalInt { slot, val } => slots[slot.index()] = get_i(&vals, val),
                MirInst::LoadLocalBytes { dst, slot } => {
                    let b = bslots[slot.index() - init_slots.len()].clone();
                    vals[dst.index()] = Some(BvVal::Bytes(b));
                }
                MirInst::StoreLocalBytes { slot, val } => {
                    bslots[slot.index() - init_slots.len()] = get_b(&vals, val).to_vec();
                }
                MirInst::IAdd { dst, lhs, rhs } => {
                    let r = get_i(&vals, lhs).wrapping_add(get_i(&vals, rhs));
                    vals[dst.index()] = Some(BvVal::Int(r));
                }
                MirInst::ISub { dst, lhs, rhs } => {
                    let r = get_i(&vals, lhs).wrapping_sub(get_i(&vals, rhs));
                    vals[dst.index()] = Some(BvVal::Int(r));
                }
                MirInst::IMul { dst, lhs, rhs } => {
                    let r = get_i(&vals, lhs).wrapping_mul(get_i(&vals, rhs));
                    vals[dst.index()] = Some(BvVal::Int(r));
                }
                MirInst::IDiv { dst, lhs, rhs } => {
                    let (a, b) = (get_i(&vals, lhs), get_i(&vals, rhs));
                    if b == 0 || (a == i64::MIN && b == -1) {
                        return BvOutcome::DivDeopt;
                    }
                    vals[dst.index()] = Some(BvVal::Int(a / b));
                }
                MirInst::ICmp { dst, op, lhs, rhs } => {
                    let (a, b) = (get_i(&vals, lhs), get_i(&vals, rhs));
                    let ok = match op {
                        CmpOp::Eq => a == b,
                        CmpOp::Ne => a != b,
                        CmpOp::Lt => a < b,
                        CmpOp::Le => a <= b,
                        CmpOp::Gt => a > b,
                        CmpOp::Ge => a >= b,
                    };
                    vals[dst.index()] = Some(BvVal::Bool(ok));
                }
                MirInst::BoolNot { dst, src } => {
                    let Some(BvVal::Bool(f)) = vals[src.index()] else {
                        panic!("expected Bool");
                    };
                    vals[dst.index()] = Some(BvVal::Bool(!f));
                }
                MirInst::IntToStatus { dst, src } => {
                    vals[dst.index()] = Some(BvVal::Status(i32::from(get_i(&vals, src) == 0)));
                }
                MirInst::BytesLen { dst, src } => {
                    vals[dst.index()] = Some(BvVal::Int(get_b(&vals, src).len() as i64));
                }
                MirInst::BytesEq { dst, lhs, rhs } => {
                    vals[dst.index()] = Some(BvVal::Bool(get_b(&vals, lhs) == get_b(&vals, rhs)));
                }
                MirInst::PatternMatch { dst, src, pat } => {
                    let b = get_b(&vals, src);
                    let m = match &func.patterns[pat as usize] {
                        CompiledPattern::Literal(l) => b == l.as_bytes(),
                        CompiledPattern::SuffixWildcard { prefix } => {
                            b.starts_with(prefix.as_bytes())
                        }
                        _ => false,
                    };
                    vals[dst.index()] = Some(BvVal::Bool(m));
                }
                MirInst::TrimFast {
                    dst,
                    src,
                    pat,
                    side,
                    ..
                } => {
                    let b = get_b(&vals, src);
                    let out = match (&func.patterns[pat as usize], side) {
                        (CompiledPattern::Literal(l), TrimSide::Prefix) => {
                            b.strip_prefix(l.as_bytes()).unwrap_or(b)
                        }
                        (CompiledPattern::Literal(l), TrimSide::Suffix) => {
                            b.strip_suffix(l.as_bytes()).unwrap_or(b)
                        }
                        _ => b,
                    }
                    .to_vec();
                    vals[dst.index()] = Some(BvVal::Bytes(out));
                }
                MirInst::GuardEpoch {
                    expected_epoch_val,
                    deopt,
                } => {
                    if scope_epoch != get_i(&vals, expected_epoch_val) {
                        return BvOutcome::Deopt(func.deopt_points[deopt.index()].tier1_pc, slots);
                    }
                }
                MirInst::Safepoint { deopt } if pending_sig != 0 => {
                    return BvOutcome::Deopt(func.deopt_points[deopt.index()].tier1_pc, slots);
                }
                MirInst::Safepoint { .. } => {}
                ref other => panic!("unexpected inst in tf3 TV: {other:?}"),
            }
        }
        bb = match &block.term {
            MirTerm::Jump { target, args } => jump(&mut vals, *target, args),
            MirTerm::Branch {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let Some(BvVal::Bool(c)) = vals[cond.index()] else {
                    panic!("expected Bool");
                };
                if c {
                    jump(&mut vals, *then_bb, then_args)
                } else {
                    jump(&mut vals, *else_bb, else_args)
                }
            }
            MirTerm::SwitchBytes {
                scrutinee,
                table,
                default_bb,
            } => {
                let key = get_b(&vals, *scrutinee);
                func.switch_tables[*table as usize]
                    .arms
                    .iter()
                    .find_map(|(lit, tgt)| (lit.as_bytes() == key).then_some(*tgt))
                    .unwrap_or(*default_bb)
            }
            MirTerm::Return { status } => {
                let Some(BvVal::Status(st)) = vals[status.index()] else {
                    panic!("expected Status");
                };
                return BvOutcome::Ret(st, slots);
            }
        };
    }
    panic!("tf3 TV step limit exceeded");
}

fn tf3_proptest_config() -> proptest::prelude::ProptestConfig {
    proptest::prelude::ProptestConfig {
        cases: if cfg!(miri) { 4 } else { 512 },
        failure_persistence: None,
        ..proptest::prelude::ProptestConfig::default()
    }
}

proptest::proptest! {
    #![proptest_config(tf3_proptest_config())]

    #[test]
    fn tf3_passes_preserve_bytes_switch_gvn_licm_semantics(
        init_x in -16i64..=16i64,
        init_y in -16i64..=16i64,
        loop_bound in 0i64..=4i64,
        expected_epoch in -2i64..=2i64,
        key_idx in 0usize..4,
        dyn_switch in proptest::prelude::any::<bool>(),
        dup_arm in proptest::prelude::any::<bool>(),
        swap_comm in proptest::prelude::any::<bool>(),
        use_loop in proptest::prelude::any::<bool>(),
        pat_idx in 0usize..2,
    ) {
        let keys = ["alpha", "beta", "gamma", "foobar"];
        let pats = ["foo", "bar"];
        let s = sp();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let sx = b.add_local(slot_meta("x", MirTy::Int64, false));
        let sy = b.add_local(slot_meta("y", MirTy::Int64, false));
        let ss = b.add_local(slot_meta("s", MirTy::Bytes, false));
        let pat = b.add_pattern(CompiledPattern::Literal(SmallBytes::from(pats[pat_idx])));
        let lit_k = b.add_literal(keys[key_idx]);

        let [entry, arm0, arm1, arm_def, body, exit] = [0; 6].map(|_| b.create_block());
        let header = b.create_loop_header();
        let [i_phi, acc_phi] = [0; 2].map(|_| b.add_block_param(header, MirTy::Int64));
        let s_phi = b.add_block_param(header, MirTy::Bytes);

        let mut table = SwitchTable::default();
        table.arms.push((SmallBytes::from("alpha"), arm0));
        if dup_arm {
            table.arms.push((SmallBytes::from("alpha"), arm1));
        }
        table.arms.push((SmallBytes::from("beta"), arm1));
        let tid = b.add_switch_table(table);

        b.switch_to_block(entry);
        let ep = b.const_int(expected_epoch, s);
        let x = b.load_local_int(sx, s);
        let y = b.load_local_int(sy, s);
        let sb = b.load_local_bytes(ss, s);
        let d0 = b.add_deopt_point(DeoptPoint { tier1_pc: 7, live_mappings: smallvec![(0, x)] });
        b.guard_epoch(ep, d0, s);
        let a1 = b.iadd(x, y, s);
        let a2 = if swap_comm { b.iadd(y, x, s) } else { b.iadd(x, y, s) };
        let m1 = b.imul(x, y, s);
        let m2 = if swap_comm { b.imul(y, x, s) } else { b.imul(x, y, s) };
        let sum_a = b.iadd(a1, a2, s);
        let sum_m = b.iadd(m1, m2, s);
        let base = b.iadd(sum_a, sum_m, s);
        b.store_local_int(sx, base, s);
        let scrut = if dyn_switch { sb } else { b.const_bytes(lit_k, s) };
        b.switch_bytes(scrut, tid, arm_def);

        for (arm_bb, bonus) in [(arm0, 10), (arm1, 20), (arm_def, 30)] {
            b.switch_to_block(arm_bb);
            let bv = b.const_int(bonus, s);
            let s1 = b.iadd(base, bv, s);
            b.store_local_int(sy, s1, s);
            if use_loop {
                let z = b.const_int(0, s);
                b.jump(header, smallvec![z, s1, sb]);
            } else {
                let l1 = b.bytes_len(sb, s);
                let l2 = b.bytes_len(sb, s);
                let p1 = b.pattern_match(sb, pat, s);
                let _ = p1;
                let tot = b.iadd(l1, l2, s);
                let fin = b.iadd(s1, tot, s);
                b.store_local_int(sx, fin, s);
                let st = b.int_to_status(fin, s);
                b.ret(st);
            }
        }

        b.switch_to_block(header);
        let d1 = b.add_deopt_point(DeoptPoint { tier1_pc: 11, live_mappings: smallvec![(0, i_phi)] });
        b.safepoint(d1, s);
        let lim = b.const_int(loop_bound, s);
        let slen = b.bytes_len(s_phi, s);
        let tr = b.trim_fast(s_phi, pat, TrimSide::Prefix, false, s);
        let tlen = b.bytes_len(tr, s);
        let h_tot = b.iadd(slen, tlen, s);
        let h_acc = b.iadd(acc_phi, h_tot, s);
        let cond = b.icmp(CmpOp::Lt, i_phi, lim, s);
        b.branch(cond, body, smallvec![], exit, smallvec![]);

        b.switch_to_block(body);
        let one = b.const_int(1, s);
        let next_i = b.iadd(i_phi, one, s);
        b.jump(header, smallvec![next_i, h_acc, s_phi]);

        b.switch_to_block(exit);
        b.store_local_int(sx, h_acc, s);
        let st = b.int_to_status(h_acc, s);
        b.ret(st);

        let before = b.build_verified().expect("valid tf3 TV MIR");
        let mut after = before.clone();
        let _ = optimize_mir(&mut after);
        prop_assert_eq!(verify_mir(&after), Ok(()));

        let envs = [
            (expected_epoch, 0u64),
            (expected_epoch.wrapping_add(1), 0u64),
            (expected_epoch, 1u64),
            (expected_epoch.wrapping_add(1), 1u64),
        ];
        for (ep_val, sig) in envs {
            let out_b = eval_bytes_mir(&before, &[init_x, init_y], &[keys[key_idx].as_bytes()], ep_val, sig);
            let out_a = eval_bytes_mir(&after, &[init_x, init_y], &[keys[key_idx].as_bytes()], ep_val, sig);
            prop_assert_eq!(out_b, out_a);
        }
    }
}
