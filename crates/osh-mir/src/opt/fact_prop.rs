//! Dominator-scoped integer fact propagation and non-escaping local load forwarding.
//!
//! Walks the dominator tree in preorder with an undo log (no per-block map clones).
//! Propagates [`IntFact`] ranges from `ConstInt` and single-predecessor `Branch` edges
//! conditioned on `ICmp` (or negated `ICmp`), and forwards redundant `LoadLocalInt` /
//! `LoadLocalBytes` on non-escaping slots to their dominating SSA value.

use smallvec::SmallVec;

use crate::ir::{MirFunction, MirInst, MirTerm};
use crate::opt::compute_rpo;
use crate::types::{CmpOp, MirBlockId, MirTy, MirVal};
use crate::verify::dom::Dominators;

/// Counters returned by [`run`].
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub(crate) struct FactPropStats {
    pub(crate) facts_folded: usize,
    pub(crate) loads_forwarded: usize,
}

impl FactPropStats {
    pub(crate) const fn any_change(self) -> bool {
        self.facts_folded > 0 || self.loads_forwarded > 0
    }
}

/// Signed 64-bit interval and zero-exclusion fact for an SSA `Int64` value.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
struct IntFact {
    min: i64,
    max: i64,
    non_zero: bool,
}

impl IntFact {
    const TOP: Self = Self {
        min: i64::MIN,
        max: i64::MAX,
        non_zero: false,
    };

    const fn exact(val: i64) -> Self {
        Self {
            min: val,
            max: val,
            non_zero: val != 0,
        }
    }

    const fn is_exact(self) -> Option<i64> {
        if self.min == self.max {
            Some(self.min)
        } else {
            None
        }
    }

    const fn normalize(mut self) -> Option<Self> {
        if self.non_zero && self.min == 0 {
            self.min = 1;
        }
        if self.non_zero && self.max == 0 {
            self.max = -1;
        }
        if self.min > self.max {
            return None;
        }
        self.non_zero |= self.min > 0 || self.max < 0;
        Some(self)
    }

    fn refine_by_cmp(mut self, op: CmpOp, rhs: Self) -> Option<Self> {
        match op {
            CmpOp::Eq => {
                self.min = self.min.max(rhs.min);
                self.max = self.max.min(rhs.max);
                self.non_zero |= rhs.non_zero;
            }
            CmpOp::Ne => {
                if let Some(c) = rhs.is_exact() {
                    self.non_zero |= c == 0;
                    if self.min == c {
                        self.min = c.checked_add(1)?;
                    }
                    if self.max == c {
                        self.max = c.checked_sub(1)?;
                    }
                }
            }
            CmpOp::Lt => self.max = self.max.min(rhs.max.checked_sub(1)?),
            CmpOp::Le => self.max = self.max.min(rhs.max),
            CmpOp::Gt => self.min = self.min.max(rhs.min.checked_add(1)?),
            CmpOp::Ge => self.min = self.min.max(rhs.min),
        }
        self.normalize()
    }

    const fn eval_cmp(op: CmpOp, lhs: Self, rhs: Self) -> Option<bool> {
        match op {
            CmpOp::Eq => {
                if let (Some(a), Some(b)) = (lhs.is_exact(), rhs.is_exact()) {
                    Some(a == b)
                } else if lhs.max < rhs.min
                    || rhs.max < lhs.min
                    || (lhs.non_zero && matches!(rhs.is_exact(), Some(0)))
                    || (rhs.non_zero && matches!(lhs.is_exact(), Some(0)))
                {
                    Some(false)
                } else {
                    None
                }
            }
            CmpOp::Ne => match Self::eval_cmp(CmpOp::Eq, lhs, rhs) {
                Some(v) => Some(!v),
                None => None,
            },
            CmpOp::Lt if lhs.max < rhs.min => Some(true),
            CmpOp::Lt if lhs.min >= rhs.max => Some(false),
            CmpOp::Le if lhs.max <= rhs.min => Some(true),
            CmpOp::Le if lhs.min > rhs.max => Some(false),
            CmpOp::Gt => Self::eval_cmp(CmpOp::Lt, rhs, lhs),
            CmpOp::Ge => Self::eval_cmp(CmpOp::Le, rhs, lhs),
            CmpOp::Lt | CmpOp::Le => None,
        }
    }

