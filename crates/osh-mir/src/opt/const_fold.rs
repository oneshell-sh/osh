//! Constant folding, algebraic simplification, copy propagation, constant branch
//! folding, and dead-code elimination (DCE) over Shell MIR.

use std::collections::HashMap;

use osh_core::SmallBytes;
use smallvec::SmallVec;

use crate::ir::{MirFunction, MirInst, MirTerm};
use crate::opt::{OptStats, collect_def_blocks, compute_rpo};
use crate::types::{CmpOp, MirBlockId, MirVal};
use crate::verify::dom::Dominators;

const MAX_FIXED_POINT_ROUNDS: usize = 8;

/// Runs constant folding, algebraic simplification, copy propagation, constant branch
/// folding, and iterative DCE on `func` until a fixed point is reached.
pub(crate) fn run(func: &mut MirFunction) -> OptStats {
    if func.blocks.is_empty() {
        return OptStats::default();
    }

    let mut total = OptStats::default();
    for _ in 0..MAX_FIXED_POINT_ROUNDS {
        let mut round = fold_and_propagate_round(func);
        round.insts_eliminated += eliminate_dead_code(func);
        if round.total_changes() == 0 {
            break;
        }
        total.merge(round);
    }
    total
}

struct FoldState {
    dom: Dominators,
    def_bb: Vec<Option<MirBlockId>>,
    const_int: Vec<Option<i64>>,
    const_bool: Vec<Option<bool>>,
    const_bytes: Vec<Option<u32>>,
    alias: Vec<Option<MirVal>>,
    int_defs: HashMap<i64, SmallVec<[(MirBlockId, MirVal); 2]>>,
    status_defs: [SmallVec<[(MirBlockId, MirVal); 2]>; 2],
    any_alias: bool,
}

impl FoldState {
    fn new(func: &MirFunction) -> Self {
        let val_count = func.val_types.len();
        Self {
            dom: Dominators::compute(func),
            def_bb: collect_def_blocks(func),
            const_int: vec![None; val_count],
            const_bool: vec![None; val_count],
            const_bytes: vec![None; val_count],
            alias: vec![None; val_count],
            int_defs: HashMap::new(),
            status_defs: [SmallVec::new(), SmallVec::new()],
            any_alias: false,
        }
    }

    fn fold_to_const_int(&mut self, inst: &mut MirInst, dst: MirVal, val: i64, bb: MirBlockId) {
        *inst = MirInst::ConstInt { dst, val };
        self.const_int[dst.index()] = Some(val);
        if let Some(prev) = self.find_dominating_int(val, bb).filter(|&p| p != dst) {
            self.alias[dst.index()] = Some(prev);
            self.any_alias = true;
        } else {
            self.int_defs.entry(val).or_default().push((bb, dst));
        }
    }

    fn record_alias(&mut self, dst: MirVal, src: MirVal) {
        let target = resolve_alias(&self.alias, src);
        if target != dst {
            self.alias[dst.index()] = Some(target);
            self.const_int[dst.index()] = self.const_int[target.index()];
            self.any_alias = true;
        }
    }

    fn can_alias_in(&self, src: MirVal, bb: MirBlockId) -> bool {
        let Some(src_bb) = self.def_bb.get(src.index()).and_then(|b| *b) else {
            return false;
        };
        src_bb == bb || (self.dom.is_reachable(bb) && self.dom.dominates(src_bb, bb))
    }

    fn find_dominating_int(&self, key: i64, bb: MirBlockId) -> Option<MirVal> {
        let list = self.int_defs.get(&key)?;
        self.find_dominating(list, bb)
    }

    fn find_dominating(
        &self,
        candidates: &[(MirBlockId, MirVal)],
        bb: MirBlockId,
    ) -> Option<MirVal> {
        candidates.iter().find_map(|&(cand_bb, cand_val)| {
            if cand_bb == bb || (self.dom.is_reachable(bb) && self.dom.dominates(cand_bb, bb)) {
                Some(cand_val)
            } else {
                None
            }
        })
    }

