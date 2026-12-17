pub(crate) mod dom;
mod error;

use crate::ir::{MirFunction, MirInst, MirTerm};
use crate::types::{DeoptPointId, LocalSlot, MirBlockId, MirTy, MirVal};

use dom::Dominators;
pub use error::MirVerifyError;

/// Verifies all structural, type, table-index, and SSA dominance invariants of `func`.
///
/// # Errors
///
/// Returns [`MirVerifyError`] on the first invariant violation found in `func` or any
/// nested sub-function in `func.sub_funcs`.
pub fn verify_mir(func: &MirFunction) -> Result<(), MirVerifyError> {
    if func.blocks.is_empty() {
        return Err(MirVerifyError::EmptyFunction);
    }

    let def_pos = collect_definitions(func)?;
    verify_unwind_regions(func)?;
    let dom = Dominators::compute(func);

    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = MirBlockId(bi as u32);
        for (ii, (inst, _)) in block.insts.iter().enumerate() {
            verify_inst(func, bb, ii + 1, inst, &def_pos, &dom)?;
        }
        verify_term(func, bb, &block.term, &def_pos, &dom)?;
    }

    for deopt in &func.deopt_points {
        for &(_, val) in &deopt.live_mappings {
            check_defined(func, MirBlockId(0), val, &def_pos)?;
        }
    }

    for sub in &func.sub_funcs {
        verify_mir(sub)?;
    }

    Ok(())
}

fn collect_definitions(
    func: &MirFunction,
) -> Result<Vec<Option<(MirBlockId, usize)>>, MirVerifyError> {
    let val_count = func.val_types.len();
    let mut def_pos: Vec<Option<(MirBlockId, usize)>> = vec![None; val_count];

    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = MirBlockId(bi as u32);
        for &(val, param_ty) in &block.params {
            let Some(&table_ty) = func.val_types.get(val.index()) else {
                return Err(MirVerifyError::InvalidValId {
                    block: bb,
                    val,
                    val_count,
                });
            };
            if table_ty != param_ty {
                return Err(MirVerifyError::BlockParamTypeMismatch {
                    block: bb,
                    val,
                    param_ty,
                    table_ty,
                });
            }
            if def_pos[val.index()].is_some() {
                return Err(MirVerifyError::DuplicateDefinition { block: bb, val });
            }
            def_pos[val.index()] = Some((bb, 0));
        }

        for (ii, (inst, _)) in block.insts.iter().enumerate() {
            if let Some(dst) = inst.def() {
                if dst.index() >= val_count {
                    return Err(MirVerifyError::InvalidValId {
                        block: bb,
                        val: dst,
                        val_count,
                    });
                }
                if def_pos[dst.index()].is_some() {
                    return Err(MirVerifyError::DuplicateDefinition {
                        block: bb,
                        val: dst,
                    });
                }
                def_pos[dst.index()] = Some((bb, ii + 1));
            }
        }
    }
    Ok(def_pos)
}

fn verify_unwind_regions(func: &MirFunction) -> Result<(), MirVerifyError> {
    let block_count = func.blocks.len();
    for (ri, region) in func.unwind_regions.iter().enumerate() {
        if region.handler.index() >= block_count {
            return Err(MirVerifyError::InvalidUnwindBlock {
                region: ri,
                block: region.handler,
                block_count,
            });
        }
        for &bb in &region.try_blocks {
            if bb.index() >= block_count {
                return Err(MirVerifyError::InvalidUnwindBlock {
                    region: ri,
                    block: bb,
                    block_count,
                });
            }
        }
    }
    Ok(())
}

fn check_defined(
    func: &MirFunction,
    block: MirBlockId,
    val: MirVal,
    def_pos: &[Option<(MirBlockId, usize)>],
) -> Result<(MirBlockId, usize, MirTy), MirVerifyError> {
    let Some(&ty) = func.val_types.get(val.index()) else {
        return Err(MirVerifyError::InvalidValId {
            block,
            val,
            val_count: func.val_types.len(),
        });
    };
    let Some((def_bb, pos)) = def_pos[val.index()] else {
        return Err(MirVerifyError::UndefinedValue { block, val });
    };
    Ok((def_bb, pos, ty))
}