    fn add(self, rhs: Self) -> Option<Self> {
        let (min, max) = (
            self.min.checked_add(rhs.min)?,
            self.max.checked_add(rhs.max)?,
        );
        Self {
            min,
            max,
            non_zero: false,
        }
        .normalize()
    }

    fn sub(self, rhs: Self) -> Option<Self> {
        let (min, max) = (
            self.min.checked_sub(rhs.max)?,
            self.max.checked_sub(rhs.min)?,
        );
        Self {
            min,
            max,
            non_zero: false,
        }
        .normalize()
    }
}

#[derive(Copy, Clone, Debug)]
struct CondDef {
    op: CmpOp,
    lhs: MirVal,
    rhs: MirVal,
}

#[derive(Copy, Clone, Debug)]
enum UndoEntry {
    Int(MirVal, Option<IntFact>),
    Slot(usize, Option<MirVal>),
}

struct FactTable {
    int_facts: Vec<Option<IntFact>>,
    slot_facts: Vec<Option<MirVal>>,
    slot_escapes: Vec<bool>,
    cond_defs: Vec<Option<CondDef>>,
    alias: Vec<Option<MirVal>>,
    any_alias: bool,
    undo: Vec<UndoEntry>,
}

impl FactTable {
    fn new(func: &MirFunction) -> Self {
        let vc = func.val_types.len();
        Self {
            int_facts: vec![None; vc],
            slot_facts: vec![None; func.local_slots.len()],
            slot_escapes: func
                .local_slots
                .iter()
                .map(|m| m.escapes_to_dynamic)
                .collect(),
            cond_defs: vec![None; vc],
            alias: vec![None; vc],
            any_alias: false,
            undo: Vec::new(),
        }
    }

    fn rollback(&mut self, mark: usize) {
        while self.undo.len() > mark {
            match self.undo.pop() {
                Some(UndoEntry::Int(val, prev)) => self.int_facts[val.index()] = prev,
                Some(UndoEntry::Slot(slot, prev)) => self.slot_facts[slot] = prev,
                None => break,
            }
        }
    }

    fn get_int(&self, val: MirVal) -> IntFact {
        self.int_facts
            .get(val.index())
            .and_then(|f| *f)
            .unwrap_or(IntFact::TOP)
    }

    fn set_int(&mut self, val: MirVal, fact: IntFact) {
        let i = val.index();
        if i < self.int_facts.len() && self.int_facts[i] != Some(fact) {
            self.undo.push(UndoEntry::Int(val, self.int_facts[i]));
            self.int_facts[i] = Some(fact);
        }
    }

    fn set_slot(&mut self, slot: usize, val: Option<MirVal>) {
        if slot < self.slot_facts.len() && !self.slot_escapes[slot] && self.slot_facts[slot] != val
        {
            self.undo.push(UndoEntry::Slot(slot, self.slot_facts[slot]));
            self.slot_facts[slot] = val;
        }
    }

    fn clear_all_slots(&mut self) {
        for slot in 0..self.slot_facts.len() {
            if let Some(prev) = self.slot_facts[slot] {
                self.undo.push(UndoEntry::Slot(slot, Some(prev)));
                self.slot_facts[slot] = None;
            }
        }
    }

    fn record_alias(&mut self, dst: MirVal, target: MirVal) {
        let canon = resolve_alias(&self.alias, target);
        if canon != dst {
            self.alias[dst.index()] = Some(canon);
            self.any_alias = true;
            if let Some(fact) = self.int_facts.get(canon.index()).and_then(|f| *f) {
                self.set_int(dst, fact);
            }
        }
    }

    fn refine_edge(&mut self, pred_term: &MirTerm, target: MirBlockId) {
        let MirTerm::Branch {
            cond,
            then_bb,
            else_bb,
            ..
        } = *pred_term
        else {
            return;
        };
        if then_bb == else_bb || (target != then_bb && target != else_bb) {
            return;
        }
        let c_cond = resolve_alias(&self.alias, cond);
        let Some(def) = self.cond_defs.get(c_cond.index()).and_then(|d| *d) else {
            return;
        };
        let op = if target == then_bb {
            def.op
        } else {
            negate_cmp(def.op)
        };
        let (lhs, rhs) = (
            resolve_alias(&self.alias, def.lhs),
            resolve_alias(&self.alias, def.rhs),
        );
        let (lf, rf) = (self.get_int(lhs), self.get_int(rhs));
        // Skip dead contradictory edges rather than recording empty/invalid ranges.
        let (Some(nl), Some(nr)) = (lf.refine_by_cmp(op, rf), rf.refine_by_cmp(swap_cmp(op), lf))
        else {
            return;
        };
        if nl != lf {
            self.set_int(lhs, nl);
        }
        if nr != rf {
            self.set_int(rhs, nr);
        }
    }

