use std::error::Error;
use std::fmt;

use crate::types::{DeoptPointId, LocalSlot, MirBlockId, MirTy, MirVal};

/// Structural, type, index, and SSA dominance error detected by [`super::verify_mir`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum MirVerifyError {
    EmptyFunction,
    UnterminatedBlock {
        block: MirBlockId,
    },
    InvalidBlockId {
        from: MirBlockId,
        target: MirBlockId,
        block_count: usize,
    },
    InvalidValId {
        block: MirBlockId,
        val: MirVal,
        val_count: usize,
    },
    UndefinedValue {
        block: MirBlockId,
        val: MirVal,
    },
    DuplicateDefinition {
        block: MirBlockId,
        val: MirVal,
    },
    DominanceViolation {
        use_block: MirBlockId,
        def_block: MirBlockId,
        val: MirVal,
    },
    DeoptDominanceViolation {
        block: MirBlockId,
        deopt: DeoptPointId,
        def_block: MirBlockId,
        val: MirVal,
    },
    BlockParamTypeMismatch {
        block: MirBlockId,
        val: MirVal,
        param_ty: MirTy,
        table_ty: MirTy,
    },
    BranchArgCountMismatch {
        from: MirBlockId,
        target: MirBlockId,
        expected: usize,
        actual: usize,
    },
    BranchArgTypeMismatch {
        from: MirBlockId,
        target: MirBlockId,
        arg_index: usize,
        expected: MirTy,
        actual: MirTy,
    },
    TypeMismatch {
        block: MirBlockId,
        val: MirVal,
        expected: MirTy,
        actual: MirTy,
    },
    InvalidLocalSlot {
        block: MirBlockId,
        slot: LocalSlot,
        slot_count: usize,
    },
    InvalidDeoptPoint {
        block: MirBlockId,
        deopt: DeoptPointId,
        deopt_count: usize,
    },
    InvalidLiteral {
        block: MirBlockId,
        lit: u32,
        lit_count: usize,
    },
    InvalidPattern {
        block: MirBlockId,
        pat: u32,
        pat_count: usize,
    },
    InvalidSwitchTable {
        block: MirBlockId,
        table: u32,
        table_count: usize,
    },
    InvalidSubFunc {
        block: MirBlockId,
        sub: u32,
        sub_count: usize,
    },
    InvalidUnwindBlock {
        region: usize,
        block: MirBlockId,
        block_count: usize,
    },
}

impl fmt::Display for MirVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyFunction => f.write_str("mir function has no basic blocks"),
            Self::UnterminatedBlock { block } => write!(f, "block {block} has no terminator"),
            Self::InvalidBlockId {
                from,
                target,
                block_count,
            } => write!(
                f,
                "block {from} references out-of-bounds target {target} (block count: {block_count})"
            ),
            Self::InvalidValId {
                block,
                val,
                val_count,
            } => write!(
                f,
                "block {block} references out-of-bounds {val} (value count: {val_count})"
            ),
            Self::UndefinedValue { block, val } => {
                write!(f, "block {block} uses undefined SSA value {val}")
            }
            Self::DuplicateDefinition { block, val } => {
                write!(f, "SSA value {val} defined more than once (in {block})")
            }
            Self::DominanceViolation {
                use_block,
                def_block,
                val,
            } => write!(
                f,
                "use of {val} in {use_block} is not dominated by its definition in {def_block}"
            ),
            Self::DeoptDominanceViolation {
                block,
                deopt,
                def_block,
                val,
            } => write!(
                f,
                "live mapping {val} for {deopt} in {block} is not dominated by its definition in {def_block}"
            ),
            Self::BlockParamTypeMismatch {
                block,
                val,
                param_ty,
                table_ty,
            } => write!(
                f,
                "block {block} param {val} declared as {param_ty} but val_types has {table_ty}"
            ),
            Self::BranchArgCountMismatch {
                from,
                target,
                expected,
                actual,
            } => write!(
                f,
                "edge {from} -> {target} passes {actual} args, expected {expected}"
            ),
            Self::BranchArgTypeMismatch {
                from,
                target,
                arg_index,
                expected,
                actual,
            } => write!(
                f,
                "edge {from} -> {target} arg {arg_index} has type {actual}, expected {expected}"
            ),
            Self::TypeMismatch {
                block,
                val,
                expected,
                actual,
            } => write!(
                f,
                "block {block}: {val} has type {actual}, expected {expected}"
            ),
            Self::InvalidLocalSlot {
                block,
                slot,
                slot_count,
            } => write!(
                f,
                "block {block} references out-of-bounds {slot} (slot count: {slot_count})"
            ),
            Self::InvalidDeoptPoint {
                block,
                deopt,
                deopt_count,
            } => write!(
                f,
                "block {block} references out-of-bounds {deopt} (deopt count: {deopt_count})"
            ),
            Self::InvalidLiteral {
                block,
                lit,
                lit_count,
            } => write!(
                f,
                "block {block} references out-of-bounds lit#{lit} (literal count: {lit_count})"
            ),
            Self::InvalidPattern {
                block,
                pat,
                pat_count,
            } => write!(
                f,
                "block {block} references out-of-bounds pat#{pat} (pattern count: {pat_count})"
            ),
            Self::InvalidSwitchTable {
                block,
                table,
                table_count,
            } => write!(
                f,
                "block {block} references out-of-bounds switch table#{table} (count: {table_count})"
            ),
            Self::InvalidSubFunc {
                block,
                sub,
                sub_count,
            } => write!(
                f,
                "block {block} references out-of-bounds sub_func#{sub} (count: {sub_count})"
            ),
            Self::InvalidUnwindBlock {
                region,
                block,
                block_count,
            } => write!(
                f,
                "unwind region {region} references out-of-bounds {block} (count: {block_count})"
            ),
        }
    }
}

impl Error for MirVerifyError {}
