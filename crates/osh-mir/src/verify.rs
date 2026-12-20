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
    let mut referenced_deopts = vec![false; func.deopt_points.len()];
    let mut ctx = VerifyCtx {
        func,
        def_pos: &def_pos,
        dom: &dom,
        referenced_deopts: &mut referenced_deopts,
    };

    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = MirBlockId(bi as u32);
        for (ii, (inst, _)) in block.insts.iter().enumerate() {
            ctx.verify_inst(bb, ii + 1, inst)?;
        }
        ctx.verify_term(bb, &block.term)?;
    }

    for (di, deopt) in func.deopt_points.iter().enumerate() {
        if ctx.referenced_deopts[di] {
            continue;
        }
        for &(_, val) in &deopt.live_mappings {
            ctx.check_defined(MirBlockId(0), val)?;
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
            if def_pos[val.index()].replace((bb, 0)).is_some() {
                return Err(MirVerifyError::DuplicateDefinition { block: bb, val });
            }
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
                if def_pos[dst.index()].replace((bb, ii + 1)).is_some() {
                    return Err(MirVerifyError::DuplicateDefinition {
                        block: bb,
                        val: dst,
                    });
                }
            }
        }
    }
    Ok(def_pos)
}

fn verify_unwind_regions(func: &MirFunction) -> Result<(), MirVerifyError> {
    let block_count = func.blocks.len();
    for (ri, region) in func.unwind_regions.iter().enumerate() {
        for bb in std::iter::once(region.handler).chain(region.try_blocks.iter().copied()) {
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

struct VerifyCtx<'a> {
    func: &'a MirFunction,
    def_pos: &'a [Option<(MirBlockId, usize)>],
    dom: &'a Dominators,
    referenced_deopts: &'a mut [bool],
}

impl VerifyCtx<'_> {
    fn check_defined(
        &self,
        block: MirBlockId,
        val: MirVal,
    ) -> Result<(MirBlockId, usize, MirTy), MirVerifyError> {
        let Some(&ty) = self.func.val_types.get(val.index()) else {
            return Err(MirVerifyError::InvalidValId {
                block,
                val,
                val_count: self.func.val_types.len(),
            });
        };
        let Some((def_bb, pos)) = self.def_pos[val.index()] else {
            return Err(MirVerifyError::UndefinedValue { block, val });
        };
        Ok((def_bb, pos, ty))
    }

    fn dominates_use(
        &self,
        def_bb: MirBlockId,
        def_pos: usize,
        use_bb: MirBlockId,
        use_pos: usize,
    ) -> bool {
        if def_bb == use_bb {
            def_pos < use_pos
        } else {
            !self.dom.is_reachable(use_bb) || self.dom.dominates(def_bb, use_bb)
        }
    }

    fn check_use(
        &self,
        use_bb: MirBlockId,
        use_pos: usize,
        val: MirVal,
    ) -> Result<MirTy, MirVerifyError> {
        let (def_bb, pos, ty) = self.check_defined(use_bb, val)?;
        if !self.dominates_use(def_bb, pos, use_bb, use_pos) {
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

    fn use_ty(
        &self,
        bb: MirBlockId,
        use_pos: usize,
        val: MirVal,
        expected: MirTy,
    ) -> Result<(), MirVerifyError> {
        let actual = self.check_use(bb, use_pos, val)?;
        Self::expect_ty(bb, val, expected, actual)
    }

    fn def_ty(&self, bb: MirBlockId, dst: MirVal, expected: MirTy) -> Result<(), MirVerifyError> {
        Self::expect_ty(bb, dst, expected, self.func.val_types[dst.index()])
    }

    fn check_slot(&self, block: MirBlockId, slot: LocalSlot) -> Result<MirTy, MirVerifyError> {
        self.func
            .local_slots
            .get(slot.index())
            .map(|m| m.speculated_ty)
            .ok_or(MirVerifyError::InvalidLocalSlot {
                block,
                slot,
                slot_count: self.func.local_slots.len(),
            })
    }

    fn check_pat(&self, block: MirBlockId, pat: u32) -> Result<(), MirVerifyError> {
        if (pat as usize) >= self.func.patterns.len() {
            return Err(MirVerifyError::InvalidPattern {
                block,
                pat,
                pat_count: self.func.patterns.len(),
            });
        }
        Ok(())
    }

    fn check_deopt(
        &mut self,
        block: MirBlockId,
        use_pos: usize,
        deopt: DeoptPointId,
    ) -> Result<(), MirVerifyError> {
        let Some(point) = self.func.deopt_points.get(deopt.index()) else {
            return Err(MirVerifyError::InvalidDeoptPoint {
                block,
                deopt,
                deopt_count: self.func.deopt_points.len(),
            });
        };
        self.referenced_deopts[deopt.index()] = true;
        for &(_, val) in &point.live_mappings {
            let (def_bb, def_pos, _) = self.check_defined(block, val)?;
            if !self.dominates_use(def_bb, def_pos, block, use_pos) {
                return Err(MirVerifyError::DeoptDominanceViolation {
                    block,
                    deopt,
                    def_block: def_bb,
                    val,
                });
            }
        }
        Ok(())
    }

    fn verify_inst(
        &mut self,
        bb: MirBlockId,
        pos: usize,
        inst: &MirInst,
    ) -> Result<(), MirVerifyError> {
        match *inst {
            MirInst::ConstInt { dst, .. } => self.def_ty(bb, dst, MirTy::Int64)?,
            MirInst::ConstFloat { dst, .. } => self.def_ty(bb, dst, MirTy::Float64)?,
            MirInst::ConstBytes { dst, lit } => {
                if (lit as usize) >= self.func.literals.len() {
                    return Err(MirVerifyError::InvalidLiteral {
                        block: bb,
                        lit,
                        lit_count: self.func.literals.len(),
                    });
                }
                self.def_ty(bb, dst, MirTy::Bytes)?;
            }
            MirInst::IAdd { dst, lhs, rhs }
            | MirInst::ISub { dst, lhs, rhs }
            | MirInst::IMul { dst, lhs, rhs }
            | MirInst::IBitAnd { dst, lhs, rhs }
            | MirInst::IBitOr { dst, lhs, rhs }
            | MirInst::IBitXor { dst, lhs, rhs }
            | MirInst::IShl { dst, lhs, rhs }
            | MirInst::IShr { dst, lhs, rhs }
            | MirInst::IDiv { dst, lhs, rhs } => {
                self.use_ty(bb, pos, lhs, MirTy::Int64)?;
                self.use_ty(bb, pos, rhs, MirTy::Int64)?;
                self.def_ty(bb, dst, MirTy::Int64)?;
            }
            MirInst::ICmp { dst, lhs, rhs, .. } => {
                self.use_ty(bb, pos, lhs, MirTy::Int64)?;
                self.use_ty(bb, pos, rhs, MirTy::Int64)?;
                self.def_ty(bb, dst, MirTy::Bool)?;
            }
            MirInst::BoolNot { dst, src } => {
                self.use_ty(bb, pos, src, MirTy::Bool)?;
                self.def_ty(bb, dst, MirTy::Bool)?;
            }
            MirInst::IntToStatus { dst, src } => {
                self.use_ty(bb, pos, src, MirTy::Int64)?;
                self.def_ty(bb, dst, MirTy::Status)?;
            }
            MirInst::LoadLocalInt { dst, slot } | MirInst::LoadLocalBytes { dst, slot } => {
                let req = if matches!(inst, MirInst::LoadLocalInt { .. }) {
                    MirTy::Int64
                } else {
                    MirTy::Bytes
                };
                let slot_ty = self.check_slot(bb, slot)?;
                self.def_ty(bb, dst, req)?;
                self.def_ty(bb, dst, slot_ty)?;
            }
            MirInst::StoreLocalInt { slot, val } | MirInst::StoreLocalBytes { slot, val } => {
                let req = if matches!(inst, MirInst::StoreLocalInt { .. }) {
                    MirTy::Int64
                } else {
                    MirTy::Bytes
                };
                let slot_ty = self.check_slot(bb, slot)?;
                let vt = self.check_use(bb, pos, val)?;
                Self::expect_ty(bb, val, req, vt)?;
                Self::expect_ty(bb, val, slot_ty, vt)?;
            }
            MirInst::LoadDynVar { dst, .. } | MirInst::ParamExpandGeneral { dst, .. } => {
                self.def_ty(bb, dst, MirTy::DynVal)?;
            }
            MirInst::StoreDynVar { val, .. } => {
                let vt = self.check_use(bb, pos, val)?;
                if !matches!(
                    vt,
                    MirTy::DynVal | MirTy::Int64 | MirTy::Float64 | MirTy::Bytes
                ) {
                    return Self::expect_ty(bb, val, MirTy::DynVal, vt);
                }
            }
            MirInst::GuardEpoch {
                expected_epoch_val,
                deopt,
            } => {
                self.use_ty(bb, pos, expected_epoch_val, MirTy::Int64)?;
                self.check_deopt(bb, pos, deopt)?;
            }
            MirInst::GuardInt {
                val,
                dst_int,
                deopt,
            } => {
                self.use_ty(bb, pos, val, MirTy::DynVal)?;
                self.def_ty(bb, dst_int, MirTy::Int64)?;
                self.check_deopt(bb, pos, deopt)?;
            }
            MirInst::BytesLen { dst, src } => {
                self.use_ty(bb, pos, src, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Int64)?;
            }
            MirInst::BytesEq { dst, lhs, rhs } => {
                self.use_ty(bb, pos, lhs, MirTy::Bytes)?;
                self.use_ty(bb, pos, rhs, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bool)?;
            }
            MirInst::PatternMatch { dst, src, pat } => {
                self.check_pat(bb, pat)?;
                self.use_ty(bb, pos, src, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bool)?;
            }
            MirInst::BytesCopy { dst, src, slot } => {
                let slot_ty = self.check_slot(bb, slot)?;
                self.use_ty(bb, pos, src, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bytes)?;
                self.def_ty(bb, dst, slot_ty)?;
            }
            MirInst::ArrayGet { dst, index, .. } => {
                self.use_ty(bb, pos, index, MirTy::Int64)?;
                self.def_ty(bb, dst, MirTy::Bytes)?;
            }
            MirInst::ArrayGetInt { dst, index, .. } => {
                self.use_ty(bb, pos, index, MirTy::Int64)?;
                self.def_ty(bb, dst, MirTy::Int64)?;
            }
            MirInst::ArraySet { index, val, .. } => {
                self.use_ty(bb, pos, index, MirTy::Int64)?;
                self.use_ty(bb, pos, val, MirTy::Bytes)?;
            }
            MirInst::ArrayCommit => {}
            MirInst::TrimFast { dst, src, pat, .. } => {
                self.check_pat(bb, pat)?;
                self.use_ty(bb, pos, src, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bytes)?;
            }
            MirInst::ReplaceFast {
                dst, src, pat, rep, ..
            } => {
                self.check_pat(bb, pat)?;
                self.use_ty(bb, pos, src, MirTy::Bytes)?;
                self.use_ty(bb, pos, rep, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bytes)?;
            }
            MirInst::AssocGet { dst, key, .. } => {
                self.use_ty(bb, pos, key, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bytes)?;
            }
            MirInst::AssocSet { key, val, .. } => {
                self.use_ty(bb, pos, key, MirTy::Bytes)?;
                self.use_ty(bb, pos, val, MirTy::Bytes)?;
            }
            MirInst::AssocExists { dst, key, .. } => {
                self.use_ty(bb, pos, key, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bool)?;
            }
            MirInst::IntToBytes { dst, src } => {
                self.use_ty(bb, pos, src, MirTy::Int64)?;
                self.def_ty(bb, dst, MirTy::Bytes)?;
            }
            MirInst::BytesConcat { dst, lhs, rhs } => {
                self.use_ty(bb, pos, lhs, MirTy::Bytes)?;
                self.use_ty(bb, pos, rhs, MirTy::Bytes)?;
                self.def_ty(bb, dst, MirTy::Bytes)?;
            }
            MirInst::WordBuild { dst, .. } => {
                let dt = self.func.val_types[dst.index()];
                if !matches!(dt, MirTy::Fields | MirTy::Bytes) {
                    return Self::expect_ty(bb, dst, MirTy::Fields, dt);
                }
            }
            MirInst::ExecBuiltinFast { dst, argv, .. }
            | MirInst::CallShellFunc { dst, argv, .. } => {
                self.use_ty(bb, pos, argv, MirTy::Fields)?;
                self.def_ty(bb, dst, MirTy::Status)?;
            }
            MirInst::ExecSimple {
                dst,
                assigns,
                argv,
                redirs,
            } => {
                if let Some(a) = assigns {
                    let at = self.check_use(bb, pos, a)?;
                    if !matches!(at, MirTy::Fields | MirTy::DynVal) {
                        return Self::expect_ty(bb, a, MirTy::Fields, at);
                    }
                }
                self.use_ty(bb, pos, argv, MirTy::Fields)?;
                if let Some(r) = redirs {
                    self.use_ty(bb, pos, r, MirTy::RedirPlan)?;
                }
                self.def_ty(bb, dst, MirTy::Status)?;
            }
            MirInst::ExecPipeline { dst, .. } => self.def_ty(bb, dst, MirTy::Status)?,
            MirInst::ExecSubshell {
                dst, sub, redirs, ..
            } => {
                if (sub as usize) >= self.func.sub_funcs.len() {
                    return Err(MirVerifyError::InvalidSubFunc {
                        block: bb,
                        sub,
                        sub_count: self.func.sub_funcs.len(),
                    });
                }
                if let Some(r) = redirs {
                    self.use_ty(bb, pos, r, MirTy::RedirPlan)?;
                }
                self.def_ty(bb, dst, MirTy::Status)?;
            }
            MirInst::Safepoint { deopt } | MirInst::LoopBackedgeTick { deopt, .. } => {
                self.check_deopt(bb, pos, deopt)?;
            }
        }
        Ok(())
    }

    fn verify_edge(
        &self,
        from: MirBlockId,
        target: MirBlockId,
        args: &[MirVal],
    ) -> Result<(), MirVerifyError> {
        let Some(target_block) = self.func.blocks.get(target.index()) else {
            return Err(MirVerifyError::InvalidBlockId {
                from,
                target,
                block_count: self.func.blocks.len(),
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
        for (idx, (&arg, &(_, expected))) in args.iter().zip(target_block.params.iter()).enumerate()
        {
            let actual = self.check_use(from, usize::MAX, arg)?;
            if actual != expected {
                return Err(MirVerifyError::BranchArgTypeMismatch {
                    from,
                    target,
                    arg_index: idx,
                    expected,
                    actual,
                });
            }
        }
        Ok(())
    }

    fn verify_term(&self, bb: MirBlockId, term: &MirTerm) -> Result<(), MirVerifyError> {
        match term {
            MirTerm::Jump { target, args } => self.verify_edge(bb, *target, args),
            MirTerm::Branch {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                self.use_ty(bb, usize::MAX, *cond, MirTy::Bool)?;
                self.verify_edge(bb, *then_bb, then_args)?;
                self.verify_edge(bb, *else_bb, else_args)
            }
            MirTerm::SwitchBytes {
                scrutinee,
                table,
                default_bb,
            } => {
                self.use_ty(bb, usize::MAX, *scrutinee, MirTy::Bytes)?;
                let Some(tbl) = self.func.switch_tables.get(*table as usize) else {
                    return Err(MirVerifyError::InvalidSwitchTable {
                        block: bb,
                        table: *table,
                        table_count: self.func.switch_tables.len(),
                    });
                };
                self.verify_edge(bb, *default_bb, &[])?;
                for &(_, arm_bb) in &tbl.arms {
                    self.verify_edge(bb, arm_bb, &[])?;
                }
                Ok(())
            }
            MirTerm::Return { status } => self.use_ty(bb, usize::MAX, *status, MirTy::Status),
        }
    }
}