fn check_use(
    func: &MirFunction,
    use_bb: MirBlockId,
    use_pos: usize,
    val: MirVal,
    def_pos: &[Option<(MirBlockId, usize)>],
    dom: &Dominators,
) -> Result<MirTy, MirVerifyError> {
    let (def_bb, pos, ty) = check_defined(func, use_bb, val, def_pos)?;
    if def_bb == use_bb {
        if pos >= use_pos {
            return Err(MirVerifyError::DominanceViolation {
                use_block: use_bb,
                def_block: def_bb,
                val,
            });
        }
    } else if dom.is_reachable(use_bb) && !dom.dominates(def_bb, use_bb) {
        return Err(MirVerifyError::DominanceViolation {
            use_block: use_bb,
            def_block: def_bb,
            val,
        });
    }
    Ok(ty)
}

fn expect_ty(
    block: MirBlockId,
    val: MirVal,
    expected: MirTy,
    actual: MirTy,
) -> Result<(), MirVerifyError> {
    if actual == expected {
        Ok(())
    } else {
        Err(MirVerifyError::TypeMismatch {
            block,
            val,
            expected,
            actual,
        })
    }
}

fn check_slot(
    func: &MirFunction,
    block: MirBlockId,
    slot: LocalSlot,
) -> Result<MirTy, MirVerifyError> {
    if let Some(meta) = func.local_slots.get(slot.index()) {
        Ok(meta.speculated_ty)
    } else {
        Err(MirVerifyError::InvalidLocalSlot {
            block,
            slot,
            slot_count: func.local_slots.len(),
        })
    }
}

fn check_deopt(
    func: &MirFunction,
    block: MirBlockId,
    use_pos: usize,
    deopt: DeoptPointId,
    def_pos: &[Option<(MirBlockId, usize)>],
    dom: &Dominators,
) -> Result<(), MirVerifyError> {
    let Some(point) = func.deopt_points.get(deopt.index()) else {
        return Err(MirVerifyError::InvalidDeoptPoint {
            block,
            deopt,
            deopt_count: func.deopt_points.len(),
        });
    };
    for &(_, val) in &point.live_mappings {
        check_use(func, block, use_pos, val, def_pos, dom)?;
    }
    Ok(())
}

