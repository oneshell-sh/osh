//! Shared Tier-2 JIT runtime, function/loop slot lifecycle, budget flush, and error circuit breaker.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use osh_jit::mir::{MirFuncId, MirFunction};
use osh_jit::{CompiledCode, ForgeJitBackend, JitCompileError, JitFaultHook, JitOptTier};
use osh_state::FuncTable;
use rustc_hash::FxHashMap;

use crate::osr::CompiledOsrLoop;
use crate::osr::func_jit::CompiledJitFunc;

/// Consecutive backend/codegen/OS failures before tripping the compile error circuit breaker.
const ERROR_CIRCUIT_BREAKER_LIMIT: u32 = 16;

/// Live OSR slot list length threshold before compacting dropped `Weak` handles.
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

/// Per-loop hotness counter and cached OSR slot owned by a [`crate::BytecodeChunk`].
#[derive(Debug)]
pub(crate) struct LoopRuntimeSlot {
    pub(crate) hotness: AtomicU32,
    pub(crate) osr: Arc<Mutex<Option<OsrLoopSlot>>>,
}

/// Allocates one [`LoopRuntimeSlot`] per loop in a bytecode chunk.
#[must_use]
pub(crate) fn alloc_loop_slots(count: usize) -> Arc<[LoopRuntimeSlot]> {
    (0..count)
        .map(|_| LoopRuntimeSlot {
            hotness: AtomicU32::new(0),
            osr: Arc::new(Mutex::new(None)),
        })
        .collect()
}

/// Cached OSR loop compilation state stored directly in `BytecodeChunk::loop_slots`.
#[derive(Clone, Debug)]
pub(crate) enum OsrLoopSlot {
    Ineligible,
    Compiled(Arc<CompiledOsrLoop>),
}

/// Cached Whole-Function JIT compilation state keyed by `FunctionEntry::id`.
#[derive(Clone, Debug)]
pub(crate) enum FuncJitSlot {
    Ineligible,
    Compiled(Arc<CompiledJitFunc>),
}

/// Registration target cleared on budget exhaustion.
pub(crate) enum JitSlotTarget {
    Osr(Weak<Mutex<Option<OsrLoopSlot>>>),
    Func,
}

struct ColdCompiler {
    backend: Option<ForgeJitBackend>,
    live_osr_slots: Vec<Weak<Mutex<Option<OsrLoopSlot>>>>,
    pending_fault_hook: Option<JitFaultHook>,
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
    has_func_slots: AtomicBool,
    func_cache_epoch: AtomicU64,
    last_func_epoch: AtomicU64,
    func_slots: Mutex<FxHashMap<u64, (osh_core::Symbol, FuncJitSlot)>>,
    compiler: Mutex<ColdCompiler>,
}

