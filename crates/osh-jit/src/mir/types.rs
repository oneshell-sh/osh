use std::fmt;

use osh_core::{SmallBytes, Symbol};
use smallvec::SmallVec;

macro_rules! define_mir_id {
    ($(#[$meta:meta])* $name:ident, $inner:ty, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
        #[repr(transparent)]
        pub struct $name(pub $inner);

        impl $name {
            /// Returns the vector index corresponding to this handle.
            #[inline]
            #[must_use]
            pub const fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }
    };
}

define_mir_id!(
    /// Basic block handle within a [`crate::mir::MirFunction`].
    MirBlockId,
    u32,
    "bb"
);

define_mir_id!(
    /// SSA value handle within a [`crate::mir::MirFunction`].
    MirVal,
    u32,
    "v"
);

define_mir_id!(
    /// Dense promoted local variable slot index within a function frame.
    LocalSlot,
    u16,
    "slot"
);

define_mir_id!(
    /// Identifier of a compiled or lowered MIR function.
    MirFuncId,
    u32,
    "fn"
);

define_mir_id!(
    /// Handle into [`crate::mir::MirFunction::deopt_points`].
    DeoptPointId,
    u32,
    "deopt"
);

/// Signed integer comparison predicate for [`crate::mir::MirInst::ICmp`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl fmt::Display for CmpOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sym = match self {
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
        };
        f.write_str(sym)
    }
}

/// Static SSA value type in Shell MIR.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum MirTy {
    /// Unboxed 64-bit signed integer (lowers 1:1 to Forge `Type::I64`).
    Int64,
    /// Unboxed 64-bit IEEE float (lowers 1:1 to Forge `Type::F64`).
    Float64,
    /// Boolean condition value.
    Bool,
    /// 32-bit shell exit status (`$?`).
    Status,
    /// [`SmallBytes`] string/byte handle.
    Bytes,
}

impl fmt::Display for MirTy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Int64 => "i64",
            Self::Float64 => "f64",
            Self::Bool => "bool",
            Self::Status => "status",
            Self::Bytes => "bytes",
        };
        f.write_str(s)
    }
}

/// Side-effect summary computed during MIR lowering and analysis.
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct EffectSummary {
    /// Eligible for pure-register Forge loop JIT.
    pub pure_arith: bool,
    /// Eligible for zero-fork in-process command substitution.
    pub pure_inprocess: bool,
    /// May spawn external processes.
    pub spawns_external: bool,
    /// Mutates process-wide state (`cd`, `umask`, `exec`, `ulimit`).
    pub mutates_process_state: bool,
    /// Invokes dynamic code evaluation (`eval`, traps, dynamic sourcing).
    pub dynamic_eval: bool,
    /// Eligible for Tier-2 Forge JIT compilation (including leaf runtime helpers).
    pub jit_eligible: bool,
}

/// Metadata for a statically promoted `local`/`typeset` variable slot.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct LocalSlotMeta {
    pub name: Symbol,
    pub speculated_ty: MirTy,
    /// True if `eval` or a dynamically scoped callee may read or write this slot.
    pub escapes_to_dynamic: bool,
}

/// Pre-compiled pattern classification for fast-path trim/replace operations.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum CompiledPattern {
    Literal(SmallBytes),
    PrefixWildcard { suffix: SmallBytes },
    SuffixWildcard { prefix: SmallBytes },
    Contains(SmallBytes),
    Glob(SmallBytes),
}

/// Metadata capturing how to reconstruct Tier-1 VM registers on JIT deoptimization.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct DeoptPoint {
    pub tier1_pc: u32,
    /// `(vm_reg, mir_val)` pairs live at this deoptimization boundary.
    pub live_mappings: SmallVec<[(u16, MirVal); 8]>,
}

/// Literal dispatch table for [`crate::mir::MirTerm::SwitchBytes`].
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct SwitchTable {
    pub arms: SmallVec<[(SmallBytes, MirBlockId); 4]>,
}
