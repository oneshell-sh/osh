//! Live Tier-2 Forge JIT On-Stack Replacement (OSR) driver for hot loops in [`ShellVm`].

mod analyze;
mod analyze_expr;
mod analyze_helpers;
mod array_access;
mod counted;
mod expanded_text;
mod func_analyze;
mod func_analyze_expr;
mod func_analyze_stmt;
mod func_jit;
mod func_lower;
mod func_lower_cfg;
mod func_lower_expr;
mod func_plan;
mod inline_args;
mod inline_call;
mod int_text;
mod lower;
mod lower_expr;
mod lower_stmt;
mod plan;
mod simple_cmd;
mod state_bridge;

pub(crate) use func_jit::{CompiledJitFunc, try_fast_func_dispatch};

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use osh_core::{ArrayBase, ExitStatus, NulPolicy, SmallBytes};
use osh_jit_forge::{
    CompiledJitEntry, JitExitCode, JitOptTier, OsrGlobMatcher, OsrPatternSlot, OsrRuntimeEnv,
    invoke_osr_ext, is_fast_trim_pattern,
};
use osh_mir::{MirFuncId, optimize_mir};
use osh_pattern::{
    Pattern, PatternCompileFlags, PatternEnv, PatternOpts, compile_pattern_bytes_full,
};
use osh_state::{ScopeCell, ShellState, Value};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::bytecode::BytecodeChunk;
use crate::error::VmError;
use crate::osr::analyze::analyze_osr_loop;
use crate::osr::array_access::{restore_owned_arrays, take_owned_arrays};
use crate::osr::lower::{OsrSlotLayout, build_osr_mir};
use crate::osr::state_bridge::{
    populate_and_validate_osr_inputs, state_allows_osr, writeback_condition_effects,
    writeback_osr_outputs,
};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::exec::poll_signal_traps;
use crate::vm::{ActiveLoop, CallFrame, ExecCtx, IterState, ShellVm};

/// Number of loop backedges before attempting lazy Tier-2 Forge OSR compilation.
pub const OSR_THRESHOLD: u32 = 32;

/// Consecutive entries that may deoptimize without finishing an iteration before the loop stays
/// in Tier-1, e.g. `(( s += a[i] ))` over an array of floats.
const MAX_FRUITLESS_ENTRIES: u32 = 16;

/// Sentinel loop ID used to key Whole-Function JIT entries inside `ShellVm::osr_cache`.
pub(crate) const FUNC_CACHE_LOOP_ID: u32 = u32::MAX;

/// Cached OSR or Whole-Function JIT compilation status in `ShellVm::osr_cache`.
#[derive(Clone, Debug)]
pub(crate) enum OsrCacheEntry {
    Ineligible,
    Compiled(Arc<CompiledOsrLoop>),
    CompiledFunc(Arc<CompiledJitFunc>),
}

/// Compiled native OSR loop paired with its slot layout, literals, and precompiled patterns.
#[derive(Debug)]
pub(crate) struct CompiledOsrLoop {
    entry: Arc<dyn CompiledJitEntry>,
    layout: OsrSlotLayout,
    literals: Vec<SmallBytes>,
    patterns: Vec<OsrPatternSlot>,
    match_patterns: Vec<Option<Pattern>>,
    pattern_opts: PatternOpts,
    sh_glob: bool,
    glob_subst: bool,
    array_base: ArrayBase,
    exit_pc: u32,
    /// Entries that deoptimized before finishing one iteration since the last that did.
    fruitless_entries: AtomicU32,
}

/// Outcome of attempting an OSR execution at `Op::LoopBackedge`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum OsrBackedgeOutcome {
    /// Loop was ineligible, guarded out, or JIT disabled; continue Tier-1 execution.
    NotRun,
    /// Native code completed the entire loop; jump to `exit_pc` (`Op::LoopExit`).
    CompletedLoop { exit_pc: u32, status: ExitStatus },
    /// Native code deoptimized due to a pending async signal; poll traps then resume Tier-1.
    DeoptSignal,
    /// Native code deoptimized due to runtime fault/epoch/type mismatch; resume Tier-1.
    DeoptResumeTier1,
}