/// Session-wide Tier-2 JIT runtime with cold-path `Mutex` synchronization and
/// lock-free per-VM function cache epochs on hot hits.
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
            has_func_slots: AtomicBool::new(false),
            func_cache_epoch: AtomicU64::new(0),
            last_func_epoch: AtomicU64::new(0),
            func_slots: Mutex::new(FxHashMap::default()),
            compiler: Mutex::new(ColdCompiler {
                backend: None,
                live_osr_slots: Vec::new(),
                pending_fault_hook: None,
            }),
        }))
    }

    /// Creates an enabled runtime backed by a pre-initialized [`ForgeJitBackend`].
    #[must_use]
    pub fn with_backend(backend: ForgeJitBackend) -> Self {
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
            has_func_slots: AtomicBool::new(false),
            func_cache_epoch: AtomicU64::new(0),
            last_func_epoch: AtomicU64::new(0),
            func_slots: Mutex::new(FxHashMap::default()),
            compiler: Mutex::new(ColdCompiler {
                backend: Some(backend),
                live_osr_slots: Vec::new(),
                pending_fault_hook: None,
            }),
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

    /// Returns `true` when a [`ForgeJitBackend`] has been initialized or attached.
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

    /// Returns the monotonic epoch incremented on every `func_slots` mutation.
    #[inline]
    #[must_use]
    pub(crate) fn func_cache_epoch(&self) -> u64 {
        self.0.func_cache_epoch.load(Ordering::Acquire)
    }

    /// Returns `true` if `func_id` currently has a compiled JIT entry stored.
    #[must_use]
    pub fn has_compiled_func(&self, func_id: u64) -> bool {
        self.0
            .func_slots
            .lock()
            .is_ok_and(|map| matches!(map.get(&func_id), Some((_, FuncJitSlot::Compiled(_)))))
    }

    /// Overrides the executable code byte budget on the backend (and future lazy init).
    pub fn set_code_budget_bytes(&self, bytes: usize) {
        self.0.code_budget_override.store(bytes, Ordering::Release);
        if let Ok(mut compiler) = self.0.compiler.lock()
            && let Some(backend) = compiler.backend.as_mut()
        {
            backend.set_code_budget_bytes(bytes);
        }
    }

    /// Installs or clears a fault-injection hook on the backend (and future lazy init).
    pub fn set_fault_hook(&self, hook: Option<JitFaultHook>) {
        if let Ok(mut compiler) = self.0.compiler.lock() {
            if let Some(backend) = compiler.backend.as_mut() {
                backend.set_fault_hook(hook.clone());
            }
            compiler.pending_fault_hook = hook;
        }
    }

    /// Updates an OSR loop slot and keeps `osr_compiled` exact.
    pub(crate) fn store_osr_slot(&self, slot: &Mutex<Option<OsrLoopSlot>>, next: OsrLoopSlot) {
        let is_compiled = matches!(next, OsrLoopSlot::Compiled(_));
        let Ok(mut guard) = slot.lock() else {
            return;
        };
        let was_compiled = matches!(guard.as_ref(), Some(OsrLoopSlot::Compiled(_)));
        *guard = Some(next);
        match (was_compiled, is_compiled) {
            (false, true) => {
                self.0.osr_compiled.fetch_add(1, Ordering::Relaxed);
            }
            (true, false) => sub_saturating(&self.0.osr_compiled, 1),
            _ => {}
        }
    }

    /// Loads a whole-function JIT slot by `FunctionEntry::id`.
    pub(crate) fn load_func_slot(&self, func_id: u64) -> Option<FuncJitSlot> {
        self.0
            .func_slots
            .lock()
            .ok()
            .and_then(|map| map.get(&func_id).map(|(_, slot)| slot.clone()))
    }

    /// Updates a whole-function JIT slot keyed by `FunctionEntry::id` and keeps
    /// `func_compiled` exact.
    pub(crate) fn store_func_slot(&self, func_id: u64, name: osh_core::Symbol, next: FuncJitSlot) {
        let is_compiled = matches!(next, FuncJitSlot::Compiled(_));
        let Ok(mut map) = self.0.func_slots.lock() else {
            return;
        };
        let prev = map.insert(func_id, (name, next));
        let was_compiled = matches!(prev, Some((_, FuncJitSlot::Compiled(_))));
        match (was_compiled, is_compiled) {
            (false, true) => {
                self.0.func_compiled.fetch_add(1, Ordering::Relaxed);
            }
            (true, false) => sub_saturating(&self.0.func_compiled, 1),
            _ => {}
        }
        self.0
            .has_func_slots
            .store(!map.is_empty(), Ordering::Release);
        self.0.func_cache_epoch.fetch_add(1, Ordering::Release);
    }

    /// Clears a whole-function JIT slot by `FunctionEntry::id`.
    pub(crate) fn clear_func_slot(&self, func_id: u64) {
        let Ok(mut map) = self.0.func_slots.lock() else {
            return;
        };
        if matches!(map.remove(&func_id), Some((_, FuncJitSlot::Compiled(_)))) {
            sub_saturating(&self.0.func_compiled, 1);
        }
        self.0
            .has_func_slots
            .store(!map.is_empty(), Ordering::Release);
        self.0.func_cache_epoch.fetch_add(1, Ordering::Release);
    }

    /// Drops compiled whole-function entries for functions removed or redefined in `functions`.
    pub(crate) fn prune_stale_funcs(&self, functions: &FuncTable) {
        if !self.0.has_func_slots.load(Ordering::Acquire) {
            return;
        }
        let inv_epoch = functions.invalidation_epoch();
        if self.0.last_func_epoch.load(Ordering::Acquire) == inv_epoch {
            return;
        }
        let Ok(mut map) = self.0.func_slots.lock() else {
            return;
        };
        let mut removed_compiled = 0usize;
        let mut changed = false;
        map.retain(|&id, (name, slot)| {
            let alive = functions.get(*name).is_some_and(|entry| entry.id == id);
            if !alive {
                changed = true;
                if matches!(slot, FuncJitSlot::Compiled(_)) {
                    removed_compiled += 1;
                }
            }
            alive
        });
        self.0.last_func_epoch.store(inv_epoch, Ordering::Release);
        if changed {
            if removed_compiled > 0 {
                sub_saturating(&self.0.func_compiled, removed_compiled);
            }
            self.0
                .has_func_slots
                .store(!map.is_empty(), Ordering::Release);
            self.0.func_cache_epoch.fetch_add(1, Ordering::Release);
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
    ) -> Result<Option<Arc<CompiledCode>>, JitCompileError> {
        let Ok(mut compiler) = self.0.compiler.lock() else {
            return Ok(None);
        };
        let Some(backend) = compiler.backend.as_mut() else {
            return Ok(None);
        };
        let budget = self.0.code_budget_override.load(Ordering::Acquire);
        if budget != usize::MAX {
            backend.set_code_budget_bytes(budget);
        }
        let res = backend.compile_function(id, mir, tier).map(Some);
        self.0
            .mapped_bytes_snapshot
            .store(backend.mapped_bytes(), Ordering::Release);
        res
    }

    /// Compiles `mir` with lazy backend init, exec-memory gating, budget flush+retry, and error
    /// circuit breaking. Registers `slot` inside the same lock when compilation succeeds.
    pub(crate) fn compile_with_budget_retry(
        &self,
        id: MirFuncId,
        mir: &MirFunction,
        tier: JitOptTier,
        slot: Option<JitSlotTarget>,
    ) -> Option<Arc<CompiledCode>> {
        if !self.is_enabled() {
            return None;
        }
        let mut compiler = self.0.compiler.lock().ok()?;

        if compiler.backend.is_none() {
            match ForgeJitBackend::new_with_runtime() {
                Ok(mut backend) => {
                    let budget = self.0.code_budget_override.load(Ordering::Acquire);
                    if budget != usize::MAX {
                        backend.set_code_budget_bytes(budget);
                    }
                    if let Some(hook) = compiler.pending_fault_hook.clone() {
                        backend.set_fault_hook(Some(hook));
                    }
                    compiler.backend = Some(backend);
                    self.0.has_backend.store(true, Ordering::Release);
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
                && let Some(backend) = compiler.backend.as_mut()
            {
                backend.set_code_budget_bytes(budget);
            }
        }

        let res = compiler.backend.as_mut()?.compile_function(id, mir, tier);
        let compiled = match res {
            Ok(entry) => entry,
            Err(err) if err.is_exec_mem_denied() => {
                self.0
                    .disable_reason
                    .store(JitDisableReason::ExecMemDenied as u8, Ordering::Release);
                self.snapshot_backend(&compiler);
                return None;
            }
            Err(JitCompileError::BudgetExhausted { .. }) => {
                self.flush_locked(&mut compiler);
                let retry_res = compiler.backend.as_mut()?.compile_function(id, mir, tier);
                match retry_res {
                    Ok(entry) => entry,
                    Err(err) if err.is_exec_mem_denied() => {
                        self.0
                            .disable_reason
                            .store(JitDisableReason::ExecMemDenied as u8, Ordering::Release);
                        self.snapshot_backend(&compiler);
                        return None;
                    }
                    Err(err) => {
                        self.record_compile_error(&err);
                        self.snapshot_backend(&compiler);
                        return None;
                    }
                }
            }
            Err(err) => {
                self.record_compile_error(&err);
                self.snapshot_backend(&compiler);
                return None;
            }
        };

        self.0.consecutive_errors.store(0, Ordering::Relaxed);
        if let Some(JitSlotTarget::Osr(weak)) = slot {
            if compiler.live_osr_slots.len() >= SLOT_COMPACT_THRESHOLD
                && compiler.live_osr_slots.len() == compiler.live_osr_slots.capacity()
            {
                compiler.live_osr_slots.retain(|w| w.strong_count() > 0);
            }
            compiler.live_osr_slots.push(weak);
        }
        self.snapshot_backend(&compiler);
        Some(compiled)
    }

    /// Flushes all live JIT slots and releases the active code chunk.
    pub fn flush_code_cache(&self) {
        if let Ok(mut compiler) = self.0.compiler.lock() {
            self.flush_locked(&mut compiler);
            self.snapshot_backend(&compiler);
        }
    }

    fn flush_locked(&self, compiler: &mut ColdCompiler) {
        let mut cleared_osr = 0usize;
        for weak in compiler.live_osr_slots.drain(..) {
            if let Some(slot) = weak.upgrade()
                && let Ok(mut guard) = slot.lock()
                && matches!(guard.take(), Some(OsrLoopSlot::Compiled(_)))
            {
                cleared_osr += 1;
            }
        }
        if cleared_osr > 0 {
            sub_saturating(&self.0.osr_compiled, cleared_osr);
        }

        if let Ok(mut map) = self.0.func_slots.lock() {
            let cleared_func = map
                .values()
                .filter(|(_, s)| matches!(s, FuncJitSlot::Compiled(_)))
                .count();
            map.clear();
            if cleared_func > 0 {
                sub_saturating(&self.0.func_compiled, cleared_func);
            }
            self.0.has_func_slots.store(false, Ordering::Release);
            self.0.func_cache_epoch.fetch_add(1, Ordering::Release);
        }

        if let Some(backend) = compiler.backend.as_mut() {
            backend.release_active_chunk();
        }
        self.0.flush_count.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn snapshot_backend(&self, compiler: &ColdCompiler) {
        let (has_backend, mapped) = match &compiler.backend {
            Some(backend) => (true, backend.mapped_bytes()),
            None => (false, 0),
        };
        self.0.has_backend.store(has_backend, Ordering::Release);
        self.0
            .mapped_bytes_snapshot
            .store(mapped, Ordering::Release);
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
