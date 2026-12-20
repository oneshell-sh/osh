//! Lock-free shared Tier-2 JIT runtime, slot lifecycle, budget flush, and error circuit breaker.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use arc_swap::ArcSwapOption;
use osh_jit_forge::{CompiledJitEntry, ForgeJitBackend, JitBackend, JitCompileError, JitOptTier};
use osh_mir::{MirFuncId, MirFunction};
use osh_state::OpaqueJitValue;

use crate::osr::CompiledOsrLoop;
use crate::osr::func_jit::CompiledJitFunc;

/// Consecutive backend/codegen/OS failures before tripping the compile error circuit breaker.
const ERROR_CIRCUIT_BREAKER_LIMIT: u32 = 16;

/// Live slot list length threshold before compacting dropped `Weak` handles.
const SLOT_COMPACT_THRESHOLD: usize = 256;

/// Reason Tier-2 JIT compilation is currently disabled on a [`SharedJitRuntime`].
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum JitDisableReason {
    UserDisabled = 1,
    UnsupportedTarget = 2,
    ExecMemDenied = 3,
    CompileErrorCircuitBreaker = 4,
}

impl JitDisableReason {
    /// Decodes a raw atomic tag (`0` means enabled).
    #[inline]
    #[must_use]
    pub const fn from_u8(val: u8) -> Option<Self> {
        match val {
            1 => Some(Self::UserDisabled),
            2 => Some(Self::UnsupportedTarget),
            3 => Some(Self::ExecMemDenied),
            4 => Some(Self::CompileErrorCircuitBreaker),
            _ => None,
        }
    }
}

/// Per-loop hotness counter and lock-free OSR slot owned by a [`crate::BytecodeChunk`].
#[derive(Debug)]
pub(crate) struct LoopRuntimeSlot {
    pub(crate) hotness: AtomicU32,
    pub(crate) osr: Arc<ArcSwapOption<OsrLoopSlot>>,
}

/// Allocates one [`LoopRuntimeSlot`] per loop in a bytecode chunk.
#[must_use]
pub(crate) fn alloc_loop_slots(count: usize) -> Arc<[LoopRuntimeSlot]> {
    (0..count)
        .map(|_| LoopRuntimeSlot {
            hotness: AtomicU32::new(0),
            osr: Arc::new(ArcSwapOption::empty()),
        })
        .collect()
}

/// Cached OSR loop compilation state stored directly in `BytecodeChunk::loop_slots`.
#[derive(Debug)]
pub(crate) enum OsrLoopSlot {
    Ineligible,
    Compiled(Arc<CompiledOsrLoop>),
}

/// Cached Whole-Function JIT compilation state stored inside `FunctionEntry::jit_slot`.
#[derive(Debug)]
pub(crate) enum FuncJitSlot {
    Ineligible,
    Compiled(Arc<CompiledJitFunc>),
}

#[inline]
pub(crate) fn wrap_func_slot(slot: FuncJitSlot) -> Arc<OpaqueJitValue> {
    Arc::new(OpaqueJitValue(Arc::new(slot)))
}

#[inline]
pub(crate) fn read_func_slot(val: &OpaqueJitValue) -> Option<&FuncJitSlot> {
    val.0.downcast_ref::<FuncJitSlot>()
}

/// Outcome returned when clearing a registered live JIT slot during a budget flush.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ClearedKind {
    None,
    Osr,
    Func,
}

/// Weak handle to a registered live JIT slot cleared on budget exhaustion.
pub(crate) enum WeakJitSlot {
    Osr(Weak<ArcSwapOption<OsrLoopSlot>>),
    Func(Weak<ArcSwapOption<OpaqueJitValue>>),
}

impl WeakJitSlot {
    #[inline]
    fn is_alive(&self) -> bool {
        match self {
            Self::Osr(w) => w.strong_count() > 0,
            Self::Func(w) => w.strong_count() > 0,
        }
    }

