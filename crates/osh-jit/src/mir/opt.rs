//! Layer 2 Shell MIR optimization pipeline.
//!
//! Orchestrates constant folding, algebraic simplification, copy propagation,
//! dead-code elimination, bottom-up static effect analysis, loop-invariant
//! `GuardEpoch` hoisting, static `LocalSlot` promotion, and pattern specialization.

pub mod const_fold;
pub mod fact_prop;
pub mod gvn;
pub mod loop_opt;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tf3_tests;
#[cfg(test)]
mod tv;

use crate::mir::ir::MirFunction;
use crate::mir::types::MirBlockId;

/// Counters summarizing transformations applied by [`optimize_mir`].
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct OptStats {
    /// Scalar constant expressions and algebraic identities folded.
    pub consts_folded: usize,
    /// Conditional branches folded into unconditional jumps.
    pub branches_folded: usize,
    /// SSA operand uses rewritten through copy propagation.
    pub copies_propagated: usize,
    /// Dead pure instructions removed by DCE.
    pub insts_eliminated: usize,
    /// Loop-invariant `GuardEpoch` checks hoisted to a loop preheader.
    pub guards_hoisted: usize,
    /// Redundant `GuardEpoch` checks removed along epoch-pure paths.
    pub guards_eliminated: usize,
    /// `CompiledPattern::Glob` patterns upgraded to specialized fast paths.
    pub patterns_specialized: usize,
    /// `ExecSubshell` sites promoted to `inprocess_pure = true`.
    pub subshells_inlined: usize,
    /// Promoted local slots whose `escapes_to_dynamic` narrowed to `false`.
    pub locals_promoted: usize,
    /// `ICmp` instructions folded via dominator-scoped integer fact propagation.
    pub facts_folded: usize,
    /// Redundant `LoadLocalInt` / `LoadLocalBytes` instructions forwarded.
    pub loads_forwarded: usize,
    /// `SwitchBytes` terminators folded to unconditional jumps on constant bytes.
    pub switches_folded: usize,
    /// Duplicate pure instructions eliminated by dominator-scoped GVN.
    pub gvn_eliminated: usize,
    /// Pure loop-invariant instructions hoisted from epoch-pure loop headers.
    pub pure_hoisted: usize,
}

impl OptStats {
    /// Accumulates counters from `other` into `self`.
    pub const fn merge(&mut self, other: Self) {
        self.consts_folded += other.consts_folded;
        self.branches_folded += other.branches_folded;
        self.copies_propagated += other.copies_propagated;
        self.insts_eliminated += other.insts_eliminated;
        self.guards_hoisted += other.guards_hoisted;
        self.guards_eliminated += other.guards_eliminated;
        self.patterns_specialized += other.patterns_specialized;
        self.subshells_inlined += other.subshells_inlined;
        self.locals_promoted += other.locals_promoted;
        self.facts_folded += other.facts_folded;
        self.loads_forwarded += other.loads_forwarded;
        self.switches_folded += other.switches_folded;
        self.gvn_eliminated += other.gvn_eliminated;
        self.pure_hoisted += other.pure_hoisted;
    }

    /// Returns the total number of transformations recorded across all passes.
    #[must_use]
    pub const fn total_changes(self) -> usize {
        self.consts_folded
            + self.branches_folded
            + self.copies_propagated
            + self.insts_eliminated
            + self.guards_hoisted
            + self.guards_eliminated
            + self.patterns_specialized
            + self.subshells_inlined
            + self.locals_promoted
            + self.facts_folded
            + self.loads_forwarded
            + self.switches_folded
            + self.gvn_eliminated
            + self.pure_hoisted
    }
}

