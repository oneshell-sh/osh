//! `typeset -m` pattern-based attribute declarations.

use osh_core::{ExitStatus, SmallBytes, Symbol};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;

use super::apply::{
    TypesetOpts, local_frame_idx, report_var_state_err, report_var_vm_err, update_slot_flags,
};

/// Applies `typeset`/`local` attribute declarations to all currently visible variables matching
/// the pattern(s) in `pats` (e.g. `typeset -h +g -m '*'`).
pub(super) fn apply_typeset_pattern_decl<W: OsWorld>(
    cmd_name: &str,
    pats: &[SmallBytes],
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let popts = PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase());
    let mut matched: Vec<(Symbol, Option<Value>, VarFlags)> = Vec::new();
    let mut lazy_special_matches: Vec<(&'static [u8], VarFlags)> = Vec::new();
    {
        let visible = state.core.scopes.visible_slots();
        for pat_arg in pats {
            let pat = compile_pattern_bytes(pat_arg.as_bytes(), popts);
            for (&sym, slot_opt) in &visible {
                let Some(slot) = slot_opt else { continue };
                let Some(name) = state.core.interner.try_resolve(sym) else {
                    continue;
                };
                if pat.is_match(name) && !matched.iter().any(|(s, _, _)| *s == sym) {
                    matched.push((sym, slot.value.clone(), slot.flags));
                }
            }
            for &(name, flags) in &[
                (
                    b"zsh_eval_context".as_slice(),
                    VarFlags::ARRAY | VarFlags::READONLY | VarFlags::SPECIAL,
                ),
                (
                    b"ZSH_EVAL_CONTEXT".as_slice(),
                    VarFlags::READONLY | VarFlags::SPECIAL,
                ),
            ] {
                let already_visible = state
                    .core
                    .interner
                    .lookup(name)
                    .is_some_and(|sym| visible.contains_key(&sym));
                if !already_visible
                    && pat.is_match(name)
                    && !lazy_special_matches.iter().any(|&(n, _)| n == name)
                {
                    lazy_special_matches.push((name, flags));
                }
            }
        }
    }
    for (name, flags) in lazy_special_matches {
        let sym = state.intern(name);
        if !matched.iter().any(|(s, _, _)| *s == sym) {
            matched.push((sym, None, flags));
        }
    }
    let mut status = ExitStatus::SUCCESS;
    for (sym, existing_val, existing_flags) in matched {
        if make_local {
            let target_frame = local_frame_idx(state);
            let exists_in_local = state.core.scopes.frames[target_frame]
                .find_slot(sym)
                .is_some_and(|si| {
                    matches!(
                        state.core.scopes.frames[target_frame].slots[si],
                        ScopeCell::Slot(_)
                    )
                });
            if exists_in_local {
                if let Err(err) = update_slot_flags(
                    state,
                    sym,
                    opts.add_flags,
                    opts.remove_flags,
                    opts.justify_width,
                    true,
                ) {
                    report_var_vm_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                }
            } else {
                let mut new_flags = existing_flags | opts.add_flags;
                new_flags.remove(opts.remove_flags);
                new_flags.remove(VarFlags::READONLY);
                if opts.add_flags.contains(VarFlags::READONLY) {
                    new_flags |= VarFlags::READONLY;
                }
                if opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
                    new_flags.remove(VarFlags::SPECIAL | VarFlags::ARRAY | VarFlags::ASSOC);
                }
                let val_to_set = if opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
                    Some(Value::Scalar(SmallBytes::empty()))
                } else {
                    existing_val
                };
                if let Err(err) = state.core.scopes.declare_local(sym, val_to_set, new_flags) {
                    report_var_state_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                }
            }
        } else if let Err(err) = update_slot_flags(
            state,
            sym,
            opts.add_flags,
            opts.remove_flags,
            opts.justify_width,
            false,
        ) {
            report_var_vm_err(state, world, cmd_name, &err);
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}