    fn fold_inst(
        &mut self,
        inst: &mut MirInst,
        bb: MirBlockId,
        literals: &[SmallBytes],
        stats: &mut OptStats,
    ) {
        stats.copies_propagated += rewrite_inst_uses(inst, &self.alias);

        match *inst {
            MirInst::ConstInt { dst, val } => {
                self.const_int[dst.index()] = Some(val);
                if let Some(prev) = self.find_dominating_int(val, bb).filter(|&p| p != dst) {
                    self.alias[dst.index()] = Some(prev);
                    self.any_alias = true;
                } else {
                    self.int_defs.entry(val).or_default().push((bb, dst));
                }
            }
            MirInst::ConstBytes { dst, lit } => {
                self.const_bytes[dst.index()] = Some(lit);
            }
            MirInst::IAdd { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av.wrapping_add(bv), bb);
                    stats.consts_folded += 1;
                } else if b == Some(0) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                } else if a == Some(0) && self.can_alias_in(rhs, bb) {
                    self.record_alias(dst, rhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::ISub { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av.wrapping_sub(bv), bb);
                    stats.consts_folded += 1;
                } else if b == Some(0) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                } else if lhs == rhs {
                    self.fold_to_const_int(inst, dst, 0, bb);
                    stats.consts_folded += 1;
                }
            }
            MirInst::IMul { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av.wrapping_mul(bv), bb);
                    stats.consts_folded += 1;
                } else if a == Some(0) || b == Some(0) {
                    self.fold_to_const_int(inst, dst, 0, bb);
                    stats.consts_folded += 1;
                } else if b == Some(1) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                } else if a == Some(1) && self.can_alias_in(rhs, bb) {
                    self.record_alias(dst, rhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::IBitAnd { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av & bv, bb);
                    stats.consts_folded += 1;
                } else if a == Some(0) || b == Some(0) {
                    self.fold_to_const_int(inst, dst, 0, bb);
                    stats.consts_folded += 1;
                } else if (b == Some(-1) || lhs == rhs) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                } else if a == Some(-1) && self.can_alias_in(rhs, bb) {
                    self.record_alias(dst, rhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::IBitOr { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av | bv, bb);
                    stats.consts_folded += 1;
                } else if a == Some(-1) || b == Some(-1) {
                    self.fold_to_const_int(inst, dst, -1, bb);
                    stats.consts_folded += 1;
                } else if (b == Some(0) || lhs == rhs) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                } else if a == Some(0) && self.can_alias_in(rhs, bb) {
                    self.record_alias(dst, rhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::IBitXor { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av ^ bv, bb);
                    stats.consts_folded += 1;
                } else if lhs == rhs {
                    self.fold_to_const_int(inst, dst, 0, bb);
                    stats.consts_folded += 1;
                } else if b == Some(0) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                } else if a == Some(0) && self.can_alias_in(rhs, bb) {
                    self.record_alias(dst, rhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::IShl { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av.wrapping_shl((bv & 63) as u32), bb);
                    stats.consts_folded += 1;
                } else if b.is_some_and(|bv| (bv & 63) == 0) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::IShr { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    self.fold_to_const_int(inst, dst, av.wrapping_shr((bv & 63) as u32), bb);
                    stats.consts_folded += 1;
                } else if b.is_some_and(|bv| (bv & 63) == 0) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::IDiv { dst, lhs, rhs } => {
                let a = self.const_int[lhs.index()];
                let b = self.const_int[rhs.index()];
                if let (Some(av), Some(bv)) = (a, b) {
                    // checked_div skips divisor == 0 and i64::MIN / -1 overflow.
                    if let Some(folded) = av.checked_div(bv) {
                        self.fold_to_const_int(inst, dst, folded, bb);
                        stats.consts_folded += 1;
                    }
                } else if b == Some(1) && self.can_alias_in(lhs, bb) {
                    self.record_alias(dst, lhs);
                    stats.consts_folded += 1;
                }
            }
            MirInst::ICmp { dst, op, lhs, rhs } => {
                let result = match (self.const_int[lhs.index()], self.const_int[rhs.index()]) {
                    (Some(av), Some(bv)) => Some(eval_cmp(op, av, bv)),
                    _ if lhs == rhs => Some(matches!(op, CmpOp::Eq | CmpOp::Le | CmpOp::Ge)),
                    _ => None,
                };
                if let Some(flag) = result {
                    self.const_bool[dst.index()] = Some(flag);
                }
            }
            MirInst::BoolNot { dst, src } => {
                if let Some(flag) = self.const_bool[src.index()] {
                    self.const_bool[dst.index()] = Some(!flag);
                }
            }
            MirInst::BytesEq { dst, lhs, rhs } => {
                if lhs == rhs {
                    self.const_bool[dst.index()] = Some(true);
                } else if let (Some(la), Some(lb)) =
                    (self.const_bytes[lhs.index()], self.const_bytes[rhs.index()])
                    && let (Some(ab), Some(bb_bytes)) =
                        (literals.get(la as usize), literals.get(lb as usize))
                {
                    self.const_bool[dst.index()] = Some(ab.as_bytes() == bb_bytes.as_bytes());
                }
            }
            MirInst::IntToStatus { dst, src } => {
                if let Some(c) = self.const_int[src.index()] {
                    let bucket = usize::from(c != 0);
                    if let Some(prev) = self
                        .find_dominating(&self.status_defs[bucket], bb)
                        .filter(|&p| p != dst)
                    {
                        self.alias[dst.index()] = Some(prev);
                        self.any_alias = true;
                        stats.consts_folded += 1;
                    } else {
                        self.status_defs[bucket].push((bb, dst));
                    }
                }
            }
            _ => {}
        }
    }
}

