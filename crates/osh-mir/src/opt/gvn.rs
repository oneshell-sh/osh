//! Dominator-scoped Global Value Numbering (GVN) over Shell MIR.
//!
//! Walks the dominator tree in preorder with an undo log (zero per-block map clones).
//! Canonicalizes commutative keys by [`MirVal`] id for `IAdd`, `IMul`, `BytesEq`,
//! `ICmp::Eq`, and `ICmp::Ne`. Eliminates duplicate pure scalar, bytes, and pattern
//! instructions while skipping effectful, state, guard, and trapping (`IDiv`) ops.

use std::collections::{HashMap, HashSet};

use osh_hir::TrimSide;
use smallvec::SmallVec;

use crate::ir::{MirFunction, MirInst, MirTerm};
use crate::opt::compute_rpo;
use crate::types::{CmpOp, LocalSlot, MirBlockId, MirVal};
use crate::verify::dom::Dominators;

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
enum GvnKey {
    ConstInt(i64),
    ConstFloat(u64),
    ConstBytes(u32),
    IAdd(MirVal, MirVal),
    ISub(MirVal, MirVal),
    IMul(MirVal, MirVal),
    IBitAnd(MirVal, MirVal),
    IBitOr(MirVal, MirVal),
    IBitXor(MirVal, MirVal),
    IShl(MirVal, MirVal),
    IShr(MirVal, MirVal),
    ICmp(CmpOp, MirVal, MirVal),
    BoolNot(MirVal),
    IntToStatus(MirVal),
    BytesLen(MirVal),
    BytesEq(MirVal, MirVal),
    PatternMatch(MirVal, u32),
    TrimFast {
        src: MirVal,
        pat: u32,
        side: TrimSide,
        longest: bool,
    },
}

impl GvnKey {
    fn from_inst(inst: &MirInst) -> Option<(MirVal, Self)> {
        match *inst {
            MirInst::ConstInt { dst, val } => Some((dst, Self::ConstInt(val))),
            MirInst::ConstFloat { dst, val } => Some((dst, Self::ConstFloat(val.to_bits()))),
            MirInst::ConstBytes { dst, lit } => Some((dst, Self::ConstBytes(lit))),
            MirInst::IAdd { dst, lhs, rhs } => {
                let (a, b) = sort_pair(lhs, rhs);
                Some((dst, Self::IAdd(a, b)))
            }
            MirInst::ISub { dst, lhs, rhs } => Some((dst, Self::ISub(lhs, rhs))),
            MirInst::IMul { dst, lhs, rhs } => {
                let (a, b) = sort_pair(lhs, rhs);
                Some((dst, Self::IMul(a, b)))
            }
            MirInst::IBitAnd { dst, lhs, rhs } => {
                let (a, b) = sort_pair(lhs, rhs);
                Some((dst, Self::IBitAnd(a, b)))
            }
            MirInst::IBitOr { dst, lhs, rhs } => {
                let (a, b) = sort_pair(lhs, rhs);
                Some((dst, Self::IBitOr(a, b)))
            }
            MirInst::IBitXor { dst, lhs, rhs } => {
                let (a, b) = sort_pair(lhs, rhs);
                Some((dst, Self::IBitXor(a, b)))
            }
            MirInst::IShl { dst, lhs, rhs } => Some((dst, Self::IShl(lhs, rhs))),
            MirInst::IShr { dst, lhs, rhs } => Some((dst, Self::IShr(lhs, rhs))),
            MirInst::ICmp { dst, op, lhs, rhs } => {
                let (a, b) = if matches!(op, CmpOp::Eq | CmpOp::Ne) {
                    sort_pair(lhs, rhs)
                } else {
                    (lhs, rhs)
                };
                Some((dst, Self::ICmp(op, a, b)))
            }
            MirInst::BoolNot { dst, src } => Some((dst, Self::BoolNot(src))),
            MirInst::IntToStatus { dst, src } => Some((dst, Self::IntToStatus(src))),
            MirInst::BytesLen { dst, src } => Some((dst, Self::BytesLen(src))),
            MirInst::BytesEq { dst, lhs, rhs } => {
                let (a, b) = sort_pair(lhs, rhs);
                Some((dst, Self::BytesEq(a, b)))
            }
            MirInst::PatternMatch { dst, src, pat } => Some((dst, Self::PatternMatch(src, pat))),
            MirInst::TrimFast {
                dst,
                src,
                pat,
                side,
                longest,
            } => Some((
                dst,
                Self::TrimFast {
                    src,
                    pat,
                    side,
                    longest,
                },
            )),
            // Skip IDiv (may trap/deopt on 0 or i64::MIN / -1) and all state/effect/guard ops.
            _ => None,
        }
    }

