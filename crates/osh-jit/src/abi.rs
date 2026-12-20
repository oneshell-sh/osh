use std::error::Error;
use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;

use crate::mir::{MirBlockId, MirTy, MirVerifyError};
use rustc_hash::FxHashMap;

/// Imported symbol name emitted by the Forge lowerer for [`crate::mir::MirInst::TrimFast`].
pub const RT_TRIM_FAST_SYMBOL: &str = "osh_rt_trim_fast";

/// Specialized 3-arg helper for literal prefix trims (`${s#lit}`).
pub const RT_TRIM_LIT_PREFIX_SYMBOL: &str = "osh_rt_trim_lit_prefix";

/// Specialized 3-arg helper for literal suffix trims (`${s%lit}`).
pub const RT_TRIM_LIT_SUFFIX_SYMBOL: &str = "osh_rt_trim_lit_suffix";

/// Imported symbol name emitted for [`crate::mir::MirInst::BytesEq`].
pub const RT_BYTES_EQ_SYMBOL: &str = "osh_rt_bytes_eq";

/// Imported symbol name emitted for [`crate::mir::MirInst::PatternMatch`].
pub const RT_PATTERN_MATCH_SYMBOL: &str = "osh_rt_pattern_match";

/// Imported symbol name emitted for [`crate::mir::MirInst::BytesCopy`].
pub const RT_BYTES_COPY_SYMBOL: &str = "osh_rt_bytes_copy";

/// Imported symbol name emitted for [`crate::mir::MirInst::ArrayGet`].
pub const RT_ARRAY_GET_SYMBOL: &str = "osh_rt_array_get";

/// Imported symbol name emitted for [`crate::mir::MirInst::ArrayGetInt`].
pub const RT_ARRAY_GET_INT_SYMBOL: &str = "osh_rt_array_get_int";

/// Imported symbol name emitted for [`crate::mir::MirInst::ArraySet`].
pub const RT_ARRAY_SET_SYMBOL: &str = "osh_rt_array_set";

/// Imported symbol name emitted for [`crate::mir::MirInst::ArrayCommit`].
pub const RT_ARRAY_COMMIT_SYMBOL: &str = "osh_rt_array_commit";

/// Imported symbol name emitted for [`crate::mir::MirInst::AssocGet`].
pub const RT_ASSOC_GET_SYMBOL: &str = "osh_rt_assoc_get";

/// Imported symbol name emitted for [`crate::mir::MirInst::AssocSet`].
pub const RT_ASSOC_SET_SYMBOL: &str = "osh_rt_assoc_set";

/// Imported symbol name emitted for [`crate::mir::MirInst::AssocExists`].
pub const RT_ASSOC_EXISTS_SYMBOL: &str = "osh_rt_assoc_exists";

/// Imported symbol name emitted for [`crate::mir::MirInst::IntToBytes`].
pub const RT_INT_TO_BYTES_SYMBOL: &str = "osh_rt_int_to_bytes";

/// Imported symbol name emitted for [`crate::mir::MirInst::BytesConcat`].
pub const RT_BYTES_CONCAT_SYMBOL: &str = "osh_rt_bytes_concat";

/// Explicit reason a Tier-2 Forge JIT function returned control to the Tier-1 VM.
#[repr(i32)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum JitExitCode {
    Completed = 0,
    DeoptSignalPending = 1,
    DeoptScopeEpochChanged = 2,
    DeoptTypeMismatch = 3,
    DeoptIntOverflow = 4,
    DeoptRuntimeError = 5,
}

impl JitExitCode {
    /// Converts a raw ABI return value from compiled machine code into a [`JitExitCode`].
    ///
    /// Unknown status values conservatively map to [`Self::DeoptRuntimeError`].
    #[inline]
    #[must_use]
    pub const fn from_raw(raw: i32) -> Self {
        match raw {
            0 => Self::Completed,
            1 => Self::DeoptSignalPending,
            2 => Self::DeoptScopeEpochChanged,
            3 => Self::DeoptTypeMismatch,
            4 => Self::DeoptIntOverflow,
            _ => Self::DeoptRuntimeError,
        }
    }
}

