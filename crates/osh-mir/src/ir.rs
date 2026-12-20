use osh_core::{DialectId, SmallBytes, Span, Symbol};
use osh_hir::TrimSide;
use smallvec::SmallVec;

pub use crate::builder::MirBuilder;
use crate::types::{
    BuiltinId, CmpOp, CompiledPattern, DeoptPoint, DeoptPointId, EffectSummary, LocalSlot,
    LocalSlotMeta, MirBlockId, MirTy, MirUnwindRegion, MirVal, SwitchTable,
};

/// Target-independent SSA Control-Flow Graph representing a shell function or chunk.
#[derive(Clone, PartialEq, Debug)]
pub struct MirFunction {
    pub name: Option<Symbol>,
    pub dialect: DialectId,
    pub effects: EffectSummary,
    /// Statically promoted `local`/`typeset` slots (zero `HashMap` allocation on call).
    pub local_slots: Vec<LocalSlotMeta>,
    pub blocks: Vec<MirBlock>,
    pub val_types: Vec<MirTy>,
    pub deopt_points: Vec<DeoptPoint>,
    pub unwind_regions: Vec<MirUnwindRegion>,
    pub patterns: Vec<CompiledPattern>,
    pub literals: Vec<SmallBytes>,
    pub switch_tables: Vec<SwitchTable>,
    pub sub_funcs: Vec<MirFunction>,
}

impl MirFunction {
    /// Returns the static [`MirTy`] of `val`, if in bounds.
    #[inline]
    #[must_use]
    pub fn val_type(&self, val: MirVal) -> Option<MirTy> {
        self.val_types.get(val.index()).copied()
    }

    /// Returns a reference to block `id`, if in bounds.
    #[inline]
    #[must_use]
    pub fn block(&self, id: MirBlockId) -> Option<&MirBlock> {
        self.blocks.get(id.index())
    }
}

/// Basic block with Cranelift/Forge-style block parameters and a single terminator.
#[derive(Clone, PartialEq, Debug)]
pub struct MirBlock {
    pub params: SmallVec<[(MirVal, MirTy); 4]>,
    pub insts: Vec<(MirInst, Span)>,
    pub term: MirTerm,
    pub is_loop_header: bool,
}

