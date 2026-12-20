use std::error::Error;
use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;

use osh_mir::{MirBlockId, MirFuncId, MirFunction, MirTy, MirVerifyError};
use rustc_hash::FxHashMap;

/// Imported symbol name emitted by the Forge lowerer for [`osh_mir::MirInst::TrimFast`].
pub const RT_TRIM_FAST_SYMBOL: &str = "osh_rt_trim_fast";

/// Specialized 3-arg helper for literal prefix trims (`${s#lit}`).
pub const RT_TRIM_LIT_PREFIX_SYMBOL: &str = "osh_rt_trim_lit_prefix";

/// Specialized 3-arg helper for literal suffix trims (`${s%lit}`).
pub const RT_TRIM_LIT_SUFFIX_SYMBOL: &str = "osh_rt_trim_lit_suffix";

/// Imported symbol name emitted for [`osh_mir::MirInst::BytesEq`].
pub const RT_BYTES_EQ_SYMBOL: &str = "osh_rt_bytes_eq";

/// Imported symbol name emitted for [`osh_mir::MirInst::PatternMatch`].
pub const RT_PATTERN_MATCH_SYMBOL: &str = "osh_rt_pattern_match";

/// Imported symbol name emitted for [`osh_mir::MirInst::BytesCopy`].
pub const RT_BYTES_COPY_SYMBOL: &str = "osh_rt_bytes_copy";

/// Imported symbol name emitted for [`osh_mir::MirInst::ArrayGet`].
pub const RT_ARRAY_GET_SYMBOL: &str = "osh_rt_array_get";

/// Imported symbol name emitted for [`osh_mir::MirInst::ArrayGetInt`].
pub const RT_ARRAY_GET_INT_SYMBOL: &str = "osh_rt_array_get_int";

/// Imported symbol name emitted for [`osh_mir::MirInst::ArraySet`].
pub const RT_ARRAY_SET_SYMBOL: &str = "osh_rt_array_set";

/// Imported symbol name emitted for [`osh_mir::MirInst::ArrayCommit`].
pub const RT_ARRAY_COMMIT_SYMBOL: &str = "osh_rt_array_commit";

/// Imported symbol name emitted for [`osh_mir::MirInst::AssocGet`].
pub const RT_ASSOC_GET_SYMBOL: &str = "osh_rt_assoc_get";

/// Imported symbol name emitted for [`osh_mir::MirInst::AssocSet`].
pub const RT_ASSOC_SET_SYMBOL: &str = "osh_rt_assoc_set";

/// Imported symbol name emitted for [`osh_mir::MirInst::AssocExists`].
pub const RT_ASSOC_EXISTS_SYMBOL: &str = "osh_rt_assoc_exists";

/// Imported symbol name emitted for [`osh_mir::MirInst::IntToBytes`].
pub const RT_INT_TO_BYTES_SYMBOL: &str = "osh_rt_int_to_bytes";

/// Imported symbol name emitted for [`osh_mir::MirInst::BytesConcat`].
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
    /// Opaque pointer to the active OS world implementation.
    pub(crate) world_ptr: *mut c_void,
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
    pub const OFFSET_WORLD_PTR: i32 = std::mem::offset_of!(Self, world_ptr) as i32;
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
            world_ptr: std::ptr::null_mut(),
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

/// Executable handle to a compiled native machine-code region.
pub trait CompiledJitEntry: Send + Sync {
    /// Invokes the compiled function with `ctx`.
    ///
    /// # Safety
    ///
    /// Callers must guarantee that for the entire duration of the call:
    /// - `ctx.local_slots_ptr` is non-null, 8-byte aligned, and valid for reads and writes of at
    ///   least [`Self::required_local_slots`] contiguous `u64` entries whenever
    ///   `required_local_slots() > 0`.
    /// - `ctx.pending_signals_ptr` is non-null, 8-byte aligned, and valid for volatile `u64`
    ///   reads whenever the compiled MIR contains safepoints or backedge ticks.
    /// - `ctx.scope_epoch_ptr` is non-null, 8-byte aligned, and valid for `u64` reads whenever
    ///   the compiled MIR contains `GuardEpoch`.
    /// - `ctx.state_ptr` points to a valid, uniquely borrowed runtime bridge matching every
    ///   runtime helper and inline byte-slice load emitted for this entry, with all literal,
    ///   pattern, and [`Self::bytes_local_slots`] slice handles in bounds.
    unsafe fn invoke(&self, ctx: &mut JitExecCtx) -> JitExitCode;

    /// Returns the size of the emitted machine code in bytes (excluding slab padding and stubs).
    fn code_bytes(&self) -> usize;

    /// Returns the minimum number of 64-bit slots required in `ctx.local_slots_ptr`.
    fn required_local_slots(&self) -> usize;

    /// Returns the minimum number of literal entries required in the OSR slice table.
    fn required_literals(&self) -> usize {
        0
    }

    /// Returns the minimum number of pattern entries required in the OSR pattern table.
    fn required_patterns(&self) -> usize {
        0
    }

    /// Returns the local slot indices typed as [`osh_mir::MirTy::Bytes`] in the compiled MIR.
    fn bytes_local_slots(&self) -> &[u16] {
        &[]
    }

    /// Returns `true` when the compiled code synthesizes fresh owned byte strings
    /// (`IntToBytes` / `BytesConcat`) and therefore needs owned scratch storage even without
    /// associative arrays.
    fn produces_owned_bytes(&self) -> bool {
        false
    }
}

impl fmt::Debug for dyn CompiledJitEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledJitEntry")
            .field("code_bytes", &self.code_bytes())
            .field("required_local_slots", &self.required_local_slots())
            .finish()
    }
}

/// Tier-2 native JIT backend seam isolating the shell VM from Forge internals.
pub trait JitBackend: Send + Sync {
    /// Compiles a verified [`MirFunction`] to native code at the requested optimization tier.
    ///
    /// # Errors
    ///
    /// Returns [`JitCompileError`] if MIR verification fails, the function uses an
    /// instruction or type not supported by the JIT, a helper symbol is missing, or
    /// codegen/memory mapping fails.
    fn compile_function(
        &mut self,
        id: MirFuncId,
        mir: &MirFunction,
        opt_tier: JitOptTier,
    ) -> Result<Arc<dyn CompiledJitEntry>, JitCompileError>;

    /// Returns total bytes currently mapped for executable code by this backend.
    fn mapped_bytes(&self) -> usize {
        0
    }

    /// Returns the configured executable code byte budget for this backend.
    fn code_budget_bytes(&self) -> usize {
        usize::MAX
    }

    /// Updates the executable code byte budget for this backend.
    fn set_code_budget_bytes(&mut self, _bytes: usize) {}

    /// Drops any active unsealed/bump-allocation chunk so released handles can `munmap`.
    fn release_active_chunk(&mut self) {}
}