impl fmt::Display for JitExitCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Completed => "completed",
            Self::DeoptSignalPending => "deopt(signal_pending)",
            Self::DeoptScopeEpochChanged => "deopt(scope_epoch_changed)",
            Self::DeoptTypeMismatch => "deopt(type_mismatch)",
            Self::DeoptIntOverflow => "deopt(int_overflow)",
            Self::DeoptRuntimeError => "deopt(runtime_error)",
        };
        f.write_str(label)
    }
}

/// ABI-stable execution context passed as the sole pointer argument (`rdi` on x86-64,
/// `x0` on AArch64) to every Forge-compiled JIT entry point.
///
/// Raw-pointer fields are crate-private so safe external callers cannot construct or mutate
/// dangling/null pointers; external callers should execute compiled entries via the safe
/// [`crate::invoke_osr_ext`] bridge.
#[repr(C)]
#[derive(Debug)]
pub struct JitExecCtx {
    /// Opaque pointer to the active shell execution state (crate-internal OSR bridge).
    pub(crate) state_ptr: *mut c_void,
    /// Pointer to the async-signal-safe pending-signal bitmask (`AtomicU64` backing word).
    pub(crate) pending_signals_ptr: *const u64,
    /// Pointer to the active scope epoch counter for O(1) guard checks.
    pub(crate) scope_epoch_ptr: *const u64,
    /// Pointer to the current function frame's contiguous 64-bit local slot array.
    pub(crate) local_slots_ptr: *mut u64,
    /// Populated before returning a non-zero [`JitExitCode`] with the triggering `DeoptPointId`.
    pub deopt_id: u32,
    /// Populated on [`JitExitCode::Completed`] with the shell exit status (`$?`).
    pub last_status: i32,
}

impl JitExecCtx {
    pub const OFFSET_STATE_PTR: i32 = std::mem::offset_of!(Self, state_ptr) as i32;
    pub const OFFSET_PENDING_SIGNALS_PTR: i32 =
        std::mem::offset_of!(Self, pending_signals_ptr) as i32;
    pub const OFFSET_SCOPE_EPOCH_PTR: i32 = std::mem::offset_of!(Self, scope_epoch_ptr) as i32;
    pub const OFFSET_LOCAL_SLOTS_PTR: i32 = std::mem::offset_of!(Self, local_slots_ptr) as i32;
    pub const OFFSET_DEOPT_ID: i32 = std::mem::offset_of!(Self, deopt_id) as i32;
    pub const OFFSET_LAST_STATUS: i32 = std::mem::offset_of!(Self, last_status) as i32;
}

impl Default for JitExecCtx {
    fn default() -> Self {
        Self {
            state_ptr: std::ptr::null_mut(),
            pending_signals_ptr: std::ptr::null(),
            scope_epoch_ptr: std::ptr::null(),
            local_slots_ptr: std::ptr::null_mut(),
            deopt_id: 0,
            last_status: 0,
        }
    }
}

/// Optimization and codegen latency tier for Tier-2 Forge compilation.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum JitOptTier {
    /// `OptLevel::O0` with fast codegen for low-latency OSR compilation.
    FastOsr,
    /// `OptLevel::O2` with full optimization passes for hot functions and loops.
    Optimizing,
}

