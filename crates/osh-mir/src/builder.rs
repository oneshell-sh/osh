use osh_core::{DialectId, SmallBytes, Span, Symbol};
use osh_hir::TrimSide;
use smallvec::SmallVec;

use crate::ir::{MirBlock, MirFunction, MirInst, MirTerm};
use crate::types::{
    BuiltinId, CmpOp, CompiledPattern, DeoptPoint, DeoptPointId, EffectSummary, LocalSlot,
    LocalSlotMeta, MirBlockId, MirTy, MirUnwindRegion, MirVal, SwitchTable,
};
use crate::verify::{MirVerifyError, verify_mir};

#[derive(Clone, Debug)]
struct PendingBlock {
    params: SmallVec<[(MirVal, MirTy); 4]>,
    insts: Vec<(MirInst, Span)>,
    term: Option<MirTerm>,
    is_loop_header: bool,
}

/// Ergonomic SSA builder for constructing [`MirFunction`] instances.
///
/// Allocates typed [`MirVal`] handles automatically and ensures every basic block
/// has an explicit terminator when finalized via [`Self::build_verified`].
#[derive(Clone, Debug)]
pub struct MirBuilder {
    name: Option<Symbol>,
    dialect: DialectId,
    effects: EffectSummary,
    local_slots: Vec<LocalSlotMeta>,
    blocks: Vec<PendingBlock>,
    val_types: Vec<MirTy>,
    deopt_points: Vec<DeoptPoint>,
    unwind_regions: Vec<MirUnwindRegion>,
    patterns: Vec<CompiledPattern>,
    literals: Vec<SmallBytes>,
    switch_tables: Vec<SwitchTable>,
    sub_funcs: Vec<MirFunction>,
    current: Option<MirBlockId>,
}

impl MirBuilder {
    /// Creates a new empty function builder.
    #[must_use]
    pub fn new(name: Option<Symbol>, dialect: DialectId) -> Self {
        Self {
            name,
            dialect,
            effects: EffectSummary::default(),
            local_slots: Vec::new(),
            blocks: Vec::new(),
            val_types: Vec::new(),
            deopt_points: Vec::new(),
            unwind_regions: Vec::new(),
            patterns: Vec::new(),
            literals: Vec::new(),
            switch_tables: Vec::new(),
            sub_funcs: Vec::new(),
            current: None,
        }
    }

    /// Sets the effect summary for the function being constructed.
    pub fn set_effects(&mut self, effects: EffectSummary) -> &mut Self {
        self.effects = effects;
        self
    }

    /// Declares a statically promoted local variable slot.
    pub fn add_local(&mut self, meta: LocalSlotMeta) -> LocalSlot {
        let id = u16::try_from(self.local_slots.len())
            .expect("MirFunction exceeded u16::MAX local slots");
        self.local_slots.push(meta);
        LocalSlot(id)
    }

    /// Adds a constant byte string literal and returns its table index.
    pub fn add_literal(&mut self, bytes: impl Into<SmallBytes>) -> u32 {
        let id =
            u32::try_from(self.literals.len()).expect("MirFunction exceeded u32::MAX literals");
        self.literals.push(bytes.into());
        id
    }

    /// Adds a pre-compiled pattern and returns its table index.
    pub fn add_pattern(&mut self, pattern: CompiledPattern) -> u32 {
        let id =
            u32::try_from(self.patterns.len()).expect("MirFunction exceeded u32::MAX patterns");
        self.patterns.push(pattern);
        id
    }

    /// Adds a deoptimization metadata point and returns its [`DeoptPointId`].
    pub fn add_deopt_point(&mut self, point: DeoptPoint) -> DeoptPointId {
        let id = u32::try_from(self.deopt_points.len())
            .expect("MirFunction exceeded u32::MAX deopt points");
        self.deopt_points.push(point);
        DeoptPointId(id)
    }

    /// Adds a literal dispatch table for [`MirTerm::SwitchBytes`].
    pub fn add_switch_table(&mut self, table: SwitchTable) -> u32 {
        let id = u32::try_from(self.switch_tables.len())
            .expect("MirFunction exceeded u32::MAX switch tables");
        self.switch_tables.push(table);
        id
    }

    /// Registers an unwind/cleanup region.
    pub fn add_unwind_region(&mut self, region: MirUnwindRegion) {
        self.unwind_regions.push(region);
    }

