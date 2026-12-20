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

macro_rules! def_emit_val {
    ($(pub fn $name:ident(&mut self $(, $arg:ident : $ty:ty)*) -> $res_ty:expr => $variant:ident { $($field:ident),* };)*) => {
        $(
            pub fn $name(&mut self $(, $arg: $ty)*, span: Span) -> MirVal {
                let dst = self.alloc_val($res_ty);
                self.emit(MirInst::$variant { dst $(, $field)* }, span);
                dst
            }
        )*
    };
}

macro_rules! def_emit_void {
    ($(pub fn $name:ident(&mut self $(, $arg:ident : $ty:ty)*) => $variant:ident { $($field:ident),* };)*) => {
        $(
            pub fn $name(&mut self $(, $arg: $ty)*, span: Span) {
                self.emit(MirInst::$variant { $($field),* }, span);
            }
        )*
    };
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

    def_emit_val! {
        pub fn const_int(&mut self, val: i64) -> MirTy::Int64 => ConstInt { val };
        pub fn const_float(&mut self, val: f64) -> MirTy::Float64 => ConstFloat { val };
        pub fn const_bytes(&mut self, lit: u32) -> MirTy::Bytes => ConstBytes { lit };
        pub fn iadd(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IAdd { lhs, rhs };
        pub fn isub(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => ISub { lhs, rhs };
        pub fn imul(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IMul { lhs, rhs };
        pub fn ibit_and(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IBitAnd { lhs, rhs };
        pub fn ibit_or(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IBitOr { lhs, rhs };
        pub fn ibit_xor(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IBitXor { lhs, rhs };
        pub fn ishl(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IShl { lhs, rhs };
        pub fn ishr(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IShr { lhs, rhs };
        pub fn idiv(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Int64 => IDiv { lhs, rhs };
        pub fn icmp(&mut self, op: CmpOp, lhs: MirVal, rhs: MirVal) -> MirTy::Bool => ICmp { op, lhs, rhs };
        pub fn bool_not(&mut self, src: MirVal) -> MirTy::Bool => BoolNot { src };
        pub fn int_to_status(&mut self, src: MirVal) -> MirTy::Status => IntToStatus { src };
        pub fn load_local_int(&mut self, slot: LocalSlot) -> MirTy::Int64 => LoadLocalInt { slot };
        pub fn load_local_bytes(&mut self, slot: LocalSlot) -> MirTy::Bytes => LoadLocalBytes { slot };
        pub fn load_dyn_var(&mut self, name: Symbol, cache_slot: u16) -> MirTy::DynVal => LoadDynVar { name, cache_slot };
        pub fn bytes_len(&mut self, src: MirVal) -> MirTy::Int64 => BytesLen { src };
        pub fn bytes_eq(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Bool => BytesEq { lhs, rhs };
        pub fn pattern_match(&mut self, src: MirVal, pat: u32) -> MirTy::Bool => PatternMatch { src, pat };
        pub fn bytes_copy(&mut self, src: MirVal, slot: LocalSlot) -> MirTy::Bytes => BytesCopy { src, slot };
        pub fn array_get(&mut self, arr_slot: u16, index: MirVal, one_based: bool) -> MirTy::Bytes => ArrayGet { arr_slot, index, one_based };
        pub fn array_get_int(&mut self, arr_slot: u16, index: MirVal, one_based: bool, empty_is_zero: bool) -> MirTy::Int64 => ArrayGetInt { arr_slot, index, one_based, empty_is_zero };
        pub fn trim_fast(&mut self, src: MirVal, pat: u32, side: TrimSide, longest: bool) -> MirTy::Bytes => TrimFast { src, pat, side, longest };
        pub fn replace_fast(&mut self, src: MirVal, pat: u32, rep: MirVal, all: bool) -> MirTy::Bytes => ReplaceFast { src, pat, rep, all };
        pub fn assoc_get(&mut self, var: Symbol, key: MirVal, cache_slot: u16) -> MirTy::Bytes => AssocGet { var, key, cache_slot };
        pub fn assoc_exists(&mut self, var: Symbol, key: MirVal, cache_slot: u16) -> MirTy::Bool => AssocExists { var, key, cache_slot };
        pub fn int_to_bytes(&mut self, src: MirVal) -> MirTy::Bytes => IntToBytes { src };
        pub fn bytes_concat(&mut self, lhs: MirVal, rhs: MirVal) -> MirTy::Bytes => BytesConcat { lhs, rhs };
        pub fn param_expand_general(&mut self, spec: u32, quoted: bool) -> MirTy::DynVal => ParamExpandGeneral { spec, quoted };
        pub fn word_build(&mut self, plan: u32, ty: MirTy) -> ty => WordBuild { plan };
        pub fn exec_builtin_fast(&mut self, builtin: BuiltinId, argv: MirVal) -> MirTy::Status => ExecBuiltinFast { builtin, argv };
        pub fn exec_simple(&mut self, assigns: Option<MirVal>, argv: MirVal, redirs: Option<MirVal>) -> MirTy::Status => ExecSimple { assigns, argv, redirs };
        pub fn exec_pipeline(&mut self, stages: u32, negated: bool) -> MirTy::Status => ExecPipeline { stages, negated };
        pub fn exec_subshell(&mut self, sub: u32, inprocess_pure: bool, redirs: Option<MirVal>) -> MirTy::Status => ExecSubshell { sub, inprocess_pure, redirs };
        pub fn call_shell_func(&mut self, target: Symbol, argv: MirVal) -> MirTy::Status => CallShellFunc { target, argv };
    }

    def_emit_void! {
        pub fn store_local_int(&mut self, slot: LocalSlot, val: MirVal) => StoreLocalInt { slot, val };
        pub fn store_local_bytes(&mut self, slot: LocalSlot, val: MirVal) => StoreLocalBytes { slot, val };
        pub fn store_dyn_var(&mut self, name: Symbol, val: MirVal, cache_slot: u16) => StoreDynVar { name, val, cache_slot };
        pub fn guard_epoch(&mut self, expected_epoch_val: MirVal, deopt: DeoptPointId) => GuardEpoch { expected_epoch_val, deopt };
        pub fn assoc_set(&mut self, var: Symbol, key: MirVal, val: MirVal, cache_slot: u16) => AssocSet { var, key, val, cache_slot };
        pub fn array_set(&mut self, arr_slot: u16, index: MirVal, val: MirVal, one_based: bool) => ArraySet { arr_slot, index, val, one_based };
        pub fn array_commit(&mut self) => ArrayCommit {};
        pub fn safepoint(&mut self, deopt: DeoptPointId) => Safepoint { deopt };
        pub fn loop_backedge_tick(&mut self, loop_id: u16, deopt: DeoptPointId) => LoopBackedgeTick { loop_id, deopt };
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
