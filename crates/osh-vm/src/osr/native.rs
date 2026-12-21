//! Compiled native code and how the VM runs it.

use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, NulPolicy, SmallBytes};
use osh_jit::mir::{MirFuncId, MirFunction, optimize_mir};
use osh_jit::osr::array_access::{restore_owned_arrays, take_owned_arrays};
use osh_jit::osr::layout::SlotLayout;
use osh_jit::{
    CompiledCode, JitOptTier, OsrGlobMatcher, OsrOutcome, OsrPatternSlot, OsrRuntimeEnv,
    OsrScratch, invoke_osr_ext_with_scratch, is_fast_trim_pattern,
};
use osh_pattern::{
    Pattern, PatternCompileFlags, PatternEnv, PatternOpts, compile_pattern_bytes_full,
};
use osh_state::{ScopeCell, ScopeStack, ShellState, Value, VarSlot};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::osr::runtime::JitSlotTarget;
use crate::osr::state_bridge::{NativeFrame, ScopeLoc};
use crate::vm::ShellVm;

/// Maximum MIR basic blocks accepted for Tier-2 JIT compilation.
pub(crate) const MAX_JIT_MIR_BLOCKS: usize = 512;

/// Maximum total MIR instructions accepted for Tier-2 JIT compilation.
pub(crate) const MAX_JIT_MIR_INSTS: usize = 4096;

/// Options that native code is specialized for.
#[derive(Copy, Clone, PartialEq, Debug)]
pub(super) struct CodeSettings {
    pattern_opts: PatternOpts,
    glob_subst: bool,
    pub(super) array_base: ArrayBase,
}

impl CodeSettings {
    pub(super) fn of(state: &ShellState) -> Self {
        let nocase = state.core.options.glob_nocase()
            || (state.core.options.dialect == DialectId::Bash
                && state.core.options.bash_nocasematch());
        Self {
            pattern_opts: PatternOpts::of(&state.syntax_view(), nocase),
            glob_subst: state.core.options.glob_on_expansion(),
            array_base: state.core.options.array_base(),
        }
    }
}

/// Native code with the literals and patterns it refers to.
#[derive(Debug)]
pub(super) struct NativeCode {
    entry: Arc<CompiledCode>,
    pub(super) settings: CodeSettings,
    literals: Vec<SmallBytes>,
    bytes_var_local_slots: Box<[u16]>,
    patterns: Vec<OsrPatternSlot>,
    match_patterns: Vec<Option<Pattern>>,
}

impl NativeCode {
    pub(super) fn compile(
        vm: &mut ShellVm,
        id: MirFuncId,
        mut mir: MirFunction,
        layout: &SlotLayout,
        settings: CodeSettings,
        tier: JitOptTier,
        slot: JitSlotTarget,
    ) -> Option<Self> {
        let _stats = optimize_mir(&mut mir);
        if mir.blocks.len() > MAX_JIT_MIR_BLOCKS {
            return None;
        }
        let total_insts: usize = mir.blocks.iter().map(|b| b.insts.len()).sum();
        if total_insts > MAX_JIT_MIR_INSTS {
            return None;
        }

        if !layout.trim_pat_indices.is_empty() && settings.pattern_opts.nocase {
            return None;
        }
        for &idx in &layout.trim_pat_indices {
            if !is_fast_trim_pattern(mir.patterns.get(idx)?) {
                return None;
            }
        }
        let mut match_patterns: Vec<Option<Pattern>> = vec![None; mir.patterns.len()];
        for (idx, raw) in &layout.match_pat_raws {
            let raw = raw.as_bytes();
            // These classes depend on variables that may change later.
            if raw.windows(6).any(|w| w == b"[:IFS:" || w == b"[:WORD") {
                return None;
            }
            match_patterns[*idx] = Some(compile_pattern_bytes_full(
                raw,
                settings.pattern_opts,
                PatternEnv::default(),
                PatternCompileFlags::default(),
            ));
        }

        let entry = vm
            .jit_runtime
            .compile_with_budget_retry(id, &mir, tier, Some(slot))?;
        let base = mir.literals.len() + layout.footprint.bytes_vars.len();
        let patterns = std::mem::take(&mut mir.patterns)
            .into_iter()
            .enumerate()
            .map(|(idx, pattern)| OsrPatternSlot {
                pattern,
                slot_a: base + idx * 2,
                slot_b: base + idx * 2 + 1,
            })
            .collect();
        let bytes_var_local_slots: Box<[u16]> = layout
            .footprint
            .bytes_vars
            .iter()
            .map(|v| v.slot.0)
            .collect();
        Some(Self {
            entry,
            settings,
            literals: mir.literals,
            bytes_var_local_slots,
            patterns,
            match_patterns,
        })
    }

    /// Borrows compiled literals for building or refreshing a Whole-Function guard cache.
    #[inline]
    pub(super) fn literals(&self) -> &[SmallBytes] {
        &self.literals
    }