    fn clear_and_kind(&self) -> ClearedKind {
        match self {
            Self::Osr(w) => match w.upgrade().and_then(|s| s.swap(None)).as_deref() {
                Some(OsrLoopSlot::Compiled(_)) => ClearedKind::Osr,
                _ => ClearedKind::None,
            },
            Self::Func(w) => match w
                .upgrade()
                .and_then(|s| s.swap(None))
                .as_deref()
                .and_then(read_func_slot)
            {
                Some(FuncJitSlot::Compiled(_)) => ClearedKind::Func,
                _ => ClearedKind::None,
            },
        }
    }
}

struct ColdCompiler {
    backend: Option<Box<dyn JitBackend>>,
    live_slots: Vec<WeakJitSlot>,
}

struct JitRuntimeInner {
    disable_reason: AtomicU8,
    consecutive_errors: AtomicU32,
    osr_compiled: AtomicUsize,
    func_compiled: AtomicUsize,
    flush_count: AtomicU64,
    mapped_bytes_snapshot: AtomicUsize,
    code_budget_override: AtomicUsize,
    has_backend: AtomicBool,
    compiler: ArcSwapOption<ColdCompiler>,
}

struct CompilerCheckout<'a> {
    inner: &'a JitRuntimeInner,
    compiler: Option<ColdCompiler>,
}

impl<'a> CompilerCheckout<'a> {
    fn acquire(inner: &'a JitRuntimeInner) -> Option<Self> {
        let arc = inner.compiler.swap(None)?;
        match Arc::try_unwrap(arc) {
            Ok(compiler) => Some(Self {
                inner,
                compiler: Some(compiler),
            }),
            Err(shared) => {
                inner.compiler.store(Some(shared));
                None
            }
        }
    }

    fn get_mut(&mut self) -> Option<&mut ColdCompiler> {
        self.compiler.as_mut()
    }
}

impl Drop for CompilerCheckout<'_> {
    fn drop(&mut self) {
        if let Some(compiler) = self.compiler.take() {
            let (has_backend, mapped) = match &compiler.backend {
                Some(backend) => (true, backend.mapped_bytes()),
                None => (false, 0),
            };
            self.inner.has_backend.store(has_backend, Ordering::Release);
            self.inner
                .mapped_bytes_snapshot
                .store(mapped, Ordering::Release);
            self.inner.compiler.store(Some(Arc::new(compiler)));
        }
    }
}

/// Lock-free, session-wide Tier-2 JIT runtime with zero `Mutex` usage.
#[derive(Clone)]
pub struct SharedJitRuntime(Arc<JitRuntimeInner>);

impl fmt::Debug for SharedJitRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedJitRuntime")
            .field("enabled", &self.is_enabled())
            .field("disable_reason", &self.disable_reason())
            .field("has_backend", &self.has_jit())
            .field("osr_compiled", &self.osr_compiled_count())
            .field("func_compiled", &self.func_jit_compiled_count())
            .field("mapped_bytes", &self.mapped_bytes())
            .field("flush_count", &self.flush_count())
            .finish()
    }
}

impl Default for SharedJitRuntime {
    fn default() -> Self {
        Self::new(true)
    }
}