    fn process_inst(&mut self, inst: &mut MirInst, val_types: &[MirTy], stats: &mut FactPropStats) {
        rewrite_uses(inst, &self.alias);
        match *inst {
            MirInst::ConstInt { dst, val } => self.set_int(dst, IntFact::exact(val)),
            MirInst::IAdd { dst, lhs, rhs } => {
                if let Some(f) = self.get_int(lhs).add(self.get_int(rhs)) {
                    self.set_int(dst, f);
                }
            }
            MirInst::ISub { dst, lhs, rhs } => {
                if let Some(f) = self.get_int(lhs).sub(self.get_int(rhs)) {
                    self.set_int(dst, f);
                }
            }
            MirInst::ICmp {
                dst,
                ref mut op,
                lhs,
                ref mut rhs,
            } => {
                let implied = if lhs == *rhs {
                    Some(matches!(*op, CmpOp::Eq | CmpOp::Le | CmpOp::Ge))
                } else {
                    IntFact::eval_cmp(*op, self.get_int(lhs), self.get_int(*rhs))
                };
                if let Some(flag) = implied {
                    let target_op = if flag { CmpOp::Eq } else { CmpOp::Ne };
                    if !(lhs == *rhs && *op == target_op) {
                        (*op, *rhs) = (target_op, lhs);
                        stats.facts_folded += 1;
                    }
                } else {
                    self.cond_defs[dst.index()] = Some(CondDef {
                        op: *op,
                        lhs,
                        rhs: *rhs,
                    });
                }
            }
            MirInst::BoolNot { dst, src } => {
                if let Some(inner) = self.cond_defs.get(src.index()).and_then(|d| *d) {
                    self.cond_defs[dst.index()] = Some(CondDef {
                        op: negate_cmp(inner.op),
                        ..inner
                    });
                }
            }
            MirInst::LoadLocalInt { dst, slot } | MirInst::LoadLocalBytes { dst, slot } => {
                let si = slot.index();
                if si < self.slot_escapes.len() && !self.slot_escapes[si] {
                    if let Some(prev) = self.slot_facts[si]
                        && val_types.get(prev.index()) == val_types.get(dst.index())
                    {
                        self.record_alias(dst, prev);
                        stats.loads_forwarded += 1;
                    } else {
                        self.set_slot(si, Some(dst));
                    }
                }
            }
            MirInst::StoreLocalInt { slot, val } | MirInst::StoreLocalBytes { slot, val } => {
                self.set_slot(slot.index(), Some(val));
            }
            MirInst::CallShellFunc { .. }
            | MirInst::ExecSimple { .. }
            | MirInst::ExecPipeline { .. }
            | MirInst::ExecSubshell { .. }
            | MirInst::ExecBuiltinFast { .. }
            | MirInst::StoreDynVar { .. } => self.clear_all_slots(),
            _ => {}
        }
    }
}

/// Runs dominator-scoped [`IntFact`] propagation and non-escaping local load forwarding.
pub(crate) fn run(func: &mut MirFunction) -> FactPropStats {
    let mut stats = FactPropStats::default();
    if func.blocks.is_empty() {
        return stats;
    }

    let dom = Dominators::compute(func);
    let rpo = compute_rpo(func);
    let preds = build_reachable_preds(func, &rpo);
    let dom_children = build_dom_tree_children(func.blocks.len(), &dom, &rpo);
    let mut facts = FactTable::new(func);

    let mut stack = vec![Ok(MirBlockId(0))];
    while let Some(frame) = stack.pop() {
        let bb = match frame {
            Err(mark) => {
                facts.rollback(mark);
                continue;
            }
            Ok(bb) => bb,
        };
        let mark = facts.undo.len();
        let bi = bb.index();
        if bb != MirBlockId(0) && preds[bi].len() == 1 && !func.blocks[bi].is_loop_header {
            facts.refine_edge(&func.blocks[preds[bi][0].index()].term, bb);
        } else {
            facts.clear_all_slots();
        }
        for (inst, _) in &mut func.blocks[bi].insts {
            facts.process_inst(inst, &func.val_types, &mut stats);
        }
        rewrite_term_uses(&mut func.blocks[bi].term, &facts.alias);
        stack.push(Err(mark));
        stack.extend(dom_children[bi].iter().rev().copied().map(Ok));
    }

    if facts.any_alias {
        for block in &mut func.blocks {
            for (inst, _) in &mut block.insts {
                rewrite_uses(inst, &facts.alias);
            }
            rewrite_term_uses(&mut block.term, &facts.alias);
        }
        for deopt in &mut func.deopt_points {
            for (_, val) in &mut deopt.live_mappings {
                *val = resolve_alias(&facts.alias, *val);
            }
        }
    }
    stats
}

