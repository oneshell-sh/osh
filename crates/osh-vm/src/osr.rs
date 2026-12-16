//! Live Tier-2 Forge JIT On-Stack Replacement (OSR) driver for hot loops in [`ShellVm`].

mod analyze;
mod lower;

use std::sync::Arc;

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_jit_forge::{
    CompiledJitEntry, JitExitCode, JitOptTier, OsrPatternSlot, invoke_osr, is_fast_trim_pattern,
};
use osh_mir::{MirFuncId, optimize_mir};
use osh_pattern::PatternOpts;
use osh_state::{ShellState, TrapTrigger, Value, VarFlags};
use osh_sys::OsWorld;
use smallvec::SmallVec;

use crate::arith::ArithVal;
use crate::arith::parse::parse_zsh_number;
use crate::bytecode::BytecodeChunk;
use crate::error::VmError;
use crate::osr::analyze::analyze_osr_loop;
use crate::osr::lower::{OsrSlotLayout, build_osr_mir};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::exec::poll_signal_traps;
use crate::vm::{ActiveLoop, CallFrame, ExecCtx, ShellVm};

/// Number of loop backedges before attempting lazy Tier-2 Forge OSR compilation.
pub const OSR_THRESHOLD: u32 = 32;

/// Cached OSR compilation status for a `(chunk_id, loop_id)` backedge.
#[derive(Clone, Debug)]
pub(crate) enum OsrCacheEntry {
    Ineligible,
    Compiled(Arc<CompiledOsrLoop>),
}