/// SSA instruction in Shell MIR.
#[derive(Clone, PartialEq, Debug)]
pub enum MirInst {
    // Unboxed scalar arithmetic (1:1 lowering to forge-ir)
    ConstInt {
        dst: MirVal,
        val: i64,
    },
    ConstFloat {
        dst: MirVal,
        val: f64,
    },
    ConstBytes {
        dst: MirVal,
        lit: u32,
    },
    IAdd {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    ISub {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    IMul {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    IBitAnd {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    IBitOr {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    IBitXor {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    IShl {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    IShr {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    IDiv {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    ICmp {
        dst: MirVal,
        op: CmpOp,
        lhs: MirVal,
        rhs: MirVal,
    },
    BoolNot {
        dst: MirVal,
        src: MirVal,
    },
    IntToStatus {
        dst: MirVal,
        src: MirVal,
    },

    // Promoted local slots vs dynamic variables with explicit speculation guards
    LoadLocalInt {
        dst: MirVal,
        slot: LocalSlot,
    },
    StoreLocalInt {
        slot: LocalSlot,
        val: MirVal,
    },
    LoadLocalBytes {
        dst: MirVal,
        slot: LocalSlot,
    },
    StoreLocalBytes {
        slot: LocalSlot,
        val: MirVal,
    },
    LoadDynVar {
        dst: MirVal,
        name: Symbol,
        cache_slot: u16,
    },
    StoreDynVar {
        name: Symbol,
        val: MirVal,
        cache_slot: u16,
    },
    GuardEpoch {
        expected_epoch_val: MirVal,
        deopt: DeoptPointId,
    },
    GuardInt {
        val: MirVal,
        dst_int: MirVal,
        deopt: DeoptPointId,
    },

    // Specialized string, pattern, array, and assoc-array fast paths
    BytesLen {
        dst: MirVal,
        src: MirVal,
    },
    BytesEq {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },
    PatternMatch {
        dst: MirVal,
        src: MirVal,
        pat: u32,
    },
    BytesCopy {
        dst: MirVal,
        src: MirVal,
        slot: LocalSlot,
    },
    ArrayGet {
        dst: MirVal,
        arr_slot: u16,
        index: MirVal,
        one_based: bool,
    },
    /// Reads an array element as an integer. Deoptimizes unless its text is canonical decimal,
    /// or empty or unset (`0`) when `empty_is_zero`.
    ArrayGetInt {
        dst: MirVal,
        arr_slot: u16,
        index: MirVal,
        one_based: bool,
        empty_is_zero: bool,
    },
    /// Writes an array element in place. Deoptimizes, without writing, when `index` needs Tier-1
    /// semantics (invalid, before the start, or far past the end).
    ArraySet {
        arr_slot: u16,
        index: MirVal,
        val: MirVal,
        one_based: bool,
    },
    /// Makes earlier `ArraySet` writes permanent. Any later deoptimization rolls back only the
    /// writes that follow.
    ArrayCommit,
    TrimFast {
        dst: MirVal,
        src: MirVal,
        pat: u32,
        side: TrimSide,
        longest: bool,
    },
    ReplaceFast {
        dst: MirVal,
        src: MirVal,
        pat: u32,
        rep: MirVal,
        all: bool,
    },
    AssocGet {
        dst: MirVal,
        var: Symbol,
        key: MirVal,
        cache_slot: u16,
    },
    AssocSet {
        var: Symbol,
        key: MirVal,
        val: MirVal,
        cache_slot: u16,
    },
    AssocExists {
        dst: MirVal,
        var: Symbol,
        key: MirVal,
        cache_slot: u16,
    },
    ParamExpandGeneral {
        dst: MirVal,
        spec: u32,
        quoted: bool,
    },
    /// Decimal string form of a 64-bit integer (`$((expr))` / integer `$var` in a word).
    IntToBytes {
        dst: MirVal,
        src: MirVal,
    },
    /// Concatenation of two byte strings into a fresh transient byte string.
    BytesConcat {
        dst: MirVal,
        lhs: MirVal,
        rhs: MirVal,
    },

    // Fast-path direct builtin / command / pipeline / subshell ops
    WordBuild {
        dst: MirVal,
        plan: u32,
    },
    ExecBuiltinFast {
        dst: MirVal,
        builtin: BuiltinId,
        argv: MirVal,
    },
    ExecSimple {
        dst: MirVal,
        assigns: Option<MirVal>,
        argv: MirVal,
        redirs: Option<MirVal>,
    },
    ExecPipeline {
        dst: MirVal,
        stages: u32,
        negated: bool,
    },
    ExecSubshell {
        dst: MirVal,
        sub: u32,
        inprocess_pure: bool,
        redirs: Option<MirVal>,
    },
    CallShellFunc {
        dst: MirVal,
        target: Symbol,
        argv: MirVal,
    },

    // Safepoints and loop profiling hooks (OSR entry point)
    Safepoint {
        deopt: DeoptPointId,
    },
    LoopBackedgeTick {
        loop_id: u16,
        deopt: DeoptPointId,
    },
}

impl MirInst {
    /// Returns the SSA value defined by this instruction, if any.
    #[must_use]
    pub const fn def(&self) -> Option<MirVal> {
        match *self {
            Self::ConstInt { dst, .. }
            | Self::ConstFloat { dst, .. }
            | Self::ConstBytes { dst, .. }
            | Self::IAdd { dst, .. }
            | Self::ISub { dst, .. }
            | Self::IMul { dst, .. }
            | Self::IBitAnd { dst, .. }
            | Self::IBitOr { dst, .. }
            | Self::IBitXor { dst, .. }
            | Self::IShl { dst, .. }
            | Self::IShr { dst, .. }
            | Self::IDiv { dst, .. }
            | Self::ICmp { dst, .. }
            | Self::BoolNot { dst, .. }
            | Self::IntToStatus { dst, .. }
            | Self::LoadLocalInt { dst, .. }
            | Self::LoadLocalBytes { dst, .. }
            | Self::LoadDynVar { dst, .. }
            | Self::GuardInt { dst_int: dst, .. }
            | Self::BytesLen { dst, .. }
            | Self::BytesEq { dst, .. }
            | Self::PatternMatch { dst, .. }
            | Self::BytesCopy { dst, .. }
            | Self::ArrayGet { dst, .. }
            | Self::ArrayGetInt { dst, .. }
            | Self::TrimFast { dst, .. }
            | Self::ReplaceFast { dst, .. }
            | Self::AssocGet { dst, .. }
            | Self::AssocExists { dst, .. }
            | Self::ParamExpandGeneral { dst, .. }
            | Self::IntToBytes { dst, .. }
            | Self::BytesConcat { dst, .. }
            | Self::WordBuild { dst, .. }
            | Self::ExecBuiltinFast { dst, .. }
            | Self::ExecSimple { dst, .. }
            | Self::ExecPipeline { dst, .. }
            | Self::ExecSubshell { dst, .. }
            | Self::CallShellFunc { dst, .. } => Some(dst),
            Self::StoreLocalInt { .. }
            | Self::StoreLocalBytes { .. }
            | Self::StoreDynVar { .. }
            | Self::AssocSet { .. }
            | Self::ArraySet { .. }
            | Self::ArrayCommit
            | Self::GuardEpoch { .. }
            | Self::Safepoint { .. }
            | Self::LoopBackedgeTick { .. } => None,
        }
    }

    /// Invokes `f` for every SSA value read by this instruction.
    pub fn visit_uses(&self, mut f: impl FnMut(MirVal)) {
        match *self {
            Self::ConstInt { .. }
            | Self::ConstFloat { .. }
            | Self::ConstBytes { .. }
            | Self::LoadLocalInt { .. }
            | Self::LoadLocalBytes { .. }
            | Self::LoadDynVar { .. }
            | Self::ParamExpandGeneral { .. }
            | Self::WordBuild { .. }
            | Self::ExecPipeline { .. }
            | Self::ArrayCommit
            | Self::Safepoint { .. }
            | Self::LoopBackedgeTick { .. } => {}
            Self::IAdd { lhs, rhs, .. }
            | Self::ISub { lhs, rhs, .. }
            | Self::IMul { lhs, rhs, .. }
            | Self::IBitAnd { lhs, rhs, .. }
            | Self::IBitOr { lhs, rhs, .. }
            | Self::IBitXor { lhs, rhs, .. }
            | Self::IShl { lhs, rhs, .. }
            | Self::IShr { lhs, rhs, .. }
            | Self::IDiv { lhs, rhs, .. }
            | Self::ICmp { lhs, rhs, .. }
            | Self::BytesConcat { lhs, rhs, .. }
            | Self::BytesEq { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Self::BoolNot { src: v, .. }
            | Self::IntToStatus { src: v, .. }
            | Self::IntToBytes { src: v, .. }
            | Self::StoreLocalInt { val: v, .. }
            | Self::StoreLocalBytes { val: v, .. }
            | Self::StoreDynVar { val: v, .. }
            | Self::GuardEpoch {
                expected_epoch_val: v,
                ..
            }
            | Self::GuardInt { val: v, .. }
            | Self::BytesLen { src: v, .. }
            | Self::PatternMatch { src: v, .. }
            | Self::BytesCopy { src: v, .. }
            | Self::ArrayGet { index: v, .. }
            | Self::ArrayGetInt { index: v, .. }
            | Self::TrimFast { src: v, .. }
            | Self::AssocGet { key: v, .. }
            | Self::AssocExists { key: v, .. }
            | Self::ExecBuiltinFast { argv: v, .. }
            | Self::CallShellFunc { argv: v, .. } => f(v),
            Self::ArraySet { index, val, .. } => {
                f(index);
                f(val);
            }
            Self::AssocSet { key, val, .. } => {
                f(key);
                f(val);
            }
            Self::ReplaceFast { src, rep, .. } => {
                f(src);
                f(rep);
            }
            Self::ExecSimple {
                assigns,
                argv,
                redirs,
                ..
            } => {
                if let Some(a) = assigns {
                    f(a);
                }
                f(argv);
                if let Some(r) = redirs {
                    f(r);
                }
            }
            Self::ExecSubshell { redirs, .. } => {
                if let Some(r) = redirs {
                    f(r);
                }
            }
        }
    }

    /// Invokes `f` mutably for every SSA value operand read by this instruction.
    pub fn visit_uses_mut(&mut self, mut f: impl FnMut(&mut MirVal)) {
        match self {
            Self::ConstInt { .. }
            | Self::ConstFloat { .. }
            | Self::ConstBytes { .. }
            | Self::LoadLocalInt { .. }
            | Self::LoadLocalBytes { .. }
            | Self::LoadDynVar { .. }
            | Self::ParamExpandGeneral { .. }
            | Self::WordBuild { .. }
            | Self::ExecPipeline { .. }
            | Self::ArrayCommit
            | Self::Safepoint { .. }
            | Self::LoopBackedgeTick { .. } => {}
            Self::IAdd { lhs, rhs, .. }
            | Self::ISub { lhs, rhs, .. }
            | Self::IMul { lhs, rhs, .. }
            | Self::IBitAnd { lhs, rhs, .. }
            | Self::IBitOr { lhs, rhs, .. }
            | Self::IBitXor { lhs, rhs, .. }
            | Self::IShl { lhs, rhs, .. }
            | Self::IShr { lhs, rhs, .. }
            | Self::IDiv { lhs, rhs, .. }
            | Self::ICmp { lhs, rhs, .. }
            | Self::BytesConcat { lhs, rhs, .. }
            | Self::BytesEq { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Self::BoolNot { src: v, .. }
            | Self::IntToStatus { src: v, .. }
            | Self::IntToBytes { src: v, .. }
            | Self::StoreLocalInt { val: v, .. }
            | Self::StoreLocalBytes { val: v, .. }
            | Self::StoreDynVar { val: v, .. }
            | Self::GuardEpoch {
                expected_epoch_val: v,
                ..
            }
            | Self::GuardInt { val: v, .. }
            | Self::BytesLen { src: v, .. }
            | Self::PatternMatch { src: v, .. }
            | Self::BytesCopy { src: v, .. }
            | Self::ArrayGet { index: v, .. }
            | Self::ArrayGetInt { index: v, .. }
            | Self::TrimFast { src: v, .. }
            | Self::AssocGet { key: v, .. }
            | Self::AssocExists { key: v, .. }
            | Self::ExecBuiltinFast { argv: v, .. }
            | Self::CallShellFunc { argv: v, .. } => f(v),
            Self::ArraySet { index, val, .. } => {
                f(index);
                f(val);
            }
            Self::AssocSet { key, val, .. } => {
                f(key);
                f(val);
            }
            Self::ReplaceFast { src, rep, .. } => {
                f(src);
                f(rep);
            }
            Self::ExecSimple {
                assigns,
                argv,
                redirs,
                ..
            } => {
                if let Some(a) = assigns {
                    f(a);
                }
                f(argv);
                if let Some(r) = redirs {
                    f(r);
                }
            }
            Self::ExecSubshell { redirs, .. } => {
                if let Some(r) = redirs {
                    f(r);
                }
            }
        }
    }

    /// Returns the [`DeoptPointId`] referenced by this instruction, if any.
    #[must_use]
    pub const fn deopt_point(&self) -> Option<DeoptPointId> {
        match *self {
            Self::GuardEpoch { deopt, .. }
            | Self::GuardInt { deopt, .. }
            | Self::Safepoint { deopt }
            | Self::LoopBackedgeTick { deopt, .. } => Some(deopt),
            _ => None,
        }
    }
}

/// Basic block control-flow terminator.
#[derive(Clone, PartialEq, Debug)]
pub enum MirTerm {
    Jump {
        target: MirBlockId,
        args: SmallVec<[MirVal; 4]>,
    },
    Branch {
        cond: MirVal,
        then_bb: MirBlockId,
        then_args: SmallVec<[MirVal; 4]>,
        else_bb: MirBlockId,
        else_args: SmallVec<[MirVal; 4]>,
    },
    /// Literal-folded `case` dispatch.
    SwitchBytes {
        scrutinee: MirVal,
        table: u32,
        default_bb: MirBlockId,
    },
    Return {
        status: MirVal,
    },
}

impl MirTerm {
    /// Invokes `f` for every SSA value read by this terminator.
    pub fn visit_uses(&self, mut f: impl FnMut(MirVal)) {
        match self {
            Self::Jump { args, .. } => {
                for &v in args {
                    f(v);
                }
            }
            Self::Branch {
                cond,
                then_args,
                else_args,
                ..
            } => {
                f(*cond);
                for &v in then_args {
                    f(v);
                }
                for &v in else_args {
                    f(v);
                }
            }
            Self::SwitchBytes { scrutinee, .. } => f(*scrutinee),
            Self::Return { status } => f(*status),
        }
    }

    /// Invokes `f` mutably for every SSA value operand read by this terminator.
    pub fn visit_uses_mut(&mut self, mut f: impl FnMut(&mut MirVal)) {
        match self {
            Self::Jump { args, .. } => {
                for v in args {
                    f(v);
                }
            }
            Self::Branch {
                cond,
                then_args,
                else_args,
                ..
            } => {
                f(cond);
                for v in then_args {
                    f(v);
                }
                for v in else_args {
                    f(v);
                }
            }
            Self::SwitchBytes { scrutinee, .. } => f(scrutinee),
            Self::Return { status } => f(status),
        }
    }

    /// Invokes `f` for every successor basic block targeted by this terminator.
    pub fn visit_successors(&self, switch_tables: &[SwitchTable], mut f: impl FnMut(MirBlockId)) {
        match self {
            Self::Jump { target, .. } => f(*target),
            Self::Branch {
                then_bb, else_bb, ..
            } => {
                f(*then_bb);
                f(*else_bb);
            }
            Self::SwitchBytes {
                table, default_bb, ..
            } => {
                f(*default_bb);
                if let Some(tbl) = switch_tables.get(*table as usize) {
                    for &(_, bb) in &tbl.arms {
                        f(bb);
                    }
                }
            }
            Self::Return { .. } => {}
        }
    }
}