fn build_reachable_preds(func: &MirFunction, rpo: &[MirBlockId]) -> Vec<SmallVec<[MirBlockId; 2]>> {
    let mut preds = vec![SmallVec::new(); func.blocks.len()];
    for &bb in rpo {
        func.blocks[bb.index()]
            .term
            .visit_successors(&func.switch_tables, |succ| {
                if succ.index() < preds.len() {
                    preds[succ.index()].push(bb);
                }
            });
    }
    preds
}

fn build_dom_tree_children(
    block_count: usize,
    dom: &Dominators,
    rpo: &[MirBlockId],
) -> Vec<SmallVec<[MirBlockId; 2]>> {
    let mut children = vec![SmallVec::new(); block_count];
    for &bb in rpo {
        if bb == MirBlockId(0) {
            continue;
        }
        let mut idom: Option<MirBlockId> = None;
        for &cand in rpo {
            if cand != bb && dom.dominates(cand, bb) && idom.is_none_or(|c| dom.dominates(c, cand))
            {
                idom = Some(cand);
            }
        }
        if let Some(parent) = idom {
            children[parent.index()].push(bb);
        }
    }
    children
}

fn resolve_alias(alias: &[Option<MirVal>], mut val: MirVal) -> MirVal {
    for _ in 0..alias.len() {
        match alias.get(val.index()).and_then(|v| *v) {
            Some(next) if next != val => val = next,
            _ => break,
        }
    }
    val
}

fn rewrite_uses(inst: &mut MirInst, alias: &[Option<MirVal>]) {
    inst.visit_uses_mut(|v| *v = resolve_alias(alias, *v));
}

fn rewrite_term_uses(term: &mut MirTerm, alias: &[Option<MirVal>]) {
    term.visit_uses_mut(|v| *v = resolve_alias(alias, *v));
}

const fn negate_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Ne,
        CmpOp::Ne => CmpOp::Eq,
        CmpOp::Lt => CmpOp::Ge,
        CmpOp::Le => CmpOp::Gt,
        CmpOp::Gt => CmpOp::Le,
        CmpOp::Ge => CmpOp::Lt,
    }
}