fn fold_and_propagate_round(func: &mut MirFunction) -> OptStats {
    let mut stats = OptStats::default();
    let mut state = FoldState::new(func);
    let visit_order = build_visit_order(func, &state.dom);

    for bb in visit_order {
        let block = &mut func.blocks[bb.index()];

        for (inst, _span) in &mut block.insts {
            state.fold_inst(inst, bb, &func.literals, &mut stats);
        }

        stats.copies_propagated += rewrite_term_uses(&mut block.term, &state.alias);

        match block.term {
            MirTerm::Branch {
                cond,
                then_bb,
                ref then_args,
                else_bb,
                ref else_args,
            } => {
                let replacement = match state.const_bool[cond.index()] {
                    Some(true) => Some(MirTerm::Jump {
                        target: then_bb,
                        args: then_args.clone(),
                    }),
                    Some(false) => Some(MirTerm::Jump {
                        target: else_bb,
                        args: else_args.clone(),
                    }),
                    None if then_bb == else_bb && then_args == else_args => Some(MirTerm::Jump {
                        target: then_bb,
                        args: then_args.clone(),
                    }),
                    None => None,
                };
                if let Some(jump) = replacement {
                    block.term = jump;
                    stats.branches_folded += 1;
                }
            }
            MirTerm::SwitchBytes {
                scrutinee,
                table,
                default_bb,
            } => {
                if state.can_alias_in(scrutinee, bb)
                    && let Some(lit_idx) = state.const_bytes.get(scrutinee.index()).and_then(|v| *v)
                    && let Some(scrut_lit) = func.literals.get(lit_idx as usize)
                    && let Some(tbl) = func.switch_tables.get(table as usize)
                {
                    let scrut_bytes = scrut_lit.as_bytes();
                    let target = tbl
                        .arms
                        .iter()
                        .find_map(|(arm_lit, arm_bb)| {
                            (arm_lit.as_bytes() == scrut_bytes).then_some(*arm_bb)
                        })
                        .unwrap_or(default_bb);
                    block.term = MirTerm::Jump {
                        target,
                        args: SmallVec::new(),
                    };
                    stats.switches_folded += 1;
                }
            }
            MirTerm::Jump { .. } | MirTerm::Return { .. } => {}
        }
    }

    if state.any_alias {
        for block in &mut func.blocks {
            for (inst, _) in &mut block.insts {
                stats.copies_propagated += rewrite_inst_uses(inst, &state.alias);
            }
            stats.copies_propagated += rewrite_term_uses(&mut block.term, &state.alias);
        }
        for deopt in &mut func.deopt_points {
            for (_, val) in &mut deopt.live_mappings {
                let resolved = resolve_alias(&state.alias, *val);
                if resolved != *val {
                    *val = resolved;
                    stats.copies_propagated += 1;
                }
            }
        }
    }

    stats
}

/// Removes pure, side-effect-free instructions whose defined SSA values have zero uses
/// across all basic blocks and deoptimization live mappings.
pub(crate) fn eliminate_dead_code(func: &mut MirFunction) -> usize {
    let val_count = func.val_types.len();
    let mut const_int: Vec<Option<i64>> = vec![None; val_count];
    for block in &func.blocks {
        for (inst, _) in &block.insts {
            if let MirInst::ConstInt { dst, val } = *inst
                && dst.index() < val_count
            {
                const_int[dst.index()] = Some(val);
            }
        }
    }

    let mut total_removed = 0usize;
    let mut used = vec![false; val_count];

    loop {
        used.fill(false);

        for deopt in &func.deopt_points {
            for &(_, val) in &deopt.live_mappings {
                if let Some(slot) = used.get_mut(val.index()) {
                    *slot = true;
                }
            }
        }
        for block in &func.blocks {
            for (inst, _) in &block.insts {
                inst.visit_uses(|v| {
                    if let Some(slot) = used.get_mut(v.index()) {
                        *slot = true;
                    }
                });
            }
            block.term.visit_uses(|v| {
                if let Some(slot) = used.get_mut(v.index()) {
                    *slot = true;
                }
            });
        }

        let mut removed_this_round = 0usize;
        for block in &mut func.blocks {
            block.insts.retain(|(inst, _)| {
                let Some(dst) = inst.def() else {
                    return true;
                };
                if is_pure_for_dce(inst, &const_int)
                    && !used.get(dst.index()).copied().unwrap_or(true)
                {
                    removed_this_round += 1;
                    return false;
                }
                true
            });
        }

        if removed_this_round == 0 {
            break;
        }
        total_removed += removed_this_round;
    }

    total_removed
}

