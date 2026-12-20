use std::collections::VecDeque;

use crate::mir::ir::MirFunction;
use crate::mir::types::MirBlockId;

/// Bitset-based dominator analysis over blocks reachable from entry block `bb0`.
pub(crate) struct Dominators {
    reachable: Vec<bool>,
    words: usize,
    bits: Vec<u64>,
}

impl Dominators {
    pub(crate) fn compute(func: &MirFunction) -> Self {
        let n = func.blocks.len();
        let mut reachable = vec![false; n];
        let mut queue = VecDeque::new();
        reachable[0] = true;
        queue.push_back(0usize);

        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        while let Some(b) = queue.pop_front() {
            func.blocks[b]
                .term
                .visit_successors(&func.switch_tables, |succ| {
                    let s = succ.index();
                    if s < n {
                        preds[s].push(b);
                        if !reachable[s] {
                            reachable[s] = true;
                            queue.push_back(s);
                        }
                    }
                });
        }

        let words = n.div_ceil(64);
        let mut bits = vec![0u64; n * words];
        bits[0] = 1;
        for b in 1..n {
            if reachable[b] {
                for w in 0..words {
                    bits[b * words + w] = u64::MAX;
                }
            }
        }

        let mut scratch = vec![0u64; words];
        let mut changed = true;
        while changed {
            changed = false;
            for b in 1..n {
                if !reachable[b] || preds[b].is_empty() {
                    continue;
                }
                scratch.fill(u64::MAX);
                for &p in &preds[b] {
                    for (w, slot) in scratch.iter_mut().enumerate() {
                        *slot &= bits[p * words + w];
                    }
                }
                scratch[b / 64] |= 1u64 << (b % 64);
                let row = &mut bits[b * words..(b + 1) * words];
                if row != scratch.as_slice() {
                    row.copy_from_slice(&scratch);
                    changed = true;
                }
            }
        }

        Self {
            reachable,
            words,
            bits,
        }
    }

    pub(crate) fn is_reachable(&self, bb: MirBlockId) -> bool {
        self.reachable.get(bb.index()).copied().unwrap_or(false)
    }

    pub(crate) fn dominates(&self, def_bb: MirBlockId, use_bb: MirBlockId) -> bool {
        let d = def_bb.index();
        let u = use_bb.index();
        if !self.is_reachable(def_bb) || !self.is_reachable(use_bb) {
            return false;
        }
        (self.bits[u * self.words + (d / 64)] & (1u64 << (d % 64))) != 0
    }
}