    /// Adds a nested subshell/child [`MirFunction`] and returns its index.
    pub fn add_sub_func(&mut self, func: MirFunction) -> u32 {
        let id = u32::try_from(self.sub_funcs.len())
            .expect("MirFunction exceeded u32::MAX sub-functions");
        self.sub_funcs.push(func);
        id
    }

    /// Creates a new basic block and returns its [`MirBlockId`].
    pub fn create_block(&mut self) -> MirBlockId {
        self.create_block_inner(false)
    }

    /// Creates a new basic block marked as a loop header (OSR/safepoint target).
    pub fn create_loop_header(&mut self) -> MirBlockId {
        self.create_block_inner(true)
    }

    fn create_block_inner(&mut self, is_loop_header: bool) -> MirBlockId {
        let id = u32::try_from(self.blocks.len()).expect("MirFunction exceeded u32::MAX blocks");
        self.blocks.push(PendingBlock {
            params: SmallVec::new(),
            insts: Vec::new(),
            term: None,
            is_loop_header,
        });
        MirBlockId(id)
    }

    /// Appends a typed SSA parameter to `block` and returns its [`MirVal`].
    pub fn add_block_param(&mut self, block: MirBlockId, ty: MirTy) -> MirVal {
        let val = self.alloc_val(ty);
        self.blocks[block.index()].params.push((val, ty));
        val
    }

    /// Selects `block` as the insertion point for subsequent instructions and terminators.
    pub fn switch_to_block(&mut self, block: MirBlockId) {
        assert!(
            block.index() < self.blocks.len(),
            "cannot switch to out-of-bounds block {block}"
        );
        self.current = Some(block);
    }

    /// Returns the currently active insertion block, if any.
    #[must_use]
    pub fn current_block(&self) -> Option<MirBlockId> {
        self.current
    }

    fn alloc_val(&mut self, ty: MirTy) -> MirVal {
        let id = u32::try_from(self.val_types.len()).expect("MirFunction exceeded u32::MAX values");
        self.val_types.push(ty);
        MirVal(id)
    }

    fn emit(&mut self, inst: MirInst, span: Span) {
        let bb = self
            .current
            .expect("MirBuilder::switch_to_block must be called before emitting instructions");
        self.blocks[bb.index()].insts.push((inst, span));
    }

