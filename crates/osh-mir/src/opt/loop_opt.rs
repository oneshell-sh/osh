//! Loop-invariant `GuardEpoch` hoisting, redundant `GuardEpoch` elimination,
//! static `LocalSlot` escape promotion, and `CompiledPattern` specialization.

use std::collections::VecDeque;

use osh_core::SmallBytes;
use smallvec::SmallVec;

use crate::ir::{MirFunction, MirInst, MirTerm};
use crate::opt::{collect_def_blocks, compute_rpo};
use crate::types::{BuiltinId, CompiledPattern, DeoptPoint, DeoptPointId, MirBlockId, MirVal};
use crate::verify::dom::Dominators;

/// Upgrades simple `CompiledPattern::Glob` entries in `func.patterns` into fast-path
/// `Literal`, `PrefixWildcard`, `SuffixWildcard`, or `Contains` variants.
///
/// Returns the number of patterns specialized.
pub(crate) fn specialize_patterns(func: &mut MirFunction) -> usize {
    let mut specialized = 0usize;
    for pat in &mut func.patterns {
        if let CompiledPattern::Glob(raw) = pat
            && let Some(upgraded) = classify_simple_glob(raw.as_bytes())
        {
            *pat = upgraded;
            specialized += 1;
        }
    }
    specialized
}

fn classify_simple_glob(bytes: &[u8]) -> Option<CompiledPattern> {
    let lead_stars = bytes.iter().take_while(|&&b| b == b'*').count();
    if lead_stars == bytes.len() && lead_stars > 0 {
        return Some(CompiledPattern::PrefixWildcard {
            suffix: SmallBytes::empty(),
        });
    }

    let after_lead = &bytes[lead_stars..];
    let trail_stars = after_lead.iter().rev().take_while(|&&b| b == b'*').count();
    let core = &after_lead[..after_lead.len() - trail_stars];

    if core.iter().copied().any(is_glob_meta) {
        return None;
    }

    let has_lead = lead_stars > 0;
    let has_trail = trail_stars > 0;
    let lit = SmallBytes::from_slice(core);
    Some(match (has_lead, has_trail) {
        (false, false) => CompiledPattern::Literal(lit),
        (true, false) => CompiledPattern::PrefixWildcard { suffix: lit },
        (false, true) => CompiledPattern::SuffixWildcard { prefix: lit },
        (true, true) => CompiledPattern::Contains(lit),
    })
}

const fn is_glob_meta(b: u8) -> bool {
    matches!(
        b,
        b'*' | b'?' | b'[' | b']' | b'\\' | b'(' | b')' | b'|' | b'<' | b'>' | b'#' | b'^' | b'~'
    )
}

fn call_escapes_locals(func: &MirFunction, target: osh_core::Symbol) -> bool {
    let mut found = false;
    for callee in &func.sub_funcs {
        if callee.name == Some(target) {
            found = true;
            if callee.effects.dynamic_eval || callee.effects.mutates_process_state {
                return true;
            }
        }
    }
    !found
}

/// Updates [`crate::LocalSlotMeta::escapes_to_dynamic`] for every local slot based on
/// whether reachable code performs dynamic evaluation or dynamic-scope calls.
///
/// Returns the number of slots promoted from `escapes_to_dynamic = true` to `false`.
pub(crate) fn update_local_slot_escapes(func: &mut MirFunction) -> usize {
    if func.blocks.is_empty() || func.local_slots.is_empty() {
        return 0;
    }

    let rpo = compute_rpo(func);
    let mut escapes = func.effects.dynamic_eval;

    if !escapes {
        'scan: for bb in rpo {
            for (inst, _) in &func.blocks[bb.index()].insts {
                let triggers_escape = match *inst {
                    MirInst::CallShellFunc { target, .. } => call_escapes_locals(func, target),
                    MirInst::ExecSimple { .. }
                    | MirInst::ExecBuiltinFast {
                        builtin: BuiltinId::Eval | BuiltinId::Source,
                        ..
                    } => true,
                    _ => false,
                };
                if triggers_escape {
                    escapes = true;
                    break 'scan;
                }
            }
        }
    }

    let mut promoted = 0usize;
    for slot in &mut func.local_slots {
        if slot.escapes_to_dynamic && !escapes {
            promoted += 1;
        }
        slot.escapes_to_dynamic = escapes;
    }
    promoted
}