impl SharedJitRuntime {
    /// Creates a runtime with lazy Forge JIT initialization.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        let reason = if enabled {
            0
        } else {
            JitDisableReason::UserDisabled as u8
        };
        Self(Arc::new(JitRuntimeInner {
            disable_reason: AtomicU8::new(reason),
            consecutive_errors: AtomicU32::new(0),
            osr_compiled: AtomicUsize::new(0),
            func_compiled: AtomicUsize::new(0),
            flush_count: AtomicU64::new(0),
            mapped_bytes_snapshot: AtomicUsize::new(0),
            code_budget_override: AtomicUsize::new(usize::MAX),
            has_backend: AtomicBool::new(false),
            compiler: ArcSwapOption::from(Some(Arc::new(ColdCompiler {
                backend: None,
                live_slots: Vec::new(),
            }))),
        }))
    }

    /// Creates an enabled runtime backed by a pre-initialized [`JitBackend`].
    #[must_use]
    pub fn with_backend(backend: Box<dyn JitBackend>) -> Self {
        let mapped = backend.mapped_bytes();
        Self(Arc::new(JitRuntimeInner {
            disable_reason: AtomicU8::new(0),
            consecutive_errors: AtomicU32::new(0),
            osr_compiled: AtomicUsize::new(0),
            func_compiled: AtomicUsize::new(0),
            flush_count: AtomicU64::new(0),
            mapped_bytes_snapshot: AtomicUsize::new(mapped),
            code_budget_override: AtomicUsize::new(usize::MAX),
            has_backend: AtomicBool::new(true),
            compiler: ArcSwapOption::from(Some(Arc::new(ColdCompiler {
                backend: Some(backend),
                live_slots: Vec::new(),
            }))),
        }))
    }

    /// Returns `true` when Tier-2 JIT compilation is currently permitted.
    #[inline]
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.0.disable_reason.load(Ordering::Acquire) == 0
    }

    /// Returns the reason JIT is disabled, or `None` if enabled.
    #[inline]
    #[must_use]
    pub fn disable_reason(&self) -> Option<JitDisableReason> {
        JitDisableReason::from_u8(self.0.disable_reason.load(Ordering::Acquire))
    }

    /// Toggles user-level JIT enablement without clearing OS/circuit-breaker disables.
    #[inline]
    pub fn set_enabled(&self, enabled: bool) {
        if enabled {
            let _ = self.0.disable_reason.compare_exchange(
                JitDisableReason::UserDisabled as u8,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        } else {
            let _ = self.0.disable_reason.compare_exchange(
                0,
                JitDisableReason::UserDisabled as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    /// Returns `true` when a [`JitBackend`] has been initialized or attached.
    #[inline]
    #[must_use]
    pub fn has_jit(&self) -> bool {
        self.0.has_backend.load(Ordering::Acquire)
    }

    /// Returns the number of live compiled OSR loop entries tracked by this runtime.
    #[inline]
    #[must_use]
    pub fn osr_compiled_count(&self) -> usize {
        self.0.osr_compiled.load(Ordering::Relaxed)
    }

    /// Returns the number of live compiled whole-function entries tracked by this runtime.
    #[inline]
    #[must_use]
    pub fn func_jit_compiled_count(&self) -> usize {
        self.0.func_compiled.load(Ordering::Relaxed)
    }

    /// Returns the latest snapshot of executable bytes mapped by the backend.
    #[inline]
    #[must_use]
    pub fn mapped_bytes(&self) -> usize {
        self.0.mapped_bytes_snapshot.load(Ordering::Acquire)
    }

    /// Returns how many times a budget-exhausted flush and retry has occurred.
    #[inline]
    #[must_use]
    pub fn flush_count(&self) -> u64 {
        self.0.flush_count.load(Ordering::Relaxed)
    }

    /// Overrides the executable code byte budget on the backend (and future lazy init).
    pub fn set_code_budget_bytes(&self, bytes: usize) {
        self.0.code_budget_override.store(bytes, Ordering::Release);
        if let Some(mut checkout) = CompilerCheckout::acquire(&self.0)
            && let Some(compiler) = checkout.get_mut()
            && let Some(backend) = compiler.backend.as_deref_mut()
        {
            backend.set_code_budget_bytes(bytes);
        }
    }

    /// Atomically updates an OSR loop slot and keeps `osr_compiled` exact.
    pub(crate) fn store_osr_slot(&self, slot: &ArcSwapOption<OsrLoopSlot>, next: OsrLoopSlot) {
        let is_compiled = matches!(next, OsrLoopSlot::Compiled(_));
        let prev = slot.swap(Some(Arc::new(next)));
        let was_compiled = matches!(prev.as_deref(), Some(OsrLoopSlot::Compiled(_)));
        match (was_compiled, is_compiled) {
            (false, true) => {
                self.0.osr_compiled.fetch_add(1, Ordering::Relaxed);
            }
            (true, false) => sub_saturating(&self.0.osr_compiled, 1),
            _ => {}
        }
    }

    /// Atomically updates a function JIT slot and keeps `func_compiled` exact.
    pub(crate) fn store_func_slot(&self, slot: &ArcSwapOption<OpaqueJitValue>, next: FuncJitSlot) {
        let is_compiled = matches!(next, FuncJitSlot::Compiled(_));
        let prev = slot.swap(Some(wrap_func_slot(next)));
        let was_compiled = matches!(
            prev.as_deref().and_then(read_func_slot),
            Some(FuncJitSlot::Compiled(_))
        );
        match (was_compiled, is_compiled) {
            (false, true) => {
                self.0.func_compiled.fetch_add(1, Ordering::Relaxed);
            }
            (true, false) => sub_saturating(&self.0.func_compiled, 1),
            _ => {}
        }
    }

    /// Clears a function JIT slot and decrements `func_compiled` if it held a compiled entry.
    pub(crate) fn clear_func_slot(&self, slot: &ArcSwapOption<OpaqueJitValue>) {
        if matches!(
            slot.swap(None).as_deref().and_then(read_func_slot),
            Some(FuncJitSlot::Compiled(_))
        ) {
            sub_saturating(&self.0.func_compiled, 1);
        }
    }

    /// Compiles `mir` directly through the attached backend (without lazy init).
    ///
    /// # Errors
    /// Returns [`JitCompileError`] on backend failure, or `Ok(None)` when no backend is attached.
    pub(crate) fn compile_direct(
        &self,
        id: MirFuncId,
        mir: &MirFunction,
        tier: JitOptTier,
    ) -> Result<Option<Arc<dyn CompiledJitEntry>>, JitCompileError> {
        let Some(mut checkout) = CompilerCheckout::acquire(&self.0) else {
            return Ok(None);
        };
        let Some(compiler) = checkout.get_mut() else {
            return Ok(None);
        };
        let Some(backend) = compiler.backend.as_deref_mut() else {
            return Ok(None);
        };
        let budget = self.0.code_budget_override.load(Ordering::Acquire);
        if budget != usize::MAX {
            backend.set_code_budget_bytes(budget);
        }
        backend.compile_function(id, mir, tier).map(Some)
    }

    /// Compiles `mir` with lazy backend init, exec-memory gating, budget flush+retry, and error
    /// circuit breaking. Registers `slot` inside the same checkout when compilation succeeds.
    pub(crate) fn compile_with_budget_retry(
        &self,
        id: MirFuncId,
        mir: &MirFunction,
        tier: JitOptTier,
        slot: Option<WeakJitSlot>,
    ) -> Option<Arc<dyn CompiledJitEntry>> {
        if !self.is_enabled() {
            return None;
        }
        let mut checkout = CompilerCheckout::acquire(&self.0)?;
        let compiler = checkout.get_mut()?;

        if compiler.backend.is_none() {
            match ForgeJitBackend::new_with_runtime() {
                Ok(mut backend) => {
                    let budget = self.0.code_budget_override.load(Ordering::Acquire);
                    if budget != usize::MAX {
                        backend.set_code_budget_bytes(budget);
                    }
                    compiler.backend = Some(Box::new(backend));
                }
                Err(err) => {
                    let reason = if err.is_exec_mem_denied() {
                        JitDisableReason::ExecMemDenied
                    } else {
                        JitDisableReason::UnsupportedTarget
                    };
                    self.0.disable_reason.store(reason as u8, Ordering::Release);
                    return None;
                }
            }
        } else {
            let budget = self.0.code_budget_override.load(Ordering::Acquire);
            if budget != usize::MAX
                && let Some(backend) = compiler.backend.as_deref_mut()
            {
                backend.set_code_budget_bytes(budget);
            }
        }

        let res = {
            let backend = compiler.backend.as_deref_mut()?;
            backend.compile_function(id, mir, tier)
        };
        let compiled = match res {
            Ok(entry) => entry,
            Err(err) if err.is_exec_mem_denied() => {
                self.0
                    .disable_reason
                    .store(JitDisableReason::ExecMemDenied as u8, Ordering::Release);
                return None;
            }
            Err(JitCompileError::BudgetExhausted { .. }) => {
                self.flush_checked_out(compiler);
                let retry_res = compiler
                    .backend
                    .as_deref_mut()?
                    .compile_function(id, mir, tier);
                match retry_res {
                    Ok(entry) => entry,
                    Err(err) if err.is_exec_mem_denied() => {
                        self.0
                            .disable_reason
                            .store(JitDisableReason::ExecMemDenied as u8, Ordering::Release);
                        return None;
                    }
                    Err(err) => {
                        self.record_compile_error(&err);
                        return None;
                    }
                }
            }
            Err(err) => {
                self.record_compile_error(&err);
                return None;
            }
        };

        self.0.consecutive_errors.store(0, Ordering::Relaxed);
        if let Some(weak) = slot {
            if compiler.live_slots.len() >= SLOT_COMPACT_THRESHOLD
                && compiler.live_slots.len() == compiler.live_slots.capacity()
            {
                compiler.live_slots.retain(WeakJitSlot::is_alive);
            }
            compiler.live_slots.push(weak);
        }
        Some(compiled)
    }

    /// Flushes all live JIT slots and releases the active code chunk.
    pub fn flush_code_cache(&self) {
        if let Some(mut checkout) = CompilerCheckout::acquire(&self.0)
            && let Some(compiler) = checkout.compiler.as_mut()
        {
            self.flush_checked_out(compiler);
        }
    }

    fn flush_checked_out(&self, compiler: &mut ColdCompiler) {
        let mut cleared_osr = 0usize;
        let mut cleared_func = 0usize;
        for weak in compiler.live_slots.drain(..) {
            match weak.clear_and_kind() {
                ClearedKind::None => {}
                ClearedKind::Osr => cleared_osr += 1,
                ClearedKind::Func => cleared_func += 1,
            }
        }
        if cleared_osr > 0 {
            sub_saturating(&self.0.osr_compiled, cleared_osr);
        }
        if cleared_func > 0 {
            sub_saturating(&self.0.func_compiled, cleared_func);
        }
        if let Some(backend) = compiler.backend.as_deref_mut() {
            backend.release_active_chunk();
        }
        self.0.flush_count.fetch_add(1, Ordering::Relaxed);
    }

    fn record_compile_error(&self, err: &JitCompileError) {
        if is_backend_failure(err) {
            let errors = self.0.consecutive_errors.fetch_add(1, Ordering::Relaxed) + 1;
            if errors >= ERROR_CIRCUIT_BREAKER_LIMIT {
                let _ = self.0.disable_reason.compare_exchange(
                    0,
                    JitDisableReason::CompileErrorCircuitBreaker as u8,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }
}

#[inline]
const fn is_backend_failure(err: &JitCompileError) -> bool {
    matches!(
        err,
        JitCompileError::MmapFailed { .. }
            | JitCompileError::MprotectFailed { .. }
            | JitCompileError::Codegen(_)
            | JitCompileError::ForgeVerify(_)
            | JitCompileError::Relocation { .. }
            | JitCompileError::UnresolvedSymbol { .. }
            | JitCompileError::LayoutOverflow(_)
    )
}

#[inline]
fn sub_saturating(counter: &AtomicUsize, amount: usize) {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(amount);
        match counter.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}
