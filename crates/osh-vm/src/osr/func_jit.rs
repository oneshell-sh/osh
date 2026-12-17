//! Whole-Function Tier-2 Forge JIT driver, cache, and transactional state bridge.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use osh_core::{ArrayBase, ExitStatus, NulPolicy, SmallBytes};
use osh_hir::AssignScope;
use osh_jit_forge::{
    CompiledJitEntry, JitExitCode, JitOptTier, OsrGlobMatcher, OsrPatternSlot, OsrRuntimeEnv,
    invoke_osr_ext, is_fast_trim_pattern,
};
use osh_mir::{MirFuncId, optimize_mir};
use osh_pattern::{
    Pattern, PatternCompileFlags, PatternEnv, PatternOpts, compile_pattern_bytes_full,
};
use osh_state::{
    FunctionEntry, HotOptions, ScopeCell, ScopeKind, ShellState, TrapTrigger, Value, VarFlags,
};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::arith::ArithVal;
use crate::arith::parse::parse_zsh_number;
use crate::error::VmError;
use crate::osr::func_analyze::analyze_jit_function;
use crate::osr::func_lower::{DEOPT_FALLBACK_ID, FuncSlotLayout, build_func_mir};
use crate::osr::func_plan::{FuncBytesOrigin, FuncIntOrigin};
use crate::osr::state_bridge::locate_plain_slot;
use crate::osr::{FUNC_CACHE_LOOP_ID, OsrCacheEntry};
use crate::traits::BuiltinDispatcher;
use crate::vm::{ExecCtx, ShellVm};

/// Number of calls before attempting lazy Whole-Function Tier-2 Forge JIT compilation.
pub(crate) const FUNC_JIT_THRESHOLD: u32 = 16;

/// Consecutive speculative fallback deopts before marking a function ineligible.
const MAX_DEOPT_STREAK: u32 = 64;

const FUNC_FORMAT_FLAGS: VarFlags = VarFlags::LEFT_JUSTIFY
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL);

/// Compiled native Whole-Function JIT entry paired with its slot layout and precompiled patterns.
#[derive(Debug)]
pub(crate) struct CompiledJitFunc {
    entry: Arc<dyn CompiledJitEntry>,
    layout: FuncSlotLayout,
    literals: Vec<SmallBytes>,
    patterns: Vec<OsrPatternSlot>,
    match_patterns: Vec<Option<Pattern>>,
    pattern_opts: PatternOpts,
    sh_glob: bool,
    glob_subst: bool,
    array_base: ArrayBase,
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
            || entry.sticky_emulation.is_some()
            || entry.warn_nested_var
            || entry.dialect != state.policy.dialect
            || !fast_entry_allows_func_jit(state)
        {
            return Ok(None);
        }

        let current_opts = PatternOpts {
            extended_glob: state.syntax.extended_glob,
            ksh_glob: state.syntax.ksh_glob,
            nocase: state.policy.glob_nocase,
        };
        let cur_sh_glob = state.syntax.sh_glob;
        let cur_glob_subst = state.policy.glob_on_expansion;
        let cur_array_base = state.policy.array_base;

        let key = (entry.id, FUNC_CACHE_LOOP_ID);
        let needs_compile = match self.osr_cache.get(&key) {
            None => true,
            Some(OsrCacheEntry::Ineligible) => return Ok(None),
            Some(OsrCacheEntry::CompiledFunc(cached)) => {
                cached.pattern_opts != current_opts
                    || cached.sh_glob != cur_sh_glob
                    || cached.glob_subst != cur_glob_subst
                    || cached.array_base != cur_array_base
            }
            Some(OsrCacheEntry::Compiled(_)) => return Ok(None),
        };

        if needs_compile {
            match self.compile_jit_function(entry, state, current_opts) {
                Some(compiled) => {
                    self.osr_cache
                        .insert(key, OsrCacheEntry::CompiledFunc(Arc::new(compiled)));
                }
                None => {
                    self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
                    return Ok(None);
                }
            }
        }

        let compiled = match self.osr_cache.get(&key) {
            Some(OsrCacheEntry::CompiledFunc(c)) => Arc::clone(c),
            _ => return Ok(None),
        };

        if !state_allows_func_jit(state, &compiled.layout, args.len()) {
            return Ok(None);
        }