/// Hoists loop-invariant `GuardEpoch` checks out of epoch-pure natural loops into
/// dedicated preheaders and eliminates redundant duplicate `GuardEpoch` instructions
/// along epoch-pure paths while preserving every guard after an epoch-mutating op.
///
/// Returns `(guards_hoisted, guards_eliminated)`.
pub(crate) fn hoist_and_dedup_epoch_guards(func: &mut MirFunction) -> (usize, usize) {
    if func.blocks.is_empty() {
        return (0, 0);
    }

    let dom = Dominators::compute(func);
    let rpo = compute_rpo(func);
    let preds = build_reachable_preds(func, &rpo);
    let def_bb = collect_def_blocks(func);

    let hoisted = hoist_loop_epoch_guards(func, &dom, &rpo, &preds, &def_bb);
    let eliminated = eliminate_redundant_epoch_guards(func, &dom, &rpo, &preds);
    (hoisted, eliminated)
}

/// Returns `true` if `inst` may increment `ShellState::scopes.scope_epoch`.
pub(crate) const fn mutates_scope_epoch(inst: &MirInst) -> bool {
    matches!(
        inst,
        MirInst::CallShellFunc { .. }
            | MirInst::ExecSimple { .. }
            | MirInst::ExecBuiltinFast { .. }
            | MirInst::ExecSubshell { .. }
            | MirInst::ExecPipeline { .. }
            | MirInst::StoreDynVar { .. }
            | MirInst::ParamExpandGeneral { .. }
            | MirInst::WordBuild { .. }
    )
}

/// Returns `true` if `inst` is observable, may trap/deopt, or may mutate state, preventing a
/// subsequent `GuardEpoch` in the same loop header from being hoisted ahead of it.
const fn blocks_epoch_hoist(inst: &MirInst) -> bool {
    !matches!(
        inst,
        MirInst::GuardEpoch { .. }
            | MirInst::ConstInt { .. }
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
            | MirInst::TrimFast { .. }
            | MirInst::ReplaceFast { .. }
            | MirInst::IntToBytes { .. }
            | MirInst::BytesConcat { .. }
            | MirInst::AssocGet { .. }
            | MirInst::AssocExists { .. }
    )
}

pub(super) fn build_reachable_preds(
    func: &MirFunction,
    rpo: &[MirBlockId],
) -> Vec<Vec<MirBlockId>> {
    let n = func.blocks.len();
    let mut preds = vec![Vec::new(); n];
    for &bb in rpo {
        func.blocks[bb.index()]
            .term
            .visit_successors(&func.switch_tables, |succ| {
                if succ.index() < n {
                    preds[succ.index()].push(bb);
                }
            });
    }
    preds
}