/// Runs the full optimization pipeline over `func`, preserving [`crate::mir::verify_mir`] invariants.
pub fn optimize_mir(func: &mut MirFunction) -> OptStats {
    let mut stats = OptStats::default();

    stats.patterns_specialized += loop_opt::specialize_patterns(func);

    if func.blocks.is_empty() {
        return stats;
    }
    debug_verify(func, "specialize_patterns");

    stats.merge(const_fold::run(func));
    debug_verify(func, "const_fold");

    let (hoisted, eliminated) = loop_opt::hoist_and_dedup_epoch_guards(func);
    stats.guards_hoisted += hoisted;
    stats.guards_eliminated += eliminated;
    debug_verify(func, "hoist_and_dedup_epoch_guards");

    stats.locals_promoted += loop_opt::update_local_slot_escapes(func);
    debug_verify(func, "update_local_slot_escapes");

    let fact_stats = fact_prop::run(func);
    stats.facts_folded += fact_stats.facts_folded;
    stats.loads_forwarded += fact_stats.loads_forwarded;
    debug_verify(func, "fact_prop");

    let gvn_elim = gvn::run(func);
    stats.gvn_eliminated += gvn_elim;
    debug_verify(func, "gvn");

    if fact_stats.any_change() || gvn_elim > 0 {
        stats.merge(const_fold::run(func));
        debug_verify(func, "post_fact_prop_const_fold");
    } else if eliminated > 0 {
        stats.insts_eliminated += const_fold::eliminate_dead_code(func);
        debug_verify(func, "post_hoist_dce");
    }

    let pure_hoisted = hoist_pure_loop_insts(func);
    stats.pure_hoisted += pure_hoisted;
    debug_verify(func, "hoist_pure_loop_insts");

    if pure_hoisted > 0 {
        let gvn_licm = gvn::run(func);
        stats.gvn_eliminated += gvn_licm;
        debug_verify(func, "post_licm_gvn");
    }

    stats
}

#[cfg(any(debug_assertions, test))]
fn debug_verify(func: &MirFunction, pass: &str) {
    let result = crate::mir::verify_mir(func);
    if cfg!(test) {
        assert!(result.is_ok(), "verify_mir failed after {pass}: {result:?}");
    } else {
        debug_assert!(result.is_ok(), "verify_mir failed after {pass}: {result:?}");
    }
}

#[cfg(not(any(debug_assertions, test)))]
#[inline]
fn debug_verify(_func: &MirFunction, _pass: &str) {}

/// Computes Reverse Post-Order over blocks reachable from `MirBlockId(0)`.
pub(crate) fn compute_rpo(func: &MirFunction) -> Vec<MirBlockId> {
    let n = func.blocks.len();
    if n == 0 {
        return Vec::new();
    }

    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);
    let mut stack: Vec<(MirBlockId, Vec<MirBlockId>)> = Vec::with_capacity(n);

    visited[0] = true;
    stack.push((MirBlockId(0), block_successors(func, MirBlockId(0))));

    while let Some((bb, mut succs)) = stack.pop() {
        if let Some(next) = succs.pop() {
            stack.push((bb, succs));
            if next.index() < n && !visited[next.index()] {
                visited[next.index()] = true;
                stack.push((next, block_successors(func, next)));
            }
        } else {
            postorder.push(bb);
        }
    }

    postorder.reverse();
    postorder
}

fn block_successors(func: &MirFunction, bb: MirBlockId) -> Vec<MirBlockId> {
    let mut out = Vec::new();
    func.blocks[bb.index()]
        .term
        .visit_successors(&func.switch_tables, |succ| out.push(succ));
    out.reverse();
    out
}

/// Maps every defined SSA value handle to its defining basic block.
pub(crate) fn collect_def_blocks(func: &MirFunction) -> Vec<Option<MirBlockId>> {
    let mut def_bb = vec![None; func.val_types.len()];
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = MirBlockId(bi as u32);
        for &(val, _) in &block.params {
            if let Some(slot) = def_bb.get_mut(val.index()) {
                *slot = Some(bb);
            }
        }
        for (inst, _) in &block.insts {
            if let Some(dst) = inst.def()
                && let Some(slot) = def_bb.get_mut(dst.index())
            {
                *slot = Some(bb);
            }
        }
    }
    def_bb
}