    fn is_bytes_op(self) -> bool {
        matches!(
            self,
            Self::BytesLen(_)
                | Self::BytesEq(_, _)
                | Self::PatternMatch(_, _)
                | Self::TrimFast { .. }
        )
    }

    fn bytes_operands(self) -> SmallVec<[MirVal; 2]> {
        let mut out = SmallVec::new();
        match self {
            Self::BytesLen(s) | Self::PatternMatch(s, _) | Self::TrimFast { src: s, .. } => {
                out.push(s);
            }
            Self::BytesEq(a, b) => {
                out.push(a);
                out.push(b);
            }
            _ => {}
        }
        out
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum BytesDep {
    Immutable,
    Local(LocalSlot),
    Trim(u32),
    Array(u16),
    Scratch,
    Unknown,
}

#[derive(Clone, Debug)]
struct BytesSummary {
    deps: Vec<BytesDep>,
    written_bytes_slots: HashSet<LocalSlot>,
    written_array_slots: HashSet<u16>,
    any_scratch_write: bool,
    any_trim_write: bool,
}

impl BytesSummary {
    fn compute(func: &MirFunction) -> Self {
        let mut deps = vec![BytesDep::Unknown; func.val_types.len()];
        let mut written_bytes_slots = HashSet::new();
        let mut written_array_slots = HashSet::new();
        let mut any_scratch_write = false;
        let mut any_trim_write = false;

        for block in &func.blocks {
            for (inst, _) in &block.insts {
                match *inst {
                    MirInst::ConstBytes { dst, .. } => deps[dst.index()] = BytesDep::Immutable,
                    MirInst::LoadLocalBytes { dst, slot } => {
                        deps[dst.index()] = BytesDep::Local(slot);
                    }
                    MirInst::BytesCopy { dst, slot, .. } => {
                        deps[dst.index()] = BytesDep::Local(slot);
                        written_bytes_slots.insert(slot);
                    }
                    MirInst::StoreLocalBytes { slot, .. } => {
                        written_bytes_slots.insert(slot);
                    }
                    MirInst::TrimFast { dst, pat, .. } => {
                        deps[dst.index()] = BytesDep::Trim(pat);
                        any_trim_write = true;
                    }
                    MirInst::ArrayGet { dst, arr_slot, .. } => {
                        deps[dst.index()] = BytesDep::Array(arr_slot);
                    }
                    MirInst::ArraySet { arr_slot, .. } => {
                        written_array_slots.insert(arr_slot);
                    }
                    MirInst::BytesConcat { dst, .. }
                    | MirInst::IntToBytes { dst, .. }
                    | MirInst::AssocGet { dst, .. }
                    | MirInst::ReplaceFast { dst, .. } => {
                        deps[dst.index()] = BytesDep::Scratch;
                        any_scratch_write = true;
                    }
                    _ => {}
                }
            }
        }

        Self {
            deps,
            written_bytes_slots,
            written_array_slots,
            any_scratch_write,
            any_trim_write,
        }
    }

    fn is_dep_mutable(&self, dep: BytesDep) -> bool {
        match dep {
            BytesDep::Immutable => false,
            BytesDep::Local(slot) => self.written_bytes_slots.contains(&slot),
            BytesDep::Trim(_) => self.any_trim_write,
            BytesDep::Array(slot) => self.written_array_slots.contains(&slot),
            BytesDep::Scratch => self.any_scratch_write,
            BytesDep::Unknown => {
                !self.written_bytes_slots.is_empty()
                    || !self.written_array_slots.is_empty()
                    || self.any_scratch_write
                    || self.any_trim_write
            }
        }
    }

    fn key_is_mutable_at_merge(&self, key: GvnKey) -> bool {
        if !key.is_bytes_op() {
            return false;
        }
        if matches!(key, GvnKey::TrimFast { .. }) {
            return true;
        }
        key.bytes_operands().into_iter().any(|v| {
            self.is_dep_mutable(
                self.deps
                    .get(v.index())
                    .copied()
                    .unwrap_or(BytesDep::Unknown),
            )
        })
    }
}

enum UndoEntry {
    Inserted(GvnKey),
    Removed(GvnKey, MirVal),
}

struct GvnState<'a> {
    table: HashMap<GvnKey, MirVal>,
    undo: Vec<UndoEntry>,
    alias: Vec<Option<MirVal>>,
    summary: &'a BytesSummary,
}

impl<'a> GvnState<'a> {
    fn new(val_count: usize, summary: &'a BytesSummary) -> Self {
        Self {
            table: HashMap::new(),
            undo: Vec::new(),
            alias: vec![None; val_count],
            summary,
        }
    }