fn hoist_loop_epoch_guards(
    func: &mut MirFunction,
    dom: &Dominators,
    rpo: &[MirBlockId],
    preds: &[Vec<MirBlockId>],
    def_bb: &[Option<MirBlockId>],
) -> usize {
    let mut hoisted = 0usize;

    // Visit inner loops before outer loops (reverse RPO) so nested loops hoist outward cleanly.
    for &header in rpo.iter().rev() {
        if header == MirBlockId(0) {
            continue;
        }
        let backedges: SmallVec<[MirBlockId; 2]> = preds[header.index()]
            .iter()
            .copied()
            .filter(|&p| dom.dominates(header, p))
            .collect();
        if backedges.is_empty() {
            continue;
        }

        let loop_mask = collect_natural_loop(func.blocks.len(), header, &backedges, preds);

        // Require the entire loop body to be epoch-pure before hoisting out of the loop.
        let is_epoch_pure = (0..func.blocks.len()).filter(|&i| loop_mask[i]).all(|i| {
            func.blocks[i]
                .insts
                .iter()
                .all(|(inst, _)| !mutates_scope_epoch(inst))
        });
        if !is_epoch_pure {
            continue;
        }

        let outside_preds: SmallVec<[MirBlockId; 2]> = preds[header.index()]
            .iter()
            .copied()
            .filter(|&p| !loop_mask[p.index()])
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        let preheader_jump_args = match &func.blocks[preheader.index()].term {
            MirTerm::Jump { target, args } if *target == header => args.clone(),
            _ => continue,
        };

        let mut preheader_guards =
            collect_active_guards_at_end(&func.blocks[preheader.index()].insts);
        let header_params = func.blocks[header.index()].params.clone();

        // Collect loop-invariant GuardEpoch instructions from the loop header only (guaranteed
        // to execute on every loop entry, so hoisting into the preheader with header's deopt
        // state cannot speculatively trap on untaken conditional branches).
        let mut candidates = Vec::new();
        for &(ref inst, span) in &func.blocks[header.index()].insts {
            if let MirInst::GuardEpoch {
                expected_epoch_val,
                deopt,
            } = *inst
            {
                candidates.push((expected_epoch_val, deopt, span));
            } else if blocks_epoch_hoist(inst) {
                break;
            }
        }

        for (epoch_val, deopt, span) in candidates {
            if preheader_guards.contains(&epoch_val) {
                continue;
            }
            let Some(epoch_def) = def_bb.get(epoch_val.index()).and_then(|b| *b) else {
                continue;
            };
            if !dom.dominates(epoch_def, preheader) {
                continue;
            }

            let Some(hoisted_deopt) = resolve_preheader_deopt(
                func,
                deopt,
                preheader,
                &header_params,
                &preheader_jump_args,
                def_bb,
                dom,
            ) else {
                continue;
            };

            func.blocks[preheader.index()].insts.push((
                MirInst::GuardEpoch {
                    expected_epoch_val: epoch_val,
                    deopt: hoisted_deopt,
                },
                span,
            ));
            preheader_guards.push(epoch_val);
            hoisted += 1;
        }
    }

    hoisted
}

pub(super) fn collect_natural_loop(
    block_count: usize,
    header: MirBlockId,
    backedges: &[MirBlockId],
    preds: &[Vec<MirBlockId>],
) -> Vec<bool> {
    let mut in_loop = vec![false; block_count];
    in_loop[header.index()] = true;
    let mut worklist = VecDeque::new();

    for &b in backedges {
        if !in_loop[b.index()] {
            in_loop[b.index()] = true;
            worklist.push_back(b);
        }
    }

    while let Some(curr) = worklist.pop_front() {
        for &p in &preds[curr.index()] {
            if !in_loop[p.index()] {
                in_loop[p.index()] = true;
                worklist.push_back(p);
            }
        }
    }

    in_loop
}

fn collect_active_guards_at_end(insts: &[(MirInst, osh_core::Span)]) -> SmallVec<[MirVal; 4]> {
    let mut active = SmallVec::new();
    for (inst, _) in insts {
        if mutates_scope_epoch(inst) {
            active.clear();
        } else if let MirInst::GuardEpoch {
            expected_epoch_val, ..
        } = *inst
            && !active.contains(&expected_epoch_val)
        {
            active.push(expected_epoch_val);
        }
    }
    active
}