/// Hoists pure, non-trapping loop-invariant instructions from epoch-pure natural loop
/// headers into their single preheader, tracing trivial self-loop block parameters so
/// invariant `BytesLen`/`BytesEq`/`PatternMatch`/`TrimFast` and scalar ops hoist cleanly.
pub(crate) fn hoist_pure_loop_insts(func: &mut MirFunction) -> usize {
    if func.blocks.is_empty() {
        return 0;
    }
    let dom = crate::mir::verify::dom::Dominators::compute(func);
    let rpo = compute_rpo(func);
    let preds = loop_opt::build_reachable_preds(func, &rpo);
    let mut def_bb = collect_def_blocks(func);
    let mut def_inst: Vec<Option<crate::mir::ir::MirInst>> = vec![None; func.val_types.len()];
    for block in &func.blocks {
        for (inst, _) in &block.insts {
            if let Some(dst) = inst.def()
                && let Some(slot) = def_inst.get_mut(dst.index())
            {
                *slot = Some(inst.clone());
            }
        }
    }

    // Map single-predecessor and uniform multi-predecessor block params so `body -> latch -> body`
    // and `header -> preheader -> body -> latch -> mark_ran -> header` resolve cleanly.
    let mut trivial: std::collections::HashMap<
        crate::mir::types::MirVal,
        crate::mir::types::MirVal,
    > = std::collections::HashMap::new();
    for &bb in &rpo {
        if bb == MirBlockId(0) || preds[bb.index()].is_empty() {
            continue;
        }
        for (pi, &(pval, _)) in func.blocks[bb.index()].params.iter().enumerate() {
            let mut uniq: Option<crate::mir::types::MirVal> = None;
            let mut ok = true;
            for &p in &preds[bb.index()] {
                for arg in term_edge_args_to(&func.blocks[p.index()].term, bb, pi) {
                    if arg == pval {
                        continue;
                    }
                    match uniq {
                        None => uniq = Some(arg),
                        Some(prev) if prev == arg => {}
                        Some(_) => ok = false,
                    }
                }
            }
            if ok && let Some(src) = uniq {
                trivial.insert(pval, src);
            }
        }
    }

    // Collect loop metadata in forward RPO and iterate to discover nested invariant params.
    let mut loop_meta = Vec::new();
    for &header in &rpo {
        if header == MirBlockId(0) {
            continue;
        }
        let backedges: smallvec::SmallVec<[MirBlockId; 2]> = preds[header.index()]
            .iter()
            .copied()
            .filter(|&p| dom.dominates(header, p))
            .collect();
        if backedges.is_empty() {
            continue;
        }
        let loop_mask =
            loop_opt::collect_natural_loop(func.blocks.len(), header, &backedges, &preds);
        let loop_pure = (0..func.blocks.len()).filter(|&i| loop_mask[i]).all(|i| {
            func.blocks[i]
                .insts
                .iter()
                .all(|(inst, _)| !loop_opt::mutates_scope_epoch(inst))
        });
        if !loop_pure {
            continue;
        }
        let outside_preds: smallvec::SmallVec<[MirBlockId; 2]> = preds[header.index()]
            .iter()
            .copied()
            .filter(|&p| !loop_mask[p.index()])
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        if !matches!(func.blocks[preheader.index()].term, crate::mir::ir::MirTerm::Jump { target, .. } if target == header)
        {
            continue;
        }
        loop_meta.push((
            header,
            preheader,
            backedges,
            loop_mask,
            std::collections::HashMap::new(),
        ));
    }

    let mut param_origin: std::collections::HashMap<
        crate::mir::types::MirVal,
        crate::mir::types::MirVal,
    > = std::collections::HashMap::new();
    for _ in 0..4 {
        let mut changed = false;
        for (header, preheader, backedges, _loop_mask, inv_params) in &mut loop_meta {
            let crate::mir::ir::MirTerm::Jump {
                args: ref pre_args, ..
            } = func.blocks[preheader.index()].term
            else {
                continue;
            };
            for (pi, &(pval, _)) in func.blocks[header.index()].params.iter().enumerate() {
                if inv_params.contains_key(&pval) {
                    continue;
                }
                let Some(&init) = pre_args.get(pi) else {
                    continue;
                };
                let Some(init_bb) = def_bb.get(init.index()).and_then(|b| *b) else {
                    continue;
                };
                if !dom.dominates(init_bb, *preheader) {
                    continue;
                }
                let invariant = backedges.iter().all(|&be| {
                    term_edge_args_to(&func.blocks[be.index()].term, *header, pi)
                        .into_iter()
                        .all(|arg| {
                            let c = follow_map(arg, pval, &trivial, &param_origin);
                            c == pval || c == init
                        })
                });
                if invariant {
                    inv_params.insert(pval, init);
                    param_origin.insert(pval, init);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Hoist inner loops before outer loops (reverse order) so chained invariants hoist outward.
    let mut hoisted = 0usize;
    for (header, preheader, _be, loop_mask, inv_params) in loop_meta.into_iter().rev() {
        let (mut w_slots, mut w_arrs) = (
            std::collections::HashSet::<crate::mir::types::LocalSlot>::new(),
            std::collections::HashSet::<u16>::new(),
        );
        let (mut trim_cnt, mut w_scratch) = (std::collections::HashMap::<u32, usize>::new(), false);
        for (_, block) in func
            .blocks
            .iter()
            .enumerate()
            .filter(|&(i, _)| loop_mask[i])
        {
            for (inst, _) in &block.insts {
                match *inst {
                    crate::mir::ir::MirInst::StoreLocalBytes { slot, .. }
                    | crate::mir::ir::MirInst::BytesCopy { slot, .. } => {
                        w_slots.insert(slot);
                    }
                    crate::mir::ir::MirInst::ArraySet { arr_slot, .. } => {
                        w_arrs.insert(arr_slot);
                    }
                    crate::mir::ir::MirInst::TrimFast { pat, .. } => {
                        *trim_cnt.entry(pat).or_default() += 1
                    }
                    crate::mir::ir::MirInst::BytesConcat { .. }
                    | crate::mir::ir::MirInst::IntToBytes { .. }
                    | crate::mir::ir::MirInst::AssocGet { .. } => w_scratch = true,
                    _ => {}
                }
            }
        }

        let orig = std::mem::take(&mut func.blocks[header.index()].insts);
        let mut kept = Vec::with_capacity(orig.len());
        let mut to_preheader = Vec::new();
        for (mut inst, span) in orig {
            let can_hoist = is_pure_licm_op(&inst) && {
                let mut ok = true;
                inst.visit_uses(|v| {
                    let mapped = inv_params.get(&v).copied().unwrap_or(v);
                    if !def_bb
                        .get(mapped.index())
                        .and_then(|b| *b)
                        .is_some_and(|b| dom.dominates(b, preheader))
                    {
                        ok = false;
                    }
                });
                if ok && is_bytes_licm_op(&inst) {
                    if let crate::mir::ir::MirInst::TrimFast { pat, .. } = inst {
                        ok = trim_cnt.get(&pat).copied().unwrap_or(0) == 1;
                    }
                    if ok {
                        let ctx = LoopStability {
                            def_inst: &def_inst,
                            param_origin: &param_origin,
                            w_slots: &w_slots,
                            w_arrs: &w_arrs,
                            trim_cnt: &trim_cnt,
                            w_scratch,
                        };
                        inst.visit_uses(|v| {
                            let mapped = inv_params.get(&v).copied().unwrap_or(v);
                            if !ctx.bytes_stable(mapped) {
                                ok = false;
                            }
                        });
                    }
                }
                ok
            };
            if can_hoist && let Some(dst) = inst.def() {
                inst.visit_uses_mut(|v| {
                    if let Some(&init) = inv_params.get(v) {
                        *v = init;
                    }
                });
                def_bb[dst.index()] = Some(preheader);
                if let crate::mir::ir::MirInst::TrimFast { pat, .. } = inst
                    && let Some(c) = trim_cnt.get_mut(&pat)
                {
                    *c = c.saturating_sub(1);
                }
                to_preheader.push((inst, span));
                hoisted += 1;
            } else {
                kept.push((inst, span));
            }
        }
        func.blocks[header.index()].insts = kept;
        func.blocks[preheader.index()].insts.extend(to_preheader);
    }
    hoisted
}

struct LoopStability<'a> {
    def_inst: &'a [Option<crate::mir::ir::MirInst>],
    param_origin:
        &'a std::collections::HashMap<crate::mir::types::MirVal, crate::mir::types::MirVal>,
    w_slots: &'a std::collections::HashSet<crate::mir::types::LocalSlot>,
    w_arrs: &'a std::collections::HashSet<u16>,
    trim_cnt: &'a std::collections::HashMap<u32, usize>,
    w_scratch: bool,
}

impl LoopStability<'_> {
    fn bytes_stable(&self, mut val: crate::mir::types::MirVal) -> bool {
        for _ in 0..8 {
            match self.def_inst.get(val.index()).and_then(Option::as_ref) {
                Some(crate::mir::ir::MirInst::ConstBytes { .. }) => return true,
                Some(
                    crate::mir::ir::MirInst::LoadLocalBytes { slot, .. }
                    | crate::mir::ir::MirInst::BytesCopy { slot, .. },
                ) => {
                    return !self.w_slots.contains(slot);
                }
                Some(crate::mir::ir::MirInst::ArrayGet { arr_slot, .. }) => {
                    return !self.w_arrs.contains(arr_slot);
                }
                Some(crate::mir::ir::MirInst::TrimFast { pat, .. }) => {
                    return self.trim_cnt.get(pat).copied().unwrap_or(0) == 0;
                }
                Some(
                    crate::mir::ir::MirInst::BytesConcat { .. }
                    | crate::mir::ir::MirInst::IntToBytes { .. }
                    | crate::mir::ir::MirInst::AssocGet { .. },
                ) => return !self.w_scratch,
                None => match self.param_origin.get(&val) {
                    Some(&prev) if prev != val => val = prev,
                    _ => return false,
                },
                _ => return false,
            }
        }
        false
    }
}

fn follow_map(
    mut val: crate::mir::types::MirVal,
    stop: crate::mir::types::MirVal,
    trivial: &std::collections::HashMap<crate::mir::types::MirVal, crate::mir::types::MirVal>,
    origin: &std::collections::HashMap<crate::mir::types::MirVal, crate::mir::types::MirVal>,
) -> crate::mir::types::MirVal {
    for _ in 0..16 {
        if val == stop {
            return val;
        }
        let next = trivial.get(&val).or_else(|| origin.get(&val)).copied();
        match next {
            Some(n) if n != val => val = n,
            _ => break,
        }
    }
    val
}

const fn is_pure_licm_op(inst: &crate::mir::ir::MirInst) -> bool {
    matches!(
        inst,
        crate::mir::ir::MirInst::BytesLen { .. }
            | crate::mir::ir::MirInst::BytesEq { .. }
            | crate::mir::ir::MirInst::PatternMatch { .. }
            | crate::mir::ir::MirInst::TrimFast { .. }
            | crate::mir::ir::MirInst::IAdd { .. }
            | crate::mir::ir::MirInst::ISub { .. }
            | crate::mir::ir::MirInst::IMul { .. }
            | crate::mir::ir::MirInst::IBitAnd { .. }
            | crate::mir::ir::MirInst::IBitOr { .. }
            | crate::mir::ir::MirInst::IBitXor { .. }
            | crate::mir::ir::MirInst::IShl { .. }
            | crate::mir::ir::MirInst::IShr { .. }
            | crate::mir::ir::MirInst::ICmp { .. }
            | crate::mir::ir::MirInst::BoolNot { .. }
            | crate::mir::ir::MirInst::IntToStatus { .. }
    )
}

const fn is_bytes_licm_op(inst: &crate::mir::ir::MirInst) -> bool {
    matches!(
        inst,
        crate::mir::ir::MirInst::BytesLen { .. }
            | crate::mir::ir::MirInst::BytesEq { .. }
            | crate::mir::ir::MirInst::PatternMatch { .. }
            | crate::mir::ir::MirInst::TrimFast { .. }
    )
}

fn term_edge_args_to(
    term: &crate::mir::ir::MirTerm,
    target: MirBlockId,
    idx: usize,
) -> smallvec::SmallVec<[crate::mir::types::MirVal; 2]> {
    let mut out = smallvec::SmallVec::new();
    match term {
        crate::mir::ir::MirTerm::Jump { target: t, args } if *t == target => {
            if let Some(&v) = args.get(idx) {
                out.push(v);
            }
        }
        crate::mir::ir::MirTerm::Branch {
            then_bb,
            then_args,
            else_bb,
            else_args,
            ..
        } => {
            if *then_bb == target
                && let Some(&v) = then_args.get(idx)
            {
                out.push(v);
            }
            if *else_bb == target
                && let Some(&v) = else_args.get(idx)
            {
                out.push(v);
            }
        }
        _ => {}
    }
    out
}