        let mut local_slots: SmallVec<[u64; 16]> =
            SmallVec::from_elem(0, compiled.layout.total_local_slots);
        let mut bytes_vars: SmallVec<[SmallBytes; 16]> =
            SmallVec::from_elem(SmallBytes::empty(), compiled.layout.bytes_vars.len());
        let mut array_locs: SmallVec<[(usize, usize); 4]> =
            SmallVec::with_capacity(compiled.layout.array_vars.len());
        let mut assoc_locs: SmallVec<[(usize, usize); 4]> =
            SmallVec::with_capacity(compiled.layout.assoc_vars.len());

        if !populate_and_validate_func_inputs(
            &compiled,
            args,
            state,
            &mut local_slots,
            &mut bytes_vars,
            &mut array_locs,
            &mut assoc_locs,
        )? {
            return Ok(None);
        }

        let mut assoc_maps: SmallVec<[Box<FxHashMap<SmallBytes, SmallBytes>>; 4]> =
            SmallVec::with_capacity(assoc_locs.len());
        for &(frame_idx, slot_idx) in &assoc_locs {
            let ScopeCell::Slot(ref mut slot) = state.scopes.frames[frame_idx].slots[slot_idx]
            else {
                unreachable!("validated assoc slot must be ScopeCell::Slot");
            };
            let Some(Value::AssocArray(map)) = slot.value.take() else {
                unreachable!("validated assoc slot must hold Value::AssocArray");
            };
            assoc_maps.push(map);
        }

        let outcome = {
            let mut arrays: SmallVec<[&[SmallBytes]; 4]> =
                SmallVec::with_capacity(array_locs.len());
            for &(frame_idx, slot_idx) in &array_locs {
                let ScopeCell::Slot(ref slot) = state.scopes.frames[frame_idx].slots[slot_idx]
                else {
                    unreachable!("validated array slot must be ScopeCell::Slot");
                };
                let Some(Value::DenseArray(ref elems)) = slot.value else {
                    unreachable!("validated array slot must hold Value::DenseArray");
                };
                arrays.push(elems.as_slice());
            }

            let bytes_var_local_slots: SmallVec<[u16; 16]> = compiled
                .layout
                .bytes_vars
                .iter()
                .map(|v| v.slot.0)
                .collect();

            let matcher = |pidx: usize, bytes: &[u8]| -> bool {
                compiled
                    .match_patterns
                    .get(pidx)
                    .and_then(Option::as_ref)
                    .is_some_and(|pat| pat.is_match(bytes))
            };
            let glob_matcher: Option<OsrGlobMatcher<'_>> =
                (!compiled.layout.match_pat_raws.is_empty()).then_some(&matcher);

            let scope_epoch = state.scopes.scope_epoch();
            let mut env = OsrRuntimeEnv {
                local_slots: &mut local_slots,
                literals: &compiled.literals,
                bytes_vars: &mut bytes_vars,
                bytes_var_local_slots: &bytes_var_local_slots,
                patterns: &compiled.patterns,
                glob_matcher,
                nocase: compiled.pattern_opts.nocase,
                strip_nuls: state.policy.nul_in_scalar == NulPolicy::StripSilent,
                arrays: &arrays,
                assoc_maps: &mut assoc_maps,
                pending_signals: world.pending_signals_atomic(),
                scope_epoch: &scope_epoch,
            };

            invoke_osr_ext(&*compiled.entry, &mut env)
        };

        for (&(frame_idx, slot_idx), map) in assoc_locs.iter().zip(assoc_maps) {
            let ScopeCell::Slot(ref mut slot) = state.scopes.frames[frame_idx].slots[slot_idx]
            else {
                unreachable!("validated assoc slot must be ScopeCell::Slot");
            };
            slot.value = Some(Value::AssocArray(map));
        }