const fn swap_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, Interner, SourceId, Span};
    use smallvec::smallvec;

    use crate::opt::tv::{TvEnv, TvOutcome, interp_mir};
    use crate::{
        BuiltinId, CmpOp, DeoptPoint, LocalSlotMeta, MirBuilder, MirInst, MirTerm, MirTy,
        optimize_mir, verify_mir,
    };

    fn sp() -> Span {
        Span::new(SourceId(0), 0, 1)
    }

    fn slot(name: &str, ty: MirTy, escapes: bool) -> LocalSlotMeta {
        LocalSlotMeta {
            name: Interner::new().intern_str(name),
            speculated_ty: ty,
            escapes_to_dynamic: escapes,
        }
    }

    #[test]
    fn int_fact_folds_implied_icmp_bool_not_and_handles_extremes() {
        let s = sp();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let sx = b.add_local(slot("x", MirTy::Int64, false));
        let [entry, lt_ten, imp_true, dead, nz, ok] = [0; 6].map(|_| b.create_block());
        b.switch_to_block(entry);
        let x = b.load_local_int(sx, s);
        let (z, o) = (b.const_int(0, s), b.const_int(1, s));
        let (ten, twenty) = (b.const_int(10, s), b.const_int(20, s));
        let c0 = b.icmp(CmpOp::Lt, x, ten, s);
        b.branch(c0, lt_ten, smallvec![], ok, smallvec![]);
        b.switch_to_block(lt_ten);
        let c1 = b.icmp(CmpOp::Lt, x, twenty, s);
        b.branch(c1, imp_true, smallvec![], dead, smallvec![]);
        b.switch_to_block(imp_true);
        let is_z = b.icmp(CmpOp::Eq, x, z, s);
        let not_z = b.bool_not(is_z, s);
        b.branch(not_z, nz, smallvec![], dead, smallvec![]);
        b.switch_to_block(nz);
        let eq_z2 = b.icmp(CmpOp::Eq, x, z, s);
        b.branch(eq_z2, dead, smallvec![], ok, smallvec![]);
        b.switch_to_block(dead);
        let st0 = b.int_to_status(z, s);
        b.ret(st0);
        b.switch_to_block(ok);
        let st1 = b.int_to_status(o, s);
        b.ret(st1);

        let before = b.build_verified().expect("valid before");
        let mut after = before.clone();
        let stats = optimize_mir(&mut after);
        assert_eq!(verify_mir(&after), Ok(()));
        assert!(stats.facts_folded >= 2, "got {stats:?}");
        assert!(
            matches!(after.blocks[lt_ten.index()].term, MirTerm::Jump { target, .. } if target == imp_true)
        );
        assert!(
            matches!(after.blocks[nz.index()].term, MirTerm::Jump { target, .. } if target == ok)
        );
        for v in [-5, 0, 5, 10, 25] {
            let env = TvEnv {
                slots: vec![v],
                scope_epoch: 0,
                pending_signals: 0,
            };
            assert_eq!(interp_mir(&before, &env, 64), interp_mir(&after, &env, 64));
        }
        assert_eq!(optimize_mir(&mut after).total_changes(), 0);

        // Extremes (i64::MIN / i64::MAX) and same-target branches must not overflow.
        let mut be = MirBuilder::new(None, DialectId::Zsh);
        let sx2 = be.add_local(slot("x", MirTy::Int64, false));
        let [e, bmin, mid, bmax, same, done] = [0; 6].map(|_| be.create_block());
        be.switch_to_block(e);
        let (x2, z2) = (be.load_local_int(sx2, s), be.const_int(0, s));
        let (mn, mx) = (be.const_int(i64::MIN, s), be.const_int(i64::MAX, s));
        let cm = be.icmp(CmpOp::Lt, x2, mn, s);
        be.branch(cm, bmin, smallvec![], mid, smallvec![]);
        be.switch_to_block(bmin);
        let r0 = be.int_to_status(z2, s);
        be.ret(r0);
        be.switch_to_block(mid);
        let cx = be.icmp(CmpOp::Gt, x2, mx, s);
        be.branch(cx, bmax, smallvec![], same, smallvec![]);
        be.switch_to_block(bmax);
        let r1 = be.int_to_status(z2, s);
        be.ret(r1);
        be.switch_to_block(same);
        let ceq = be.icmp(CmpOp::Eq, x2, z2, s);
        be.branch(ceq, done, smallvec![], done, smallvec![]);
        be.switch_to_block(done);
        let r2 = be.int_to_status(mx, s);
        be.ret(r2);
        let mut ext = be.build_verified().expect("valid extremes");
        let _ = optimize_mir(&mut ext);
        assert_eq!(verify_mir(&ext), Ok(()));
    }

    #[test]
    fn slot_fact_forwards_loads_invalidates_and_guards_loops_and_merges() {
        let s = sp();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let si = b.add_local(slot("i", MirTy::Int64, false));
        let ss = b.add_local(slot("s", MirTy::Bytes, false));
        let lit = b.add_literal("hello");
        let entry = b.create_block();
        b.switch_to_block(entry);
        let (one, two, raw) = (b.const_int(1, s), b.const_int(2, s), b.const_bytes(lit, s));
        b.store_local_int(si, one, s);
        let li1 = b.load_local_int(si, s);
        b.store_local_bytes(ss, raw, s);
        let ls1 = b.load_local_bytes(ss, s);
        let len1 = b.bytes_len(ls1, s);
        let sum1 = b.iadd(li1, len1, s);
        b.store_local_int(si, two, s);
        let li2 = b.load_local_int(si, s);
        let argv = b.word_build(0, MirTy::Fields, s);
        let _ = b.exec_builtin_fast(BuiltinId::Print, argv, s);
        let li3 = b.load_local_int(si, s);
        let sum2 = b.iadd(sum1, li2, s);
        let sum = b.iadd(sum2, li3, s);
        let st = b.int_to_status(sum, s);
        b.ret(st);
        let mut f = b.build_verified().expect("valid loads");
        assert_eq!(optimize_mir(&mut f).loads_forwarded, 3);
        assert_eq!(verify_mir(&f), Ok(()));
        let insts = &f.blocks[entry.index()].insts;
        assert_eq!(
            insts
                .iter()
                .filter(|(i, _)| matches!(i, MirInst::LoadLocalInt { .. }))
                .count(),
            1
        );
        assert_eq!(
            insts
                .iter()
                .filter(|(i, _)| matches!(i, MirInst::LoadLocalBytes { .. }))
                .count(),
            0
        );

        let mut bl = MirBuilder::new(None, DialectId::Zsh);
        let sl = bl.add_local(slot("x", MirTy::Int64, false));
        let (e, h, body, ex) = (
            bl.create_block(),
            bl.create_loop_header(),
            bl.create_block(),
            bl.create_block(),
        );
        bl.switch_to_block(e);
        let (z, o, five) = (bl.const_int(0, s), bl.const_int(1, s), bl.const_int(5, s));
        bl.store_local_int(sl, z, s);
        bl.jump(h, smallvec![]);
        bl.switch_to_block(h);
        let cur = bl.load_local_int(sl, s);
        let d0 = bl.add_deopt_point(DeoptPoint {
            tier1_pc: 1,
            live_mappings: smallvec![(0, cur)],
        });
        bl.safepoint(d0, s);
        let c = bl.icmp(CmpOp::Lt, cur, five, s);
        bl.branch(c, body, smallvec![], ex, smallvec![]);
        bl.switch_to_block(body);
        let b_cur = bl.load_local_int(sl, s);
        let d1 = bl.add_deopt_point(DeoptPoint {
            tier1_pc: 2,
            live_mappings: smallvec![(0, b_cur)],
        });
        bl.safepoint(d1, s);
        let nxt = bl.iadd(b_cur, o, s);
        bl.store_local_int(sl, nxt, s);
        bl.jump(h, smallvec![]);
        bl.switch_to_block(ex);
        let fin = bl.load_local_int(sl, s);
        let stl = bl.int_to_status(fin, s);
        bl.ret(stl);
        let before_l = bl.build_verified().expect("valid loop");
        let mut after_l = before_l.clone();
        assert_eq!(optimize_mir(&mut after_l).loads_forwarded, 2);
        assert_eq!(verify_mir(&after_l), Ok(()));
        assert_eq!(after_l.deopt_points[d1.index()].live_mappings[0].1, cur);
        let env = TvEnv {
            slots: vec![99],
            scope_epoch: 0,
            pending_signals: 0,
        };
        assert_eq!(
            interp_mir(&before_l, &env, 128),
            Ok(TvOutcome::Returned {
                status: 0,
                slots: vec![5]
            })
        );
        assert_eq!(
            interp_mir(&before_l, &env, 128),
            interp_mir(&after_l, &env, 128)
        );

        let mut bd = MirBuilder::new(None, DialectId::Zsh);
        let sd = bd.add_local(slot("x", MirTy::Int64, false));
        let (de, dt, df, dm) = (
            bd.create_block(),
            bd.create_block(),
            bd.create_block(),
            bd.create_block(),
        );
        bd.switch_to_block(de);
        let (init, ten, zd) = (
            bd.load_local_int(sd, s),
            bd.const_int(10, s),
            bd.const_int(0, s),
        );
        let cd = bd.icmp(CmpOp::Gt, init, ten, s);
        bd.store_local_int(sd, zd, s);
        bd.branch(cd, dt, smallvec![], df, smallvec![]);
        bd.switch_to_block(dt);
        let v42 = bd.const_int(42, s);
        bd.store_local_int(sd, v42, s);
        bd.jump(dm, smallvec![]);
        bd.switch_to_block(df);
        bd.jump(dm, smallvec![]);
        bd.switch_to_block(dm);
        let mg = bd.load_local_int(sd, s);
        let std = bd.int_to_status(mg, s);
        bd.ret(std);
        let before_d = bd.build_verified().expect("valid diamond");
        let mut after_d = before_d.clone();
        assert_eq!(optimize_mir(&mut after_d).loads_forwarded, 0);
        assert_eq!(verify_mir(&after_d), Ok(()));
        for x in [5, 15] {
            let ev = TvEnv {
                slots: vec![x],
                scope_epoch: 0,
                pending_signals: 0,
            };
            assert_eq!(
                interp_mir(&before_d, &ev, 64),
                interp_mir(&after_d, &ev, 64)
            );
        }
    }
}
