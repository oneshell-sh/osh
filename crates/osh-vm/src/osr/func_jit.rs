//! Runs hot shell functions natively as a whole.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use osh_core::{ExitStatus, SmallBytes};
use osh_jit_forge::{JitExitCode, JitOptTier};
use osh_mir::MirFuncId;
use osh_state::{FunctionEntry, ShellState};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::osr::analyze::analyze_function;
use crate::osr::func_lower::{DEOPT_FALLBACK_ID, build_func_mir};
use crate::osr::layout::SlotLayout;
use crate::osr::native::{CodeSettings, NativeCode};
use crate::osr::state_bridge::{funcnest_allows_call, settings_allow_native, state_allows_layout};
use crate::osr::{FUNC_CACHE_LOOP_ID, OsrCacheEntry};
use crate::traits::BuiltinDispatcher;
use crate::vm::{ExecCtx, ShellVm};

/// Number of calls before attempting lazy Whole-Function Tier-2 Forge JIT compilation.
pub(crate) const FUNC_JIT_THRESHOLD: u32 = 16;

/// Selects `JitOptTier::Optimizing` for hot whole functions when `osh-jit-forge/opt-o2` is enabled,
/// keeping `JitOptTier::FastOsr` otherwise.
#[inline]
const fn func_opt_tier() -> JitOptTier {
    if osh_jit_forge::OPT_O2_ENABLED {
        JitOptTier::Optimizing
    } else {
        JitOptTier::FastOsr
    }
}

/// Consecutive speculative fallback deopts before marking a function ineligible.
const MAX_DEOPT_STREAK: u32 = 64;

/// Native code of a whole shell function.
#[derive(Debug)]
pub(crate) struct CompiledJitFunc {
    code: NativeCode,
    layout: SlotLayout,
    deopt_streak: AtomicU32,
}

/// Fast-path entry hook called from `exec_simple_cmd`: records the call and runs the
/// function natively via Whole-Function Tier-2 Forge JIT once hot (`>= FUNC_JIT_THRESHOLD`).
pub(crate) fn try_fast_func_dispatch<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    entry: &FunctionEntry,
    args: &[SmallBytes],
    clean_call: bool,
) -> Result<Option<ExitStatus>, VmError> {
    let call_count = entry.record_call();
    if !clean_call || !ctx.vm.jit_enabled || call_count < FUNC_JIT_THRESHOLD {
        return Ok(None);
    }
    let res = ctx
        .vm
        .try_exec_jit_function(entry, args, ctx.state, ctx.world)?;
    if let Some(st) = res {
        ctx.state.last_status = st;
    }
    Ok(res)
}

impl ShellVm {
    /// Returns the number of cached native Whole-Function Forge JIT entries compiled in this VM.
    #[must_use]
    pub fn func_jit_compiled_count(&self) -> usize {
        self.osr_cache
            .values()
            .filter(|e| matches!(e, OsrCacheEntry::CompiledFunc(_)))
            .count()
    }

    /// Attempts to execute `entry` natively via Whole-Function Tier-2 Forge JIT.
    ///
    /// Returns `Ok(Some(status))` when native execution completed (zero `CallFrame` / `ScopeFrame`
    /// allocation), or `Ok(None)` when ineligible or cleanly deoptimized before any state mutation.
    pub(crate) fn try_exec_jit_function<W: OsWorld>(
        &mut self,
        entry: &FunctionEntry,
        args: &[SmallBytes],
        state: &mut ShellState,
        world: &W,
    ) -> Result<Option<ExitStatus>, VmError> {
        if !self.jit_enabled
            || entry.traced
            || entry.trace_local
            || entry.sticky_emulation.is_some()
            || entry.warn_nested_var
            || entry.dialect != state.policy.dialect
            || state.xtrace_local
            || state.func_exit_trap.is_some()
            || !settings_allow_native(state)
            || !funcnest_allows_call(state, 1)
        {
            return Ok(None);
        }

        let settings = CodeSettings::of(state);
        let key = (entry.id, FUNC_CACHE_LOOP_ID);
        let cached = match self.osr_cache.get(&key) {
            Some(OsrCacheEntry::Ineligible | OsrCacheEntry::Compiled(_)) => return Ok(None),
            Some(OsrCacheEntry::CompiledFunc(cached)) if cached.code.settings == settings => {
                Some(Arc::clone(cached))
            }
            Some(OsrCacheEntry::CompiledFunc(_)) | None => None,
        };
        let compiled = match cached {
            Some(compiled) => compiled,
            None => {
                let Some(compiled) = self.compile_jit_function(entry, state, settings) else {
                    self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
                    return Ok(None);
                };
                let compiled = Arc::new(compiled);
                let cached = OsrCacheEntry::CompiledFunc(Arc::clone(&compiled));
                self.osr_cache.insert(key, cached);
                compiled
            }
        };
        let layout = &compiled.layout;

        if !state_allows_layout(state, layout, args.len()) {
            return Ok(None);
        }
        let Some(mut frame) = compiled.code.load(layout, args, state.last_status, state) else {
            return Ok(None);
        };
        let outcome = compiled.code.run(layout, &mut frame, None, state, world);

        if outcome.exit == JitExitCode::Completed && frame.body_ran(layout) {
            compiled.deopt_streak.store(0, Ordering::Relaxed);
            frame.store(layout, state)?;
            (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
            return Ok(Some(frame.status(layout)));
        }
        if outcome.exit == JitExitCode::DeoptScopeEpochChanged
            && outcome.deopt_id == DEOPT_FALLBACK_ID
            && compiled.deopt_streak.fetch_add(1, Ordering::Relaxed) + 1 >= MAX_DEOPT_STREAK
        {
            self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
        }
        Ok(None)
    }

    fn compile_jit_function(
        &mut self,
        entry: &FunctionEntry,
        state: &ShellState,
        settings: CodeSettings,
    ) -> Option<CompiledJitFunc> {
        let hir = entry.try_hir().ok()?;
        let plan = analyze_function(hir, entry.root, state)?;
        let array_base = settings.array_base;
        let (mir, layout) = build_func_mir(hir, &plan, entry.name, hir.dialect, array_base)?;
        let id = MirFuncId(entry.id as u32);
        Some(CompiledJitFunc {
            code: NativeCode::compile(self, id, mir, &layout, settings, func_opt_tier())?,
            layout,
            deopt_streak: AtomicU32::new(0),
        })
    }
}