    fn rollback(&mut self, mark: usize) {
        while self.undo.len() > mark {
            match self.undo.pop() {
                Some(UndoEntry::Inserted(k)) => {
                    self.table.remove(&k);
                }
                Some(UndoEntry::Removed(k, v)) => {
                    self.table.insert(k, v);
                }
                None => break,
            }
        }
    }

    fn remove_matching(&mut self, mut pred: impl FnMut(GvnKey) -> bool) {
        let doomed: Vec<GvnKey> = self.table.keys().copied().filter(|&k| pred(k)).collect();
        for key in doomed {
            if let Some(val) = self.table.remove(&key) {
                self.undo.push(UndoEntry::Removed(key, val));
            }
        }
    }

    fn invalidate_for_kept_inst(&mut self, inst: &MirInst) {
        let deps = &self.summary.deps;
        let kill_dep = |k: GvnKey, pred: &dyn Fn(BytesDep) -> bool| {
            k.bytes_operands()
                .into_iter()
                .any(|v| pred(deps.get(v.index()).copied().unwrap_or(BytesDep::Unknown)))
        };
        match *inst {
            MirInst::StoreLocalBytes { slot, .. } | MirInst::BytesCopy { slot, .. } => {
                self.remove_matching(|k| {
                    kill_dep(k, &|d| {
                        matches!(d, BytesDep::Local(s) if s == slot) || d == BytesDep::Unknown
                    })
                });
            }
            MirInst::TrimFast { pat, .. } => {
                self.remove_matching(|k| {
                    matches!(k, GvnKey::TrimFast { pat: p, .. } if p == pat)
                        || kill_dep(k, &|d| {
                            matches!(d, BytesDep::Trim(p) if p == pat) || d == BytesDep::Unknown
                        })
                });
            }
            MirInst::ArraySet { arr_slot, .. } => {
                self.remove_matching(|k| {
                    kill_dep(k, &|d| {
                        matches!(d, BytesDep::Array(a) if a == arr_slot) || d == BytesDep::Unknown
                    })
                });
            }
            MirInst::BytesConcat { .. }
            | MirInst::IntToBytes { .. }
            | MirInst::AssocGet { .. }
            | MirInst::ReplaceFast { .. } => {
                self.remove_matching(|k| {
                    kill_dep(k, &|d| matches!(d, BytesDep::Scratch | BytesDep::Unknown))
                });
            }
            _ => {}
        }
    }

    fn invalidate_at_merge(&mut self) {
        let summary = self.summary;
        self.remove_matching(|k| summary.key_is_mutable_at_merge(k));
    }