fn verify_inst(
    func: &MirFunction,
    bb: MirBlockId,
    use_pos: usize,
    inst: &MirInst,
    def_pos: &[Option<(MirBlockId, usize)>],
    dom: &Dominators,
) -> Result<(), MirVerifyError> {
    let dst_ty = |v: MirVal| func.val_types[v.index()];

    match *inst {
        MirInst::ConstInt { dst, .. } => expect_ty(bb, dst, MirTy::Int64, dst_ty(dst))?,
        MirInst::ConstFloat { dst, .. } => expect_ty(bb, dst, MirTy::Float64, dst_ty(dst))?,
        MirInst::ConstBytes { dst, lit } => {
            if (lit as usize) >= func.literals.len() {
                return Err(MirVerifyError::InvalidLiteral {
                    block: bb,
                    lit,
                    lit_count: func.literals.len(),
                });
            }
            expect_ty(bb, dst, MirTy::Bytes, dst_ty(dst))?;
        }
        MirInst::IAdd { dst, lhs, rhs }
        | MirInst::ISub { dst, lhs, rhs }
        | MirInst::IMul { dst, lhs, rhs }
        | MirInst::IDiv { dst, lhs, rhs } => {
            let lt = check_use(func, bb, use_pos, lhs, def_pos, dom)?;
            let rt = check_use(func, bb, use_pos, rhs, def_pos, dom)?;
            expect_ty(bb, lhs, MirTy::Int64, lt)?;
            expect_ty(bb, rhs, MirTy::Int64, rt)?;
            expect_ty(bb, dst, MirTy::Int64, dst_ty(dst))?;
        }
        MirInst::ICmp { dst, lhs, rhs, .. } => {
            let lt = check_use(func, bb, use_pos, lhs, def_pos, dom)?;
            let rt = check_use(func, bb, use_pos, rhs, def_pos, dom)?;
            expect_ty(bb, lhs, MirTy::Int64, lt)?;
            expect_ty(bb, rhs, MirTy::Int64, rt)?;
            expect_ty(bb, dst, MirTy::Bool, dst_ty(dst))?;
        }
        MirInst::BoolNot { dst, src } => {
            let st = check_use(func, bb, use_pos, src, def_pos, dom)?;
            expect_ty(bb, src, MirTy::Bool, st)?;
            expect_ty(bb, dst, MirTy::Bool, dst_ty(dst))?;
        }
        MirInst::IntToStatus { dst, src } => {
            let st = check_use(func, bb, use_pos, src, def_pos, dom)?;
            expect_ty(bb, src, MirTy::Int64, st)?;
            expect_ty(bb, dst, MirTy::Status, dst_ty(dst))?;
        }
        MirInst::LoadLocalInt { dst, slot } => {
            let slot_ty = check_slot(func, bb, slot)?;
            let dt = dst_ty(dst);
            expect_ty(bb, dst, MirTy::Int64, dt)?;
            expect_ty(bb, dst, slot_ty, dt)?;
        }
        MirInst::StoreLocalInt { slot, val } => {
            let slot_ty = check_slot(func, bb, slot)?;
            let vt = check_use(func, bb, use_pos, val, def_pos, dom)?;
            expect_ty(bb, val, MirTy::Int64, vt)?;
            expect_ty(bb, val, slot_ty, vt)?;
        }
        MirInst::LoadLocalBytes { dst, slot } => {
            let slot_ty = check_slot(func, bb, slot)?;
            let dt = dst_ty(dst);
            expect_ty(bb, dst, MirTy::Bytes, dt)?;
            expect_ty(bb, dst, slot_ty, dt)?;
        }
        MirInst::StoreLocalBytes { slot, val } => {
            let slot_ty = check_slot(func, bb, slot)?;
            let vt = check_use(func, bb, use_pos, val, def_pos, dom)?;
            expect_ty(bb, val, MirTy::Bytes, vt)?;
            expect_ty(bb, val, slot_ty, vt)?;
        }
        MirInst::LoadDynVar { dst, .. } => expect_ty(bb, dst, MirTy::DynVal, dst_ty(dst))?,
        MirInst::StoreDynVar { val, .. } => {
            let vt = check_use(func, bb, use_pos, val, def_pos, dom)?;
            if !matches!(
                vt,
                MirTy::DynVal | MirTy::Int64 | MirTy::Float64 | MirTy::Bytes
            ) {
                return Err(MirVerifyError::TypeMismatch {
                    block: bb,
                    val,
                    expected: MirTy::DynVal,
                    actual: vt,
                });
            }
        }
        MirInst::GuardEpoch {
            expected_epoch_val,
            deopt,
        } => {
            let et = check_use(func, bb, use_pos, expected_epoch_val, def_pos, dom)?;
            expect_ty(bb, expected_epoch_val, MirTy::Int64, et)?;
            check_deopt(func, bb, use_pos, deopt, def_pos, dom)?;
        }
        MirInst::GuardInt {
            val,
            dst_int,
            deopt,
        } => {
            let vt = check_use(func, bb, use_pos, val, def_pos, dom)?;
            expect_ty(bb, val, MirTy::DynVal, vt)?;
            expect_ty(bb, dst_int, MirTy::Int64, dst_ty(dst_int))?;
            check_deopt(func, bb, use_pos, deopt, def_pos, dom)?;
        }
        MirInst::BytesLen { dst, src } => {
            let st = check_use(func, bb, use_pos, src, def_pos, dom)?;
            expect_ty(bb, src, MirTy::Bytes, st)?;
            expect_ty(bb, dst, MirTy::Int64, dst_ty(dst))?;
        }
        MirInst::BytesEq { dst, lhs, rhs } => {
            let lt = check_use(func, bb, use_pos, lhs, def_pos, dom)?;
            let rt = check_use(func, bb, use_pos, rhs, def_pos, dom)?;
            expect_ty(bb, lhs, MirTy::Bytes, lt)?;
            expect_ty(bb, rhs, MirTy::Bytes, rt)?;
            expect_ty(bb, dst, MirTy::Bool, dst_ty(dst))?;
        }
        MirInst::PatternMatch { dst, src, pat } => {
            if (pat as usize) >= func.patterns.len() {
                return Err(MirVerifyError::InvalidPattern {
                    block: bb,
                    pat,
                    pat_count: func.patterns.len(),
                });
            }
            let st = check_use(func, bb, use_pos, src, def_pos, dom)?;
            expect_ty(bb, src, MirTy::Bytes, st)?;
            expect_ty(bb, dst, MirTy::Bool, dst_ty(dst))?;
        }
        MirInst::BytesCopy { dst, src, slot } => {
            let slot_ty = check_slot(func, bb, slot)?;
            let st = check_use(func, bb, use_pos, src, def_pos, dom)?;
            expect_ty(bb, src, MirTy::Bytes, st)?;
            let dt = dst_ty(dst);
            expect_ty(bb, dst, MirTy::Bytes, dt)?;
            expect_ty(bb, dst, slot_ty, dt)?;
        }
        MirInst::ArrayGet { dst, index, .. } => {
            let it = check_use(func, bb, use_pos, index, def_pos, dom)?;
            expect_ty(bb, index, MirTy::Int64, it)?;
            expect_ty(bb, dst, MirTy::Bytes, dst_ty(dst))?;
        }
        MirInst::TrimFast { dst, src, pat, .. } => {
            if (pat as usize) >= func.patterns.len() {
                return Err(MirVerifyError::InvalidPattern {
                    block: bb,
                    pat,
                    pat_count: func.patterns.len(),
                });
            }
            let st = check_use(func, bb, use_pos, src, def_pos, dom)?;
            expect_ty(bb, src, MirTy::Bytes, st)?;
            expect_ty(bb, dst, MirTy::Bytes, dst_ty(dst))?;
        }
        MirInst::ReplaceFast {
            dst, src, pat, rep, ..
        } => {
            if (pat as usize) >= func.patterns.len() {
                return Err(MirVerifyError::InvalidPattern {
                    block: bb,
                    pat,
                    pat_count: func.patterns.len(),
                });
            }
            let st = check_use(func, bb, use_pos, src, def_pos, dom)?;
            let rt = check_use(func, bb, use_pos, rep, def_pos, dom)?;
            expect_ty(bb, src, MirTy::Bytes, st)?;
            expect_ty(bb, rep, MirTy::Bytes, rt)?;
            expect_ty(bb, dst, MirTy::Bytes, dst_ty(dst))?;
        }
        MirInst::AssocGet { dst, key, .. } => {
            let kt = check_use(func, bb, use_pos, key, def_pos, dom)?;
            expect_ty(bb, key, MirTy::Bytes, kt)?;
            expect_ty(bb, dst, MirTy::Bytes, dst_ty(dst))?;
        }
        MirInst::AssocSet { key, val, .. } => {
            let kt = check_use(func, bb, use_pos, key, def_pos, dom)?;
            let vt = check_use(func, bb, use_pos, val, def_pos, dom)?;
            expect_ty(bb, key, MirTy::Bytes, kt)?;
            expect_ty(bb, val, MirTy::Bytes, vt)?;
        }
        MirInst::AssocExists { dst, key, .. } => {
            let kt = check_use(func, bb, use_pos, key, def_pos, dom)?;
            expect_ty(bb, key, MirTy::Bytes, kt)?;
            expect_ty(bb, dst, MirTy::Bool, dst_ty(dst))?;
        }
        MirInst::ParamExpandGeneral { dst, .. } => {
            expect_ty(bb, dst, MirTy::DynVal, dst_ty(dst))?;
        }
        MirInst::WordBuild { dst, .. } => {
            let dt = dst_ty(dst);
            if !matches!(dt, MirTy::Fields | MirTy::Bytes) {
                return Err(MirVerifyError::TypeMismatch {
                    block: bb,
                    val: dst,
                    expected: MirTy::Fields,
                    actual: dt,
                });
            }
        }
        MirInst::ExecBuiltinFast { dst, argv, .. } | MirInst::CallShellFunc { dst, argv, .. } => {
            let at = check_use(func, bb, use_pos, argv, def_pos, dom)?;
            expect_ty(bb, argv, MirTy::Fields, at)?;
            expect_ty(bb, dst, MirTy::Status, dst_ty(dst))?;
        }
        MirInst::ExecSimple {
            dst,
            assigns,
            argv,
            redirs,
        } => {
            if let Some(a) = assigns {
                let at = check_use(func, bb, use_pos, a, def_pos, dom)?;
                if !matches!(at, MirTy::Fields | MirTy::DynVal) {
                    return Err(MirVerifyError::TypeMismatch {
                        block: bb,
                        val: a,
                        expected: MirTy::Fields,
                        actual: at,
                    });
                }
            }
            let at = check_use(func, bb, use_pos, argv, def_pos, dom)?;
            expect_ty(bb, argv, MirTy::Fields, at)?;
            if let Some(r) = redirs {
                let rt = check_use(func, bb, use_pos, r, def_pos, dom)?;
                expect_ty(bb, r, MirTy::RedirPlan, rt)?;
            }
            expect_ty(bb, dst, MirTy::Status, dst_ty(dst))?;
        }
        MirInst::ExecPipeline { dst, .. } => expect_ty(bb, dst, MirTy::Status, dst_ty(dst))?,
        MirInst::ExecSubshell {
            dst, sub, redirs, ..
        } => {
            if (sub as usize) >= func.sub_funcs.len() {
                return Err(MirVerifyError::InvalidSubFunc {
                    block: bb,
                    sub,
                    sub_count: func.sub_funcs.len(),
                });
            }
            if let Some(r) = redirs {
                let rt = check_use(func, bb, use_pos, r, def_pos, dom)?;
                expect_ty(bb, r, MirTy::RedirPlan, rt)?;
            }
            expect_ty(bb, dst, MirTy::Status, dst_ty(dst))?;
        }
        MirInst::Safepoint { deopt } | MirInst::LoopBackedgeTick { deopt, .. } => {
            check_deopt(func, bb, use_pos, deopt, def_pos, dom)?;
        }
    }
    Ok(())
}