fn resolve_preheader_deopt(
    func: &mut MirFunction,
    deopt: DeoptPointId,
    preheader: MirBlockId,
    header_params: &[(MirVal, crate::types::MirTy)],
    preheader_jump_args: &[MirVal],
    def_bb: &[Option<MirBlockId>],
    dom: &Dominators,
) -> Option<DeoptPointId> {
    let point = func.deopt_points.get(deopt.index())?;

    let mut needs_remap = false;
    let mut remapped = SmallVec::with_capacity(point.live_mappings.len());

    for &(reg, val) in &point.live_mappings {
        let val_def = def_bb.get(val.index()).and_then(|b| *b)?;
        if dom.dominates(val_def, preheader) {
            remapped.push((reg, val));
            continue;
        }
        // Remap loop header block parameters to the preheader jump's initial arguments.
        let param_idx = header_params.iter().position(|&(p, _)| p == val)?;
        let init_val = *preheader_jump_args.get(param_idx)?;
        let init_def = def_bb.get(init_val.index()).and_then(|b| *b)?;
        if !dom.dominates(init_def, preheader) {
            return None;
        }
        needs_remap = true;
        remapped.push((reg, init_val));
    }

    if !needs_remap {
        return Some(deopt);
    }

    let tier1_pc = point.tier1_pc;
    let new_id = u32::try_from(func.deopt_points.len()).ok()?;
    func.deopt_points.push(DeoptPoint {
        tier1_pc,
        live_mappings: remapped,
    });
    Some(DeoptPointId(new_id))
}

#[derive(Clone, Eq, PartialEq, Debug)]
enum AvailGuards {
    All,
    Specific(SmallVec<[MirVal; 4]>),
}

impl AvailGuards {
    fn empty() -> Self {
        Self::Specific(SmallVec::new())
    }

    fn intersect(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, x) | (x, Self::All) => x.clone(),
            (Self::Specific(a), Self::Specific(b)) => {
                let mut out = SmallVec::new();
                for &v in a {
                    if b.contains(&v) {
                        out.push(v);
                    }
                }
                Self::Specific(out)
            }
        }
    }

    fn insert(&mut self, val: MirVal) {
        if let Self::Specific(list) = self
            && let Err(pos) = list.binary_search(&val)
        {
            list.insert(pos, val);
        }
    }

    fn contains(&self, val: MirVal) -> bool {
        match self {
            Self::All => true,
            Self::Specific(list) => list.binary_search(&val).is_ok(),
        }
    }
}

fn transfer_guards(insts: &[(MirInst, osh_core::Span)], input: &AvailGuards) -> AvailGuards {
    let mut state = input.clone();
    for (inst, _) in insts {
        if mutates_scope_epoch(inst) {
            state = AvailGuards::empty();
        } else if let MirInst::GuardEpoch {
            expected_epoch_val, ..
        } = *inst
        {
            state.insert(expected_epoch_val);
        }
    }
    state
}