    fn insert(&mut self, key: GvnKey, val: MirVal) {
        if let Some(prev) = self.table.insert(key, val) {
            self.undo.push(UndoEntry::Removed(key, prev));
        } else {
            self.undo.push(UndoEntry::Inserted(key));
        }
    }
}

/// Runs single-pass dominator-scoped GVN over `func`.
///
/// Returns the number of duplicate pure instructions eliminated.
pub(crate) fn run(func: &mut MirFunction) -> usize {
    if func.blocks.is_empty() {
        return 0;
    }

    let dom = Dominators::compute(func);
    let rpo = compute_rpo(func);
    let preds = build_reachable_preds(func, &rpo);
    let children = build_dom_tree_children(func.blocks.len(), &dom, &rpo);
    let summary = BytesSummary::compute(func);
    let mut state = GvnState::new(func.val_types.len(), &summary);
    let mut remove_flags: Vec<Vec<bool>> = func
        .blocks
        .iter()
        .map(|b| vec![false; b.insts.len()])
        .collect();
    let mut eliminated = 0usize;

    let mut stack = vec![Ok(MirBlockId(0))];
    while let Some(frame) = stack.pop() {
        let bb = match frame {
            Err(mark) => {
                state.rollback(mark);
                continue;
            }
            Ok(bb) => bb,
        };
        let mark = state.undo.len();
        let bi = bb.index();
        if bb != MirBlockId(0) && (preds[bi].len() != 1 || func.blocks[bi].is_loop_header) {
            state.invalidate_at_merge();
        }

        for (ii, (inst, _)) in func.blocks[bi].insts.iter_mut().enumerate() {
            rewrite_inst_uses(inst, &state.alias);
            if let Some((dst, key)) = GvnKey::from_inst(inst) {
                if let Some(&prev) = state.table.get(&key) {
                    if prev != dst {
                        state.alias[dst.index()] = Some(prev);
                        remove_flags[bi][ii] = true;
                        eliminated += 1;
                        continue;
                    }
                } else {
                    state.invalidate_for_kept_inst(inst);
                    state.insert(key, dst);
                    continue;
                }
            }
            state.invalidate_for_kept_inst(inst);
        }

        rewrite_term_uses(&mut func.blocks[bi].term, &state.alias);
        stack.push(Err(mark));
        stack.extend(children[bi].iter().rev().copied().map(Ok));
    }

    if eliminated > 0 {
        for (bi, block) in func.blocks.iter_mut().enumerate() {
            let flags = &remove_flags[bi];
            let mut idx = 0usize;
            block.insts.retain(|_| {
                let keep = !flags[idx];
                idx += 1;
                keep
            });
            for (inst, _) in &mut block.insts {
                rewrite_inst_uses(inst, &state.alias);
            }
            rewrite_term_uses(&mut block.term, &state.alias);
        }
        for deopt in &mut func.deopt_points {
            for (_, val) in &mut deopt.live_mappings {
                *val = resolve_alias(&state.alias, *val);
            }
        }
    }

    eliminated
}

const fn sort_pair(a: MirVal, b: MirVal) -> (MirVal, MirVal) {
    if a.0 <= b.0 { (a, b) } else { (b, a) }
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

fn rewrite_inst_uses(inst: &mut MirInst, alias: &[Option<MirVal>]) {
    inst.visit_uses_mut(|v| *v = resolve_alias(alias, *v));
}

fn rewrite_term_uses(term: &mut MirTerm, alias: &[Option<MirVal>]) {
    term.visit_uses_mut(|v| *v = resolve_alias(alias, *v));
}

#[cfg(test)]
mod bitwise_tests {
    use osh_core::{DialectId, Interner, SourceId, Span};

    use crate::builder::MirBuilder;
    use crate::ir::MirInst;
    use crate::opt::optimize_mir;
    use crate::opt::tv::{TvEnv, TvOutcome, interp_mir};
    use crate::types::{LocalSlotMeta, MirTy};

    #[test]
    fn bitwise_ops_verify_fold_gvn_and_match_tv() {
        let mut interner = Interner::new();
        let span = Span::new(SourceId(0), 0, 1);
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let s_a = b.add_local(LocalSlotMeta {
            name: interner.intern_str("a"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_b = b.add_local(LocalSlotMeta {
            name: interner.intern_str("b"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_out = b.add_local(LocalSlotMeta {
            name: interner.intern_str("out"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let a = b.load_local_int(s_a, span);
        let bv = b.load_local_int(s_b, span);
        // Commutative GVN duplicate: (a ^ b) and (b ^ a) should collapse.
        let x1 = b.ibit_xor(a, bv, span);
        let x2 = b.ibit_xor(bv, a, span);
        let m1 = b.ibit_and(x1, x2, span);
        let zero = b.const_int(0, span);
        let or0 = b.ibit_or(m1, zero, span);
        let sh_cnt = b.const_int(64, span);
        let shl0 = b.ishl(or0, sh_cnt, span);
        let shr = b.ishr(shl0, bv, span);
        b.store_local_int(s_out, shr, span);
        let one = b.const_int(1, span);
        let st = b.int_to_status(one, span);
        b.ret(st);

        let before = b.build_verified().expect("valid bitwise MIR");
        let mut after = before.clone();
        let stats = optimize_mir(&mut after);
        assert!(stats.consts_folded > 0 || stats.gvn_eliminated > 0);
        // GVN eliminated duplicate xor and idempotence folded `x1 & x1 -> x1`, `| 0 -> x1`, `<< 64 -> x1`.
        let xor_count = after
            .blocks
            .iter()
            .flat_map(|bl| &bl.insts)
            .filter(|(i, _)| matches!(i, MirInst::IBitXor { .. }))
            .count();
        assert_eq!(xor_count, 1);

        for (av, shift) in [(-8i64, 1i64), (-8, 65), (i64::MIN, 63), (0x5a, 0), (1, -1)] {
            let env = TvEnv {
                slots: vec![av, shift, 0],
                scope_epoch: 1,
                pending_signals: 0,
            };
            let TvOutcome::Returned { slots: r0, .. } = interp_mir(&before, &env, 64).unwrap()
            else {
                panic!("expected return before opt");
            };
            let TvOutcome::Returned { slots: r1, .. } = interp_mir(&after, &env, 64).unwrap()
            else {
                panic!("expected return after opt");
            };
            assert_eq!(r0[2], r1[2], "mismatch for av={av}, shift={shift}");
            let expected = (av ^ shift).wrapping_shr((shift & 63) as u32);
            assert_eq!(
                r1[2], expected,
                "bad shift semantics for av={av}, shift={shift}"
            );
        }
    }
}