fn is_pure_for_dce(inst: &MirInst, const_int: &[Option<i64>]) -> bool {
    match *inst {
        MirInst::ConstInt { .. }
        | MirInst::ConstFloat { .. }
        | MirInst::ConstBytes { .. }
        | MirInst::IAdd { .. }
        | MirInst::ISub { .. }
        | MirInst::IMul { .. }
        | MirInst::IBitAnd { .. }
        | MirInst::IBitOr { .. }
        | MirInst::IBitXor { .. }
        | MirInst::IShl { .. }
        | MirInst::IShr { .. }
        | MirInst::ICmp { .. }
        | MirInst::BoolNot { .. }
        | MirInst::IntToStatus { .. }
        | MirInst::LoadLocalInt { .. }
        | MirInst::LoadLocalBytes { .. }
        | MirInst::BytesLen { .. }
        | MirInst::BytesEq { .. }
        | MirInst::PatternMatch { .. }
        | MirInst::BytesCopy { .. }
        | MirInst::ArrayGet { .. }
        | MirInst::TrimFast { .. }
        | MirInst::IntToBytes { .. }
        | MirInst::BytesConcat { .. }
        | MirInst::ReplaceFast { .. } => true,
        // IDiv can deopt/trap on rhs == 0 or i64::MIN / -1; only pure if divisor is a safe constant.
        MirInst::IDiv { rhs, .. } => matches!(
            const_int.get(rhs.index()).and_then(|v| *v),
            Some(d) if d != 0 && d != -1
        ),
        MirInst::StoreLocalInt { .. }
        | MirInst::StoreLocalBytes { .. }
        | MirInst::LoadDynVar { .. }
        | MirInst::StoreDynVar { .. }
        | MirInst::GuardEpoch { .. }
        | MirInst::GuardInt { .. }
        | MirInst::AssocGet { .. }
        | MirInst::AssocSet { .. }
        | MirInst::ArrayGetInt { .. }
        | MirInst::ArraySet { .. }
        | MirInst::ArrayCommit
        | MirInst::AssocExists { .. }
        | MirInst::ParamExpandGeneral { .. }
        | MirInst::WordBuild { .. }
        | MirInst::ExecBuiltinFast { .. }
        | MirInst::ExecSimple { .. }
        | MirInst::ExecPipeline { .. }
        | MirInst::ExecSubshell { .. }
        | MirInst::CallShellFunc { .. }
        | MirInst::Safepoint { .. }
        | MirInst::LoopBackedgeTick { .. } => false,
    }
}

fn resolve_alias(alias: &[Option<MirVal>], mut val: MirVal) -> MirVal {
    for _ in 0..alias.len() {
        let Some(next) = alias.get(val.index()).and_then(|v| *v) else {
            break;
        };
        if next == val {
            break;
        }
        val = next;
    }
    val
}

fn rewrite_inst_uses(inst: &mut MirInst, alias: &[Option<MirVal>]) -> usize {
    let mut changed = 0usize;
    inst.visit_uses_mut(|v| {
        let resolved = resolve_alias(alias, *v);
        if resolved != *v {
            *v = resolved;
            changed += 1;
        }
    });
    changed
}

fn rewrite_term_uses(term: &mut MirTerm, alias: &[Option<MirVal>]) -> usize {
    let mut changed = 0usize;
    term.visit_uses_mut(|v| {
        let resolved = resolve_alias(alias, *v);
        if resolved != *v {
            *v = resolved;
            changed += 1;
        }
    });
    changed
}

fn build_visit_order(func: &MirFunction, dom: &Dominators) -> Vec<MirBlockId> {
    let mut order = compute_rpo(func);
    for i in 0..func.blocks.len() {
        let bb = MirBlockId(i as u32);
        if !dom.is_reachable(bb) {
            order.push(bb);
        }
    }
    order
}

const fn eval_cmp(op: CmpOp, lhs: i64, rhs: i64) -> bool {
    match op {
        CmpOp::Eq => lhs == rhs,
        CmpOp::Ne => lhs != rhs,
        CmpOp::Lt => lhs < rhs,
        CmpOp::Le => lhs <= rhs,
        CmpOp::Gt => lhs > rhs,
        CmpOp::Ge => lhs >= rhs,
    }
}