impl ShellVm {
    #[expect(
        clippy::too_many_arguments,
        reason = "loop backedge updates frame PC, polls traps, and runs OSR with disjoint borrows"
    )]
    pub(crate) fn exec_loop_backedge<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        frames: &mut [CallFrame],
        chunk: &Arc<BytecodeChunk>,
        loop_id: u32,
        target_pc: u32,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        if let Some(lp) = frames
            .last_mut()
            .expect("active frame")
            .loop_stack
            .last_mut()
        {
            lp.last_body_status = state.last_status;
        }
        let key = (chunk.func_id.unwrap_or(chunk.chunk_id), loop_id);
        let count = self.loop_hotness.entry(key).or_insert(0);
        *count = count.saturating_add(1);
        let hot_count = *count;
        {
            let mut ctx = ExecCtx {
                state,
                world,
                builtins,
                host,
                vm: self,
            };
            poll_signal_traps(&mut ctx)?;
        }
        if self.jit_enabled && hot_count >= OSR_THRESHOLD {
            let frame = frames.last_mut().expect("active frame");
            let iter_depth_opt = frame
                .loop_stack
                .last()
                .filter(|lp| lp.continue_iter_depth > lp.iter_depth)
                .map(|lp| lp.iter_depth);
            if let Some(lp) = frame.loop_stack.last_mut() {
                let iter_state = iter_depth_opt.and_then(|d| frame.iter_stack.get_mut(d));
                match self.try_osr_backedge(chunk, loop_id, lp, iter_state, state, world)? {
                    OsrBackedgeOutcome::CompletedLoop { exit_pc, status } => {
                        state.last_status = status;
                        frame.pc = exit_pc as usize;
                        return Ok(());
                    }
                    OsrBackedgeOutcome::DeoptSignal => {
                        let mut ctx = ExecCtx {
                            state,
                            world,
                            builtins,
                            host,
                            vm: self,
                        };
                        poll_signal_traps(&mut ctx)?;
                        frames.last_mut().expect("active frame").pc = target_pc as usize;
                        return Ok(());
                    }
                    OsrBackedgeOutcome::DeoptResumeTier1 | OsrBackedgeOutcome::NotRun => {}
                }
            }
        }
        frames.last_mut().expect("active frame").pc = target_pc as usize;
        Ok(())
    }

    pub(crate) fn try_osr_backedge<W: OsWorld>(
        &mut self,
        chunk: &Arc<BytecodeChunk>,
        loop_id: u32,
        lp: &mut ActiveLoop,
        iter_state: Option<&mut IterState>,
        state: &mut ShellState,
        world: &W,
    ) -> Result<OsrBackedgeOutcome, VmError> {
        if !self.jit_enabled {
            return Ok(OsrBackedgeOutcome::NotRun);
        }

        let current_opts = PatternOpts {
            extended_glob: state.syntax.extended_glob,
            ksh_glob: state.syntax.ksh_glob,
            nocase: state.policy.glob_nocase,
        };
        let cur_sh_glob = state.syntax.sh_glob;
        let cur_glob_subst = state.policy.glob_on_expansion;
        let cur_array_base = state.policy.array_base;

        let key = (chunk.chunk_id, loop_id);
        let needs_compile = match self.osr_cache.get(&key) {
            None => true,
            Some(OsrCacheEntry::Ineligible | OsrCacheEntry::CompiledFunc(_)) => {
                return Ok(OsrBackedgeOutcome::NotRun);
            }
            Some(OsrCacheEntry::Compiled(entry)) => {
                entry.pattern_opts != current_opts
                    || entry.sh_glob != cur_sh_glob
                    || entry.glob_subst != cur_glob_subst
                    || entry.array_base != cur_array_base
                    || !inline_call::inlined_funcs_ids_match(&entry.layout.inlined_funcs, state)
            }
        };

        if needs_compile {
            match self.compile_osr_loop(chunk, loop_id, state, current_opts) {
                Some(compiled) => {
                    self.osr_cache
                        .insert(key, OsrCacheEntry::Compiled(Arc::new(compiled)));
                }
                None => {
                    self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
                    return Ok(OsrBackedgeOutcome::NotRun);
                }
            }
        }

        let compiled = match self.osr_cache.get(&key) {
            Some(OsrCacheEntry::Compiled(entry)) => Arc::clone(entry),
            _ => return Ok(OsrBackedgeOutcome::NotRun),
        };

        if !state_allows_osr(state, &compiled.layout) {
            return Ok(OsrBackedgeOutcome::NotRun);
        }

        let mut local_slots: SmallVec<[u64; 16]> =
            SmallVec::from_elem(0, compiled.layout.total_local_slots);
        let mut bytes_vars: SmallVec<[SmallBytes; 16]> =
            SmallVec::from_elem(SmallBytes::empty(), compiled.layout.bytes_vars.len());
        let mut assoc_locs: SmallVec<[(usize, usize); 4]> =
            SmallVec::with_capacity(compiled.layout.assoc_vars.len());
        let mut array_locs: SmallVec<[(usize, usize); 4]> =
            SmallVec::with_capacity(compiled.layout.array_vars.len());

        if !populate_and_validate_osr_inputs(
            &compiled,
            lp,
            iter_state.as_deref(),
            state,
            &mut local_slots,
            &mut bytes_vars,
            &mut array_locs,
            &mut assoc_locs,
        )? {
            return Ok(OsrBackedgeOutcome::NotRun);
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

        let entry_slots = local_slots.clone();
        let mut owned_arrays =
            take_owned_arrays(&compiled.layout.array_vars, &array_locs, &mut state.scopes);

        let outcome = {
            let mut arrays: SmallVec<[&[SmallBytes]; 4]> = SmallVec::with_capacity(
                array_locs.len() + usize::from(compiled.layout.for_in_var.is_some()),
            );
            for &(frame_idx, slot_idx) in &array_locs {
                let ScopeCell::Slot(ref slot) = state.scopes.frames[frame_idx].slots[slot_idx]
                else {
                    unreachable!("validated array slot must be ScopeCell::Slot");
                };
                arrays.push(match &slot.value {
                    Some(Value::DenseArray(elems)) => elems.as_slice(),
                    _ => &[],
                });
            }
            if compiled.layout.for_in_var.is_some() {
                let Some(IterState::ForIn { items, .. }) = iter_state.as_deref() else {
                    unreachable!("validated ForIn iter_state");
                };
                arrays.push(items.as_slice());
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
                owned_arrays: &mut owned_arrays,
                assoc_maps: &mut assoc_maps,
                pending_signals: world.pending_signals_atomic(),
                scope_epoch: &scope_epoch,
            };

            invoke_osr_ext(&*compiled.entry, &mut env)
        };

        restore_owned_arrays(owned_arrays, &array_locs, &mut state.scopes);

        for (&(frame_idx, slot_idx), map) in assoc_locs.iter().zip(assoc_maps) {
            let ScopeCell::Slot(ref mut slot) = state.scopes.frames[frame_idx].slots[slot_idx]
            else {
                unreachable!("validated assoc slot must be ScopeCell::Slot");
            };
            slot.value = Some(Value::AssocArray(map));
        }

        let body_ran = local_slots[compiled.layout.body_ran_slot.index()] != 0;
        if !body_ran && outcome.exit == JitExitCode::Completed {
            writeback_condition_effects(&compiled.layout, state, &entry_slots, &local_slots)?;
        }
        if body_ran {
            compiled.fruitless_entries.store(0, Ordering::Relaxed);
            writeback_osr_outputs(
                &compiled.layout,
                lp,
                iter_state,
                state,
                &local_slots,
                &bytes_vars,
            )?;
        }

        match outcome.exit {
            JitExitCode::Completed => {
                let status = if body_ran {
                    let s = ExitStatus(local_slots[compiled.layout.status_slot.index()] as i32);
                    lp.last_body_status = s;
                    lp.ran_body = true;
                    state.last_status = s;
                    s
                } else if lp.ran_body {
                    lp.last_body_status
                } else {
                    ExitStatus::SUCCESS
                };
                Ok(OsrBackedgeOutcome::CompletedLoop {
                    exit_pc: compiled.exit_pc,
                    status,
                })
            }
            JitExitCode::DeoptSignalPending => Ok(OsrBackedgeOutcome::DeoptSignal),
            _ if body_ran => Ok(OsrBackedgeOutcome::DeoptResumeTier1),
            JitExitCode::DeoptScopeEpochChanged
            | JitExitCode::DeoptTypeMismatch
            | JitExitCode::DeoptIntOverflow
            | JitExitCode::DeoptRuntimeError => {
                let fruitless = compiled.fruitless_entries.fetch_add(1, Ordering::Relaxed) + 1;
                if fruitless >= MAX_FRUITLESS_ENTRIES {
                    self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
                }
                Ok(OsrBackedgeOutcome::DeoptResumeTier1)
            }
        }
    }

    fn compile_osr_loop(
        &mut self,
        chunk: &BytecodeChunk,
        loop_id: u32,
        state: &ShellState,
        pattern_opts: PatternOpts,
    ) -> Option<CompiledOsrLoop> {
        let meta = *chunk.loop_meta.get(loop_id as usize)?;
        let plan = analyze_osr_loop(&chunk.unit, meta.stmt_id, state)?;
        let array_base = state.policy.array_base;
        let (mut mir, layout) = build_osr_mir(&chunk.unit, &plan, chunk.unit.dialect, array_base)?;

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
        let entry = backend
            .compile_function(MirFuncId(loop_id), &mir, JitOptTier::FastOsr)
            .ok()?;

        Some(CompiledOsrLoop {
            entry,
            layout,
            literals,
            patterns,
            match_patterns,
            pattern_opts,
            sh_glob,
            glob_subst,
            array_base,
            exit_pc: meta.exit_pc,
            fruitless_entries: AtomicU32::new(0),
        })
    }
}