    pub fn const_int(&mut self, val: i64, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Int64);
        self.emit(MirInst::ConstInt { dst, val }, span);
        dst
    }

    pub fn const_float(&mut self, val: f64, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Float64);
        self.emit(MirInst::ConstFloat { dst, val }, span);
        dst
    }

    pub fn const_bytes(&mut self, lit: u32, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bytes);
        self.emit(MirInst::ConstBytes { dst, lit }, span);
        dst
    }

    pub fn iadd(&mut self, lhs: MirVal, rhs: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Int64);
        self.emit(MirInst::IAdd { dst, lhs, rhs }, span);
        dst
    }

    pub fn isub(&mut self, lhs: MirVal, rhs: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Int64);
        self.emit(MirInst::ISub { dst, lhs, rhs }, span);
        dst
    }

    pub fn imul(&mut self, lhs: MirVal, rhs: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Int64);
        self.emit(MirInst::IMul { dst, lhs, rhs }, span);
        dst
    }

    pub fn idiv(&mut self, lhs: MirVal, rhs: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Int64);
        self.emit(MirInst::IDiv { dst, lhs, rhs }, span);
        dst
    }

    pub fn icmp(&mut self, op: CmpOp, lhs: MirVal, rhs: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bool);
        self.emit(MirInst::ICmp { dst, op, lhs, rhs }, span);
        dst
    }

    pub fn bool_not(&mut self, src: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bool);
        self.emit(MirInst::BoolNot { dst, src }, span);
        dst
    }

    pub fn int_to_status(&mut self, src: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Status);
        self.emit(MirInst::IntToStatus { dst, src }, span);
        dst
    }

    pub fn load_local_int(&mut self, slot: LocalSlot, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Int64);
        self.emit(MirInst::LoadLocalInt { dst, slot }, span);
        dst
    }

    pub fn store_local_int(&mut self, slot: LocalSlot, val: MirVal, span: Span) {
        self.emit(MirInst::StoreLocalInt { slot, val }, span);
    }

    pub fn load_local_bytes(&mut self, slot: LocalSlot, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bytes);
        self.emit(MirInst::LoadLocalBytes { dst, slot }, span);
        dst
    }

    pub fn store_local_bytes(&mut self, slot: LocalSlot, val: MirVal, span: Span) {
        self.emit(MirInst::StoreLocalBytes { slot, val }, span);
    }

    pub fn load_dyn_var(&mut self, name: Symbol, cache_slot: u16, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::DynVal);
        self.emit(
            MirInst::LoadDynVar {
                dst,
                name,
                cache_slot,
            },
            span,
        );
        dst
    }

    pub fn store_dyn_var(&mut self, name: Symbol, val: MirVal, cache_slot: u16, span: Span) {
        self.emit(
            MirInst::StoreDynVar {
                name,
                val,
                cache_slot,
            },
            span,
        );
    }

    pub fn guard_epoch(&mut self, expected_epoch_val: MirVal, deopt: DeoptPointId, span: Span) {
        self.emit(
            MirInst::GuardEpoch {
                expected_epoch_val,
                deopt,
            },
            span,
        );
    }

    pub fn guard_int(&mut self, val: MirVal, deopt: DeoptPointId, span: Span) -> MirVal {
        let dst_int = self.alloc_val(MirTy::Int64);
        self.emit(
            MirInst::GuardInt {
                val,
                dst_int,
                deopt,
            },
            span,
        );
        dst_int
    }

    pub fn bytes_len(&mut self, src: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Int64);
        self.emit(MirInst::BytesLen { dst, src }, span);
        dst
    }

    pub fn bytes_eq(&mut self, lhs: MirVal, rhs: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bool);
        self.emit(MirInst::BytesEq { dst, lhs, rhs }, span);
        dst
    }

    pub fn pattern_match(&mut self, src: MirVal, pat: u32, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bool);
        self.emit(MirInst::PatternMatch { dst, src, pat }, span);
        dst
    }

    pub fn bytes_copy(&mut self, src: MirVal, slot: LocalSlot, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bytes);
        self.emit(MirInst::BytesCopy { dst, src, slot }, span);
        dst
    }

    pub fn array_get(
        &mut self,
        arr_slot: u16,
        index: MirVal,
        one_based: bool,
        span: Span,
    ) -> MirVal {
        let dst = self.alloc_val(MirTy::Bytes);
        self.emit(
            MirInst::ArrayGet {
                dst,
                arr_slot,
                index,
                one_based,
            },
            span,
        );
        dst
    }

    pub fn trim_fast(
        &mut self,
        src: MirVal,
        pat: u32,
        side: TrimSide,
        longest: bool,
        span: Span,
    ) -> MirVal {
        let dst = self.alloc_val(MirTy::Bytes);
        self.emit(
            MirInst::TrimFast {
                dst,
                src,
                pat,
                side,
                longest,
            },
            span,
        );
        dst
    }

    pub fn replace_fast(
        &mut self,
        src: MirVal,
        pat: u32,
        rep: MirVal,
        all: bool,
        span: Span,
    ) -> MirVal {
        let dst = self.alloc_val(MirTy::Bytes);
        self.emit(
            MirInst::ReplaceFast {
                dst,
                src,
                pat,
                rep,
                all,
            },
            span,
        );
        dst
    }

    pub fn assoc_get(&mut self, var: Symbol, key: MirVal, cache_slot: u16, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Bytes);
        self.emit(
            MirInst::AssocGet {
                dst,
                var,
                key,
                cache_slot,
            },
            span,
        );
        dst
    }

    pub fn assoc_set(
        &mut self,
        var: Symbol,
        key: MirVal,
        val: MirVal,
        cache_slot: u16,
        span: Span,
    ) {
        self.emit(
            MirInst::AssocSet {
                var,
                key,
                val,
                cache_slot,
            },
            span,
        );
    }

    pub fn assoc_exists(
        &mut self,
        var: Symbol,
        key: MirVal,
        cache_slot: u16,
        span: Span,
    ) -> MirVal {
        let dst = self.alloc_val(MirTy::Bool);
        self.emit(
            MirInst::AssocExists {
                dst,
                var,
                key,
                cache_slot,
            },
            span,
        );
        dst
    }

    pub fn param_expand_general(&mut self, spec: u32, quoted: bool, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::DynVal);
        self.emit(MirInst::ParamExpandGeneral { dst, spec, quoted }, span);
        dst
    }

    pub fn word_build(&mut self, plan: u32, ty: MirTy, span: Span) -> MirVal {
        let dst = self.alloc_val(ty);
        self.emit(MirInst::WordBuild { dst, plan }, span);
        dst
    }

    pub fn exec_builtin_fast(&mut self, builtin: BuiltinId, argv: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Status);
        self.emit(MirInst::ExecBuiltinFast { dst, builtin, argv }, span);
        dst
    }

    pub fn exec_simple(
        &mut self,
        assigns: Option<MirVal>,
        argv: MirVal,
        redirs: Option<MirVal>,
        span: Span,
    ) -> MirVal {
        let dst = self.alloc_val(MirTy::Status);
        self.emit(
            MirInst::ExecSimple {
                dst,
                assigns,
                argv,
                redirs,
            },
            span,
        );
        dst
    }

    pub fn exec_pipeline(&mut self, stages: u32, negated: bool, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Status);
        self.emit(
            MirInst::ExecPipeline {
                dst,
                stages,
                negated,
            },
            span,
        );
        dst
    }

    pub fn exec_subshell(
        &mut self,
        sub: u32,
        inprocess_pure: bool,
        redirs: Option<MirVal>,
        span: Span,
    ) -> MirVal {
        let dst = self.alloc_val(MirTy::Status);
        self.emit(
            MirInst::ExecSubshell {
                dst,
                sub,
                inprocess_pure,
                redirs,
            },
            span,
        );
        dst
    }

    pub fn call_shell_func(&mut self, target: Symbol, argv: MirVal, span: Span) -> MirVal {
        let dst = self.alloc_val(MirTy::Status);
        self.emit(MirInst::CallShellFunc { dst, target, argv }, span);
        dst
    }

    pub fn safepoint(&mut self, deopt: DeoptPointId, span: Span) {
        self.emit(MirInst::Safepoint { deopt }, span);
    }

    pub fn loop_backedge_tick(&mut self, loop_id: u16, deopt: DeoptPointId, span: Span) {
        self.emit(MirInst::LoopBackedgeTick { loop_id, deopt }, span);
    }

    fn set_term(&mut self, term: MirTerm) {
        let bb = self
            .current
            .expect("MirBuilder::switch_to_block must be called before setting a terminator");
        self.blocks[bb.index()].term = Some(term);
    }

    pub fn jump(&mut self, target: MirBlockId, args: impl Into<SmallVec<[MirVal; 4]>>) {
        self.set_term(MirTerm::Jump {
            target,
            args: args.into(),
        });
    }

    pub fn branch(
        &mut self,
        cond: MirVal,
        then_bb: MirBlockId,
        then_args: impl Into<SmallVec<[MirVal; 4]>>,
        else_bb: MirBlockId,
        else_args: impl Into<SmallVec<[MirVal; 4]>>,
    ) {
        self.set_term(MirTerm::Branch {
            cond,
            then_bb,
            then_args: then_args.into(),
            else_bb,
            else_args: else_args.into(),
        });
    }

    pub fn switch_bytes(&mut self, scrutinee: MirVal, table: u32, default_bb: MirBlockId) {
        self.set_term(MirTerm::SwitchBytes {
            scrutinee,
            table,
            default_bb,
        });
    }

    pub fn ret(&mut self, status: MirVal) {
        self.set_term(MirTerm::Return { status });
    }

    /// Finalizes the function without running [`verify_mir`].
    ///
    /// # Errors
    ///
    /// Returns [`MirVerifyError::UnterminatedBlock`] if any created block lacks a terminator.
    pub fn try_finish(self) -> Result<MirFunction, MirVerifyError> {
        let mut blocks = Vec::with_capacity(self.blocks.len());
        for (i, pb) in self.blocks.into_iter().enumerate() {
            let Some(term) = pb.term else {
                return Err(MirVerifyError::UnterminatedBlock {
                    block: MirBlockId(i as u32),
                });
            };
            blocks.push(MirBlock {
                params: pb.params,
                insts: pb.insts,
                term,
                is_loop_header: pb.is_loop_header,
            });
        }
        Ok(MirFunction {
            name: self.name,
            dialect: self.dialect,
            effects: self.effects,
            local_slots: self.local_slots,
            blocks,
            val_types: self.val_types,
            deopt_points: self.deopt_points,
            unwind_regions: self.unwind_regions,
            patterns: self.patterns,
            literals: self.literals,
            switch_tables: self.switch_tables,
            sub_funcs: self.sub_funcs,
        })
    }

    /// Finalizes and validates the function with [`verify_mir`].
    ///
    /// # Errors
    ///
    /// Returns [`MirVerifyError`] if any block is unterminated or any SSA, type,
    /// index, or dominance invariant is violated.
    pub fn build_verified(self) -> Result<MirFunction, MirVerifyError> {
        let func = self.try_finish()?;
        verify_mir(&func)?;
        Ok(func)
    }
}