fn verify_edge(
    func: &MirFunction,
    from: MirBlockId,
    target: MirBlockId,
    args: &[MirVal],
    def_pos: &[Option<(MirBlockId, usize)>],
    dom: &Dominators,
) -> Result<(), MirVerifyError> {
    let Some(target_block) = func.blocks.get(target.index()) else {
        return Err(MirVerifyError::InvalidBlockId {
            from,
            target,
            block_count: func.blocks.len(),
        });
    };
    if args.len() != target_block.params.len() {
        return Err(MirVerifyError::BranchArgCountMismatch {
            from,
            target,
            expected: target_block.params.len(),
            actual: args.len(),
        });
    }
    for (idx, (&arg, &(_, expected_ty))) in args.iter().zip(target_block.params.iter()).enumerate()
    {
        let actual_ty = check_use(func, from, usize::MAX, arg, def_pos, dom)?;
        if actual_ty != expected_ty {
            return Err(MirVerifyError::BranchArgTypeMismatch {
                from,
                target,
                arg_index: idx,
                expected: expected_ty,
                actual: actual_ty,
            });
        }
    }
    Ok(())
}

fn verify_term(
    func: &MirFunction,
    bb: MirBlockId,
    term: &MirTerm,
    def_pos: &[Option<(MirBlockId, usize)>],
    dom: &Dominators,
) -> Result<(), MirVerifyError> {
    match term {
        MirTerm::Jump { target, args } => verify_edge(func, bb, *target, args, def_pos, dom),
        MirTerm::Branch {
            cond,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } => {
            let ct = check_use(func, bb, usize::MAX, *cond, def_pos, dom)?;
            expect_ty(bb, *cond, MirTy::Bool, ct)?;
            verify_edge(func, bb, *then_bb, then_args, def_pos, dom)?;
            verify_edge(func, bb, *else_bb, else_args, def_pos, dom)
        }
        MirTerm::SwitchBytes {
            scrutinee,
            table,
            default_bb,
        } => {
            let st = check_use(func, bb, usize::MAX, *scrutinee, def_pos, dom)?;
            expect_ty(bb, *scrutinee, MirTy::Bytes, st)?;
            let Some(tbl) = func.switch_tables.get(*table as usize) else {
                return Err(MirVerifyError::InvalidSwitchTable {
                    block: bb,
                    table: *table,
                    table_count: func.switch_tables.len(),
                });
            };
            verify_edge(func, bb, *default_bb, &[], def_pos, dom)?;
            for &(_, arm_bb) in &tbl.arms {
                verify_edge(func, bb, arm_bb, &[], def_pos, dom)?;
            }
            Ok(())
        }
        MirTerm::Return { status } => {
            let st = check_use(func, bb, usize::MAX, *status, def_pos, dom)?;
            expect_ty(bb, *status, MirTy::Status, st)
        }
    }
}