fn eliminate_redundant_epoch_guards(
    func: &mut MirFunction,
    dom: &Dominators,
    rpo: &[MirBlockId],
    preds: &[Vec<MirBlockId>],
) -> usize {
    let n = func.blocks.len();
    let mut avail_in = vec![AvailGuards::empty(); n];
    let mut avail_out = vec![AvailGuards::empty(); n];

    for &bb in rpo {
        if bb != MirBlockId(0) {
            avail_in[bb.index()] = AvailGuards::All;
        }
        avail_out[bb.index()] =
            transfer_guards(&func.blocks[bb.index()].insts, &avail_in[bb.index()]);
    }

    let mut changed = true;
    while changed {
        changed = false;
        for &bb in rpo {
            if bb == MirBlockId(0) {
                continue;
            }
            let mut merged = AvailGuards::All;
            for &p in &preds[bb.index()] {
                merged = merged.intersect(&avail_out[p.index()]);
            }
            if merged != avail_in[bb.index()] {
                avail_in[bb.index()] = merged;
                avail_out[bb.index()] =
                    transfer_guards(&func.blocks[bb.index()].insts, &avail_in[bb.index()]);
                changed = true;
            }
        }
    }

    let mut eliminated = 0usize;
    for (bi, block) in func.blocks.iter_mut().enumerate() {
        let bb = MirBlockId(bi as u32);
        let mut active = if dom.is_reachable(bb) {
            avail_in[bi].clone()
        } else {
            AvailGuards::empty()
        };

        block.insts.retain(|(inst, _)| {
            if mutates_scope_epoch(inst) {
                active = AvailGuards::empty();
                return true;
            }
            if let MirInst::GuardEpoch {
                expected_epoch_val, ..
            } = *inst
            {
                if active.contains(expected_epoch_val) {
                    eliminated += 1;
                    return false;
                }
                active.insert(expected_epoch_val);
            }
            true
        });
    }

    eliminated
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, Interner, SourceId, Span};
    use smallvec::smallvec;

    use crate::opt::optimize_mir;
    use crate::opt::tv::{TvDeoptKind, TvEnv, TvOutcome, interp_mir};
    use crate::{CmpOp, DeoptPoint, LocalSlotMeta, MirBuilder, MirTy, verify_mir};

    #[test]
    fn guard_epoch_not_hoisted_past_header_safepoint_or_store() {
        let sp = Span::new(SourceId(0), 0, 0);
        let mut interner = Interner::new();
        let sym_x = interner.intern_str("x");

        let build = |with_store: bool| {
            let mut b = MirBuilder::new(None, DialectId::Zsh);
            let slot_x = b.add_local(LocalSlotMeta {
                name: sym_x,
                speculated_ty: MirTy::Int64,
                escapes_to_dynamic: false,
            });
            let entry = b.create_block();
            let header = b.create_loop_header();
            let body = b.create_block();
            let exit = b.create_block();
            let i_phi = b.add_block_param(header, MirTy::Int64);
            let deopt = b.add_deopt_point(DeoptPoint {
                tier1_pc: 1,
                live_mappings: smallvec![(0, i_phi)],
            });

            b.switch_to_block(entry);
            let zero = b.const_int(0, sp);
            let one = b.const_int(1, sp);
            let limit = b.const_int(3, sp);
            let epoch = b.const_int(5, sp);
            b.jump(header, smallvec![zero]);

            b.switch_to_block(header);
            if with_store {
                b.store_local_int(slot_x, i_phi, sp);
            } else {
                b.safepoint(deopt, sp);
            }
            b.guard_epoch(epoch, deopt, sp);
            let cond = b.icmp(CmpOp::Lt, i_phi, limit, sp);
            b.branch(cond, body, smallvec![], exit, smallvec![]);

            b.switch_to_block(body);
            let next_i = b.iadd(i_phi, one, sp);
            b.jump(header, smallvec![next_i]);

            b.switch_to_block(exit);
            let st = b.int_to_status(one, sp);
            b.ret(st);
            b.build_verified().expect("valid MIR")
        };

        let before_sp = build(false);
        let mut after_sp = before_sp.clone();
        let stats_sp = optimize_mir(&mut after_sp);
        assert_eq!(verify_mir(&after_sp), Ok(()));
        assert_eq!(stats_sp.guards_hoisted, 0);

        let env = TvEnv {
            slots: vec![0],
            scope_epoch: 6,
            pending_signals: 1,
        };
        let out_before = interp_mir(&before_sp, &env, 64).expect("interp before");
        let out_after = interp_mir(&after_sp, &env, 64).expect("interp after");
        assert!(matches!(
            out_before,
            TvOutcome::Deopt {
                kind: TvDeoptKind::SignalPending,
                ..
            }
        ));
        assert_eq!(out_before, out_after);

        let mut after_store = build(true);
        let stats_store = optimize_mir(&mut after_store);
        assert_eq!(verify_mir(&after_store), Ok(()));
        assert_eq!(stats_store.guards_hoisted, 0);
    }
}