/// Errors returned when lowering, optimizing, assembling, or mapping a MIR function.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum JitCompileError {
    MirVerify(MirVerifyError),
    EntryBlockHasParams {
        count: usize,
    },
    UnsupportedInstruction {
        block: MirBlockId,
        op: &'static str,
    },
    UnsupportedTerminator {
        block: MirBlockId,
        term: &'static str,
    },
    UnsupportedType {
        ty: MirTy,
    },
    ForgeVerify(String),
    Codegen(String),
    UnresolvedSymbol {
        name: String,
    },
    Relocation {
        kind: &'static str,
        detail: String,
    },
    MmapFailed {
        errno: i32,
    },
    MprotectFailed {
        errno: i32,
    },
    LayoutOverflow(&'static str),
    CodeTooLarge {
        bytes: usize,
        limit: usize,
    },
    BudgetExhausted {
        mapped: usize,
        budget: usize,
    },
    UnsupportedTarget(&'static str),
}

impl JitCompileError {
    /// Returns `true` when the OS denied executable memory mapping (`EACCES` or `EPERM`).
    #[must_use]
    pub const fn is_exec_mem_denied(&self) -> bool {
        matches!(
            self,
            Self::MmapFailed { errno } | Self::MprotectFailed { errno }
                if *errno == libc::EACCES || *errno == libc::EPERM
        )
    }
}

impl From<MirVerifyError> for JitCompileError {
    fn from(err: MirVerifyError) -> Self {
        Self::MirVerify(err)
    }
}

impl fmt::Display for JitCompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MirVerify(err) => write!(f, "mir verification failed: {err}"),
            Self::EntryBlockHasParams { count } => {
                write!(f, "mir entry block has {count} parameters; expected 0")
            }
            Self::UnsupportedInstruction { block, op } => {
                write!(f, "unsupported mir instruction `{op}` in {block}")
            }
            Self::UnsupportedTerminator { block, term } => {
                write!(f, "unsupported mir terminator `{term}` in {block}")
            }
            Self::UnsupportedType { ty } => write!(f, "unsupported mir type `{ty}`"),
            Self::ForgeVerify(msg) => write!(f, "forge ir verification failed: {msg}"),
            Self::Codegen(msg) => write!(f, "forge codegen failed: {msg}"),
            Self::UnresolvedSymbol { name } => write!(f, "unresolved runtime helper `{name}`"),
            Self::Relocation { kind, detail } => {
                write!(f, "relocation error ({kind}): {detail}")
            }
            Self::MmapFailed { errno } => write!(f, "jit mmap failed with errno {errno}"),
            Self::MprotectFailed { errno } => {
                write!(
                    f,
                    "jit mprotect(PROT_READ | PROT_EXEC) failed with errno {errno}"
                )
            }
            Self::LayoutOverflow(msg) => write!(f, "jit slab layout overflow: {msg}"),
            Self::CodeTooLarge { bytes, limit } => {
                write!(f, "jit code size {bytes} exceeds limit {limit}")
            }
            Self::BudgetExhausted { mapped, budget } => {
                write!(
                    f,
                    "jit code budget exhausted (mapped={mapped}, budget={budget})"
                )
            }
            Self::UnsupportedTarget(msg) => write!(f, "unsupported jit target: {msg}"),
        }
    }
}

impl Error for JitCompileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MirVerify(err) => Some(err),
            _ => None,
        }
    }
}

/// Registry mapping imported runtime helper symbol names (such as [`RT_TRIM_FAST_SYMBOL`])
/// to host `extern "C"` function addresses.
#[derive(Clone, Default, Debug)]
pub struct RuntimeHelpers {
    symbols: FxHashMap<String, usize>,
}

impl RuntimeHelpers {
    /// Creates an empty helper symbol table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a runtime helper symbol and returns `self` for chaining.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid, permanently resident `extern "C"` function whose ABI
    /// signature and `JitExecCtx` pointer expectations match the runtime helper named by `name`.
    #[must_use]
    pub unsafe fn register(mut self, name: impl Into<String>, ptr: *const ()) -> Self {
        self.symbols.insert(name.into(), ptr.addr());
        self
    }

    /// Inserts or replaces a runtime helper symbol in place.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid, permanently resident `extern "C"` function whose ABI
    /// signature and `JitExecCtx` pointer expectations match the runtime helper named by `name`.
    pub unsafe fn insert(&mut self, name: impl Into<String>, ptr: *const ()) -> &mut Self {
        self.symbols.insert(name.into(), ptr.addr());
        self
    }

    /// Looks up a registered runtime helper pointer by symbol name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<*const ()> {
        self.symbols.get(name).map(|&addr| addr as *const ())
    }

    /// Returns the raw address of a registered runtime helper symbol.
    #[must_use]
    pub(crate) fn addr(&self, name: &str) -> Option<usize> {
        self.symbols.get(name).copied()
    }

    /// Returns the number of registered helper symbols.
    #[must_use]
    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    /// Returns `true` if no helper symbols are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }
}

/// Optional fault-injection callback invoked at the start of
/// [`crate::ForgeJitBackend::compile_function`] for testing memory-budget exhaustion,
/// OS exec-memory denial, and compile-error circuit breaking.
pub type JitFaultHook = Arc<dyn Fn() -> Option<JitCompileError> + Send + Sync>;