/// Compiled native OSR loop paired with its slot layout and precompiled trim patterns.
#[derive(Debug)]
pub(crate) struct CompiledOsrLoop {
    entry: Arc<dyn CompiledJitEntry>,
    layout: OsrSlotLayout,
    patterns: Vec<OsrPatternSlot>,
    pattern_opts: PatternOpts,
    exit_pc: u32,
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
        if self.jit_enabled
            && hot_count >= OSR_THRESHOLD
            && let Some(lp) = frames
                .last_mut()
                .expect("active frame")
                .loop_stack
                .last_mut()
        {
            match self.try_osr_backedge(chunk, loop_id, lp, state, world)? {
                OsrBackedgeOutcome::CompletedLoop { exit_pc, status } => {
                    state.last_status = status;
                    frames.last_mut().expect("active frame").pc = exit_pc as usize;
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
        frames.last_mut().expect("active frame").pc = target_pc as usize;
        Ok(())
    }

    pub(crate) fn try_osr_backedge<W: OsWorld>(
        &mut self,
        chunk: &Arc<BytecodeChunk>,
        loop_id: u32,
        lp: &mut ActiveLoop,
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

        let key = (chunk.chunk_id, loop_id);
        let needs_compile = match self.osr_cache.get(&key) {
            None => true,
            Some(OsrCacheEntry::Ineligible) => return Ok(OsrBackedgeOutcome::NotRun),
            Some(OsrCacheEntry::Compiled(entry)) => entry.pattern_opts != current_opts,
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

        if !state_allows_osr(state) {
            return Ok(OsrBackedgeOutcome::NotRun);
        }

        let mut local_slots: SmallVec<[u64; 16]> =
            SmallVec::from_elem(0, compiled.layout.total_local_slots);
        let mut bytes_slots: SmallVec<[SmallBytes; 16]> =
            SmallVec::from_elem(SmallBytes::empty(), compiled.layout.total_bytes_slots);

        if !populate_osr_inputs(
            &compiled.layout,
            lp,
            state,
            &mut local_slots,
            &mut bytes_slots,
        )? {
            return Ok(OsrBackedgeOutcome::NotRun);
        }

        let outcome = invoke_osr(
            &*compiled.entry,
            &mut local_slots,
            &mut bytes_slots,
            &compiled.patterns,
            world.pending_signals_ptr(),
            state.scopes.scope_epoch_ptr(),
        );

        writeback_osr_outputs(&compiled.layout, lp, state, &local_slots, &bytes_slots)?;

        match outcome.exit {
            JitExitCode::Completed => {
                let status = ExitStatus(outcome.last_status);
                lp.last_body_status = status;
                lp.ran_body = true;
                state.last_status = status;
                Ok(OsrBackedgeOutcome::CompletedLoop {
                    exit_pc: compiled.exit_pc,
                    status,
                })
            }
            JitExitCode::DeoptSignalPending => Ok(OsrBackedgeOutcome::DeoptSignal),
            JitExitCode::DeoptScopeEpochChanged
            | JitExitCode::DeoptTypeMismatch
            | JitExitCode::DeoptIntOverflow
            | JitExitCode::DeoptRuntimeError => Ok(OsrBackedgeOutcome::DeoptResumeTier1),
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
        let plan = analyze_osr_loop(&chunk.unit, meta.stmt_id, &state.interner)?;
        let (mut mir, layout) = build_osr_mir(&chunk.unit, &plan, chunk.unit.dialect)?;

        let _stats = optimize_mir(&mut mir);

        if !mir.patterns.is_empty() && pattern_opts.nocase {
            return None;
        }
        let mut patterns = Vec::with_capacity(mir.patterns.len());
        for (idx, pat) in mir.patterns.iter().enumerate() {
            if !is_fast_trim_pattern(pat) {
                return None;
            }
            patterns.push(OsrPatternSlot {
                pattern: pat.clone(),
                slot_a: layout.bytes_vars.len() + idx * 2,
                slot_b: layout.bytes_vars.len() + idx * 2 + 1,
            });
        }

        // Only construct ForgeJitBackend once an eligible hot loop actually needs compilation.
        let backend = self.ensure_jit_backend()?;
        let entry = backend
            .compile_function(MirFuncId(loop_id), &mir, JitOptTier::FastOsr)
            .ok()?;

        Some(CompiledOsrLoop {
            entry,
            layout,
            patterns,
            pattern_opts,
            exit_pc: meta.exit_pc,
        })
    }
}

fn state_allows_osr(state: &ShellState) -> bool {
    if state.policy.errexit {
        return false;
    }
    state.traps.get(TrapTrigger::Debug).is_none()
        && state.traps.get(TrapTrigger::Err).is_none()
        && state.traps.get(TrapTrigger::Zerr).is_none()
}

fn populate_osr_inputs(
    layout: &OsrSlotLayout,
    lp: &ActiveLoop,
    state: &ShellState,
    local_slots: &mut [u64],
    bytes_slots: &mut [SmallBytes],
) -> Result<bool, VmError> {
    let mode = state.policy.scope_mode;

    for var in &layout.int_vars {
        let Ok(slot_opt) = state.scopes.try_get(var.sym, mode) else {
            return Ok(false);
        };
        let init_val = match slot_opt {
            None => {
                if state.policy.nounset && var.read_before_write {
                    return Ok(false);
                }
                0i64
            }
            Some(slot) => {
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
        };
        local_slots[var.slot.index()] = init_val as u64;
    }

    for var in &layout.bytes_vars {
        let Ok(slot_opt) = state.scopes.try_get(var.sym, mode) else {
            return Ok(false);
        };
        let init_bytes = match slot_opt {
            None => {
                if state.policy.nounset && var.read_before_write {
                    return Ok(false);
                }
                SmallBytes::empty()
            }
            Some(slot) => {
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
        };
        bytes_slots[var.init_bytes_idx] = init_bytes;
        local_slots[var.slot.index()] = var.init_bytes_idx as u64;
    }

    local_slots[layout.epoch_slot.index()] = state.scopes.scope_epoch();
    local_slots[layout.status_slot.index()] = u64::from(lp.last_body_status.is_success());
    Ok(true)
}

fn writeback_osr_outputs(
    layout: &OsrSlotLayout,
    lp: &mut ActiveLoop,
    state: &mut ShellState,
    local_slots: &[u64],
    bytes_slots: &[SmallBytes],
) -> Result<(), VmError> {
    let policy = state.policy.clone();

    for var in &layout.int_vars {
        if var.written {
            let val = local_slots[var.slot.index()] as i64;
            state
                .scopes
                .set_var(var.sym, Value::Integer(val), AssignScope::Default, &policy)?;
        }
    }

    for var in &layout.bytes_vars {
        if var.written {
            let handle = local_slots[var.slot.index()] as usize;
            let bytes = bytes_slots[handle].clone();
            state
                .scopes
                .set_var(var.sym, Value::Scalar(bytes), AssignScope::Default, &policy)?;
        }
    }

    let truth = local_slots[layout.status_slot.index()];
    lp.last_body_status = if truth != 0 {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    };
    lp.ran_body = true;
    Ok(())
}