    /// Runs native code that does not touch dense or associative arrays, borrowing read-only
    /// `SmallBytes` directly from `state` and `args` without cloning.
    pub(super) fn run_no_containers<W: OsWorld>(
        &self,
        layout: &SlotLayout,
        frame: &mut NativeFrame,
        borrowed_bytes: &[Option<&SmallBytes>],
        scratch: &mut OsrScratch,
        state: &ShellState,
        world: &W,
    ) -> OsrOutcome {
        let matcher = |idx: usize, bytes: &[u8]| -> bool {
            self.match_patterns
                .get(idx)
                .and_then(Option::as_ref)
                .is_some_and(|pat| pat.is_match(bytes))
        };
        let glob_matcher: Option<OsrGlobMatcher<'_>> =
            (!layout.match_pat_raws.is_empty()).then_some(&matcher);
        let scope_epoch = state.core.scopes.scope_epoch();
        let mut env = OsrRuntimeEnv {
            local_slots: &mut frame.local_slots,
            literals: &self.literals,
            bytes_vars: &mut frame.bytes_vars,
            bytes_var_local_slots: &self.bytes_var_local_slots,
            patterns: &self.patterns,
            glob_matcher,
            nocase: self.settings.pattern_opts.nocase,
            strip_nuls: state.core.options.nul_in_scalar() == NulPolicy::StripSilent,
            arrays: &[],
            owned_arrays: &mut [],
            assoc_maps: &mut [],
            pending_signals: world.pending_signals_atomic(),
            scope_epoch: &scope_epoch,
        };
        invoke_osr_ext_with_scratch(&self.entry, &mut env, borrowed_bytes, scratch)
    }

    /// Runs the code. `items` are the words of a `for x in ...` loop, which follow the arrays.
    pub(super) fn run<W: OsWorld>(
        &self,
        layout: &SlotLayout,
        frame: &mut NativeFrame,
        items: Option<&[SmallBytes]>,
        scratch: &mut OsrScratch,
        state: &mut ShellState,
        world: &W,
    ) -> OsrOutcome {
        let footprint = &layout.footprint;
        let mut assoc_maps = take_assoc_maps(&frame.assoc_locs, &mut state.core.scopes);
        let mut owned_arrays = take_owned_arrays(
            &footprint.array_vars,
            &frame.array_locs,
            &mut state.core.scopes,
        );

        let outcome = {
            let mut arrays: SmallVec<[&[SmallBytes]; 4]> =
                SmallVec::with_capacity(frame.array_locs.len() + 1);
            for &loc in &frame.array_locs {
                arrays.push(match &slot_at(&state.core.scopes, loc).value {
                    Some(Value::DenseArray(elems)) => elems.as_slice(),
                    _ => &[],
                });
            }
            arrays.extend(items);

            let matcher = |idx: usize, bytes: &[u8]| -> bool {
                self.match_patterns
                    .get(idx)
                    .and_then(Option::as_ref)
                    .is_some_and(|pat| pat.is_match(bytes))
            };
            let glob_matcher: Option<OsrGlobMatcher<'_>> =
                (!layout.match_pat_raws.is_empty()).then_some(&matcher);
            let scope_epoch = state.core.scopes.scope_epoch();
            let mut env = OsrRuntimeEnv {
                local_slots: &mut frame.local_slots,
                literals: &self.literals,
                bytes_vars: &mut frame.bytes_vars,
                bytes_var_local_slots: &self.bytes_var_local_slots,
                patterns: &self.patterns,
                glob_matcher,
                nocase: self.settings.pattern_opts.nocase,
                strip_nuls: state.core.options.nul_in_scalar() == NulPolicy::StripSilent,
                arrays: &arrays,
                owned_arrays: &mut owned_arrays,
                assoc_maps: &mut assoc_maps,
                pending_signals: world.pending_signals_atomic(),
                scope_epoch: &scope_epoch,
            };
            invoke_osr_ext_with_scratch(&self.entry, &mut env, &[], scratch)
        };

        restore_owned_arrays(owned_arrays, &frame.array_locs, &mut state.core.scopes);
        for (&loc, map) in frame.assoc_locs.iter().zip(assoc_maps) {
            slot_at_mut(&mut state.core.scopes, loc).value = Some(Value::AssocArray(map));
        }
        outcome
    }
}

type AssocMap = Arc<FxHashMap<SmallBytes, SmallBytes>>;

fn take_assoc_maps(locs: &[ScopeLoc], scopes: &mut ScopeStack) -> SmallVec<[AssocMap; 4]> {
    locs.iter()
        .map(|&loc| match slot_at_mut(scopes, loc).value.take() {
            Some(Value::AssocArray(map)) => map,
            _ => unreachable!("validated slot must hold an associative array"),
        })
        .collect()
}

fn slot_at(scopes: &ScopeStack, (frame, slot): ScopeLoc) -> &VarSlot {
    match &scopes.frames[frame].slots[slot] {
        ScopeCell::Slot(slot) => slot,
        _ => unreachable!("validated location must hold a variable"),
    }
}

fn slot_at_mut(scopes: &mut ScopeStack, (frame, slot): ScopeLoc) -> &mut VarSlot {
    match &mut scopes.frames[frame].slots[slot] {
        ScopeCell::Slot(slot) => slot,
        _ => unreachable!("validated location must hold a variable"),
    }
}