        let body_ran = local_slots[compiled.layout.body_ran_slot.index()] != 0;
        if outcome.exit == JitExitCode::Completed && body_ran {
            compiled.deopt_streak.store(0, Ordering::Relaxed);
            writeback_func_outputs(&compiled.layout, state, &local_slots, &bytes_vars)?;
            (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
            let exit_code = ExitStatus(local_slots[compiled.layout.status_slot.index()] as i32);
            return Ok(Some(exit_code));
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
        pattern_opts: PatternOpts,
    ) -> Option<CompiledJitFunc> {
        let plan = analyze_jit_function(&entry.hir, entry.root, state)?;
        let array_base = state.policy.array_base;
        let (mut mir, layout) =
            build_func_mir(&entry.hir, &plan, entry.name, entry.hir.dialect, array_base)?;

        let _stats = optimize_mir(&mut mir);

        if !layout.trim_pat_indices.is_empty() && pattern_opts.nocase {
            return None;
        }
        for &pidx in &layout.trim_pat_indices {
            if !is_fast_trim_pattern(mir.patterns.get(pidx)?) {
                return None;
            }
        }

        let sh_glob = state.syntax.sh_glob;
        let glob_subst = state.policy.glob_on_expansion;
        let mut match_patterns: Vec<Option<Pattern>> = vec![None; mir.patterns.len()];
        let flags = PatternCompileFlags {
            sh_glob,
            disabled_mask: 0,
        };
        for &(pidx, ref raw) in &layout.match_pat_raws {
            if raw
                .as_bytes()
                .windows(6)
                .any(|w| w == b"[:IFS:" || w == b"[:WORD")
            {
                return None;
            }
            match_patterns[pidx] = Some(compile_pattern_bytes_full(
                raw.as_bytes(),
                pattern_opts,
                PatternEnv::default(),
                flags,
            ));
        }

        let pat_base = mir.literals.len() + layout.bytes_vars.len();
        let patterns: Vec<OsrPatternSlot> = mir
            .patterns
            .iter()
            .enumerate()
            .map(|(idx, pat)| OsrPatternSlot {
                pattern: pat.clone(),
                slot_a: pat_base + idx * 2,
                slot_b: pat_base + idx * 2 + 1,
            })
            .collect();

        let literals = mir.literals.clone();

        let backend = self.ensure_jit_backend()?;
        let compiled_entry = backend
            .compile_function(MirFuncId(entry.id as u32), &mir, JitOptTier::FastOsr)
            .ok()?;

        Some(CompiledJitFunc {
            entry: compiled_entry,
            layout,
            literals,
            patterns,
            match_patterns,
            pattern_opts,
            sh_glob,
            glob_subst,
            array_base,
            deopt_streak: AtomicU32::new(0),
        })
    }
}

fn fast_entry_allows_func_jit(state: &ShellState) -> bool {
    if state.policy.errexit
        || state.xtrace_local
        || state.func_exit_trap.is_some()
        || state.hot_opt(
            HotOptions::XTRACE
                | HotOptions::ERR_RETURN
                | HotOptions::WARN_NESTED_VAR
                | HotOptions::WARN_CREATE_GLOBAL,
        )
    {
        return false;
    }
    if state.traps.get(TrapTrigger::Debug).is_some()
        || state.traps.get(TrapTrigger::Err).is_some()
        || state.traps.get(TrapTrigger::Zerr).is_some()
    {
        return false;
    }
    if let Some(sym) = state.interner.lookup(b"FUNCNEST")
        && let Ok(Some(slot)) = state.scopes.try_get(sym, state.policy.scope_mode)
    {
        let limit = match &slot.value {
            Some(Value::Integer(n)) => Some(*n),
            Some(Value::Scalar(s)) => match parse_zsh_number(s.as_bytes()) {
                Some(ArithVal::Int(n)) => Some(n),
                _ => None,
            },
            _ => None,
        };
        if let Some(lim) = limit
            && lim > 0
        {
            let depth = state
                .scopes
                .frames
                .iter()
                .filter(|f| matches!(f.kind, ScopeKind::Function { .. }))
                .count();
            if depth >= lim as usize {
                return false;
            }
        }
    }
    true
}

fn state_allows_func_jit(state: &ShellState, layout: &FuncSlotLayout, argc: usize) -> bool {
    if !layout.match_pat_raws.is_empty() && !state.disabled_patterns.is_empty() {
        return false;
    }
    if layout.has_array_index_get && state.hot_opt(HotOptions::KSH_ZERO_SUBSCRIPT) {
        return false;
    }
    if state.policy.nounset
        && (layout.has_array_index_get || layout.has_assoc_get || argc < layout.max_pos_arg)
    {
        return false;
    }
    if (layout.has_assoc_set || layout.has_local_decl) && state.scopes.allexport {
        return false;
    }
    for &name in &layout.checked_builtins {
        if state.disabled_builtins.contains(name) {
            return false;
        }
        if let Some(sym) = state.interner.lookup(name)
            && state.functions.get(sym).is_some()
        {
            return false;
        }
    }
    true
}

fn populate_and_validate_func_inputs(
    compiled: &CompiledJitFunc,
    args: &[SmallBytes],
    state: &ShellState,
    local_slots: &mut [u64],
    bytes_vars: &mut [SmallBytes],
    array_locs: &mut SmallVec<[(usize, usize); 4]>,
    assoc_locs: &mut SmallVec<[(usize, usize); 4]>,
) -> Result<bool, VmError> {
    let layout = &compiled.layout;
    let mode = state.policy.scope_mode;
    let check_ascii = layout.has_bytes_len && state.hot_opt(HotOptions::MULTIBYTE);

    if check_ascii && compiled.literals.iter().any(|l| !l.as_bytes().is_ascii()) {
        return Ok(false);
    }

    for var in &layout.int_vars {
        let init_val = match var.origin {
            FuncIntOrigin::Local(_) => 0i64,
            FuncIntOrigin::ArgCount => i64::try_from(args.len()).unwrap_or(i64::MAX),
            FuncIntOrigin::Positional(pos) => match args.get((pos - 1) as usize) {
                None => 0i64,
                Some(s) => {
                    let bytes = s.as_bytes();
                    if bytes.iter().all(u8::is_ascii_whitespace) {
                        0i64
                    } else if let Some(ArithVal::Int(n)) = parse_zsh_number(bytes) {
                        n
                    } else {
                        return Ok(false);
                    }
                }
            },
            FuncIntOrigin::Global(sym) => {
                let Ok(slot_opt) = state.scopes.try_get(sym, mode) else {
                    return Ok(false);
                };
                match slot_opt {
                    None => {
                        if state.policy.nounset && var.read_before_write {
                            return Ok(false);
                        }
                        0i64
                    }
                    Some(slot) => {
                        if slot.flags.intersects(VarFlags::SPECIAL | FUNC_FORMAT_FLAGS) {
                            return Ok(false);
                        }
                        if var.written
                            && (slot.tied_peer.is_some()
                                || slot.flags.intersects(
                                    VarFlags::READONLY
                                        | VarFlags::FLOAT
                                        | VarFlags::LOWERCASE
                                        | VarFlags::UPPERCASE,
                                ))
                        {
                            return Ok(false);
                        }
                        if slot.flags.contains(VarFlags::FLOAT) {
                            return Ok(false);
                        }
                        match &slot.value {
                            None => 0i64,
                            Some(Value::Integer(n)) => *n,
                            Some(Value::Scalar(s)) => {
                                let bytes = s.as_bytes();
                                if bytes.iter().all(u8::is_ascii_whitespace) {
                                    0i64
                                } else if let Some(ArithVal::Int(n)) = parse_zsh_number(bytes) {
                                    n
                                } else {
                                    return Ok(false);
                                }
                            }
                            Some(_) => return Ok(false),
                        }
                    }
                }
            }
        };
        local_slots[var.slot.index()] = init_val as u64;
    }

    let lit_len = compiled.literals.len();
    for var in &layout.bytes_vars {
        let init_bytes = match var.origin {
            FuncBytesOrigin::Local(_) => SmallBytes::empty(),
            FuncBytesOrigin::Positional(pos) => args
                .get((pos - 1) as usize)
                .cloned()
                .unwrap_or_else(SmallBytes::empty),
            FuncBytesOrigin::Global(sym) => {
                let Ok(slot_opt) = state.scopes.try_get(sym, mode) else {
                    return Ok(false);
                };
                match slot_opt {
                    None => {
                        if state.policy.nounset && var.read_before_write {
                            return Ok(false);
                        }
                        SmallBytes::empty()
                    }
                    Some(slot) => {
                        if slot.flags.intersects(VarFlags::SPECIAL | FUNC_FORMAT_FLAGS) {
                            return Ok(false);
                        }
                        if var.written
                            && (slot.tied_peer.is_some()
                                || slot.flags.intersects(
                                    VarFlags::READONLY
                                        | VarFlags::INTEGER
                                        | VarFlags::FLOAT
                                        | VarFlags::LOWERCASE
                                        | VarFlags::UPPERCASE,
                                ))
                        {
                            return Ok(false);
                        }
                        match &slot.value {
                            None => SmallBytes::empty(),
                            Some(Value::Scalar(s)) => s.clone(),
                            Some(_) => return Ok(false),
                        }
                    }
                }
            }
        };
        if check_ascii && !init_bytes.as_bytes().is_ascii() {
            return Ok(false);
        }
        bytes_vars[var.init_bytes_idx] = init_bytes;
        local_slots[var.slot.index()] = (lit_len + var.init_bytes_idx) as u64;
    }

    for arr in &layout.array_vars {
        let Some((fi, si)) = locate_plain_slot(&state.scopes, arr.sym, mode) else {
            return Ok(false);
        };
        let ScopeCell::Slot(ref slot) = state.scopes.frames[fi].slots[si] else {
            return Ok(false);
        };
        if slot.flags.intersects(VarFlags::SPECIAL | FUNC_FORMAT_FLAGS) {
            return Ok(false);
        }
        let Some(Value::DenseArray(ref elems)) = slot.value else {
            return Ok(false);
        };
        if check_ascii && elems.iter().any(|e| !e.as_bytes().is_ascii()) {
            return Ok(false);
        }
        array_locs.push((fi, si));
    }

    for assoc in &layout.assoc_vars {
        let Some((fi, si)) = locate_plain_slot(&state.scopes, assoc.sym, mode) else {
            return Ok(false);
        };
        if assoc_locs.contains(&(fi, si)) {
            return Ok(false);
        }
        let ScopeCell::Slot(ref slot) = state.scopes.frames[fi].slots[si] else {
            return Ok(false);
        };
        if slot.tied_peer.is_some() || slot.flags.intersects(VarFlags::SPECIAL | FUNC_FORMAT_FLAGS)
        {
            return Ok(false);
        }
        if assoc.written
            && slot.flags.intersects(
                VarFlags::READONLY
                    | VarFlags::UNIQUE
                    | VarFlags::EXPORT
                    | VarFlags::INTEGER
                    | VarFlags::FLOAT
                    | VarFlags::LOWERCASE
                    | VarFlags::UPPERCASE,
            )
        {
            return Ok(false);
        }
        let Some(Value::AssocArray(ref map)) = slot.value else {
            return Ok(false);
        };
        if check_ascii && map.values().any(|v| !v.as_bytes().is_ascii()) {
            return Ok(false);
        }
        assoc_locs.push((fi, si));
    }

    local_slots[layout.epoch_slot.index()] = state.scopes.scope_epoch();
    local_slots[layout.status_slot.index()] = i64::from(state.last_status.0) as u64;
    local_slots[layout.body_ran_slot.index()] = 0;
    Ok(true)
}

fn writeback_func_outputs(
    layout: &FuncSlotLayout,
    state: &mut ShellState,
    local_slots: &[u64],
    bytes_vars: &[SmallBytes],
) -> Result<(), VmError> {
    let policy = state.policy.clone();

    for var in &layout.int_vars {
        let FuncIntOrigin::Global(sym) = var.origin else {
            continue;
        };
        if var.written && var.dirty_slot.is_none_or(|ds| local_slots[ds.index()] != 0) {
            let val = local_slots[var.slot.index()] as i64;
            let keep_scalar = state.scopes.get(sym, policy.scope_mode).is_some_and(|s| {
                !s.flags.intersects(VarFlags::INTEGER | VarFlags::FLOAT)
                    && matches!(s.value, Some(Value::Scalar(_)))
            });
            let value = if (var.written_as_scalar && !var.written_as_arith) || keep_scalar {
                Value::Scalar(SmallBytes::from(val.to_string()))
            } else {
                Value::Integer(val)
            };
            state
                .scopes
                .set_var(sym, value, AssignScope::Default, &policy)?;
        }
    }

    for var in &layout.bytes_vars {
        let FuncBytesOrigin::Global(sym) = var.origin else {
            continue;
        };
        if var.written && var.dirty_slot.is_none_or(|ds| local_slots[ds.index()] != 0) {
            let bytes = bytes_vars[var.init_bytes_idx].clone();
            state
                .scopes
                .set_var(sym, Value::Scalar(bytes), AssignScope::Default, &policy)?;
        }
    }

    Ok(())
}
