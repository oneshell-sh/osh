//! Layer 2 Shell MIR optimization pipeline.
//!
//! Orchestrates constant folding, algebraic simplification, copy propagation,
//! dead-code elimination, bottom-up static effect analysis, loop-invariant
//! `GuardEpoch` hoisting, static `LocalSlot` promotion, and pattern specialization.

pub mod const_fold;
pub mod fact_prop;
pub mod loop_opt;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tv;

use crate::ir::MirFunction;
use crate::types::MirBlockId;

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
    }
}

/// Runs the full Layer 2 optimization pipeline over `func` and recursively over all
/// nested `func.sub_funcs` (bottom-up), preserving [`crate::verify_mir`] invariants.
pub fn optimize_mir(func: &mut MirFunction) -> OptStats {
    let mut stats = OptStats::default();

    // Optimize child sub-functions bottom-up so parent effect analysis sees final purity.
    for sub in &mut func.sub_funcs {
        stats.merge(optimize_mir(sub));
    }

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

    if fact_stats.any_change() {
        stats.merge(const_fold::run(func));
        debug_verify(func, "post_fact_prop_const_fold");
    } else if eliminated > 0 {
        stats.insts_eliminated += const_fold::eliminate_dead_code(func);
        debug_verify(func, "post_hoist_dce");
    }

    stats
}

#[cfg(any(debug_assertions, test))]
fn debug_verify(func: &MirFunction, pass: &str) {
    let result = crate::verify_mir(func);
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
