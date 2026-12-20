//! Zsh sticky emulation (`emulate <mode> [-R] [-o opt] -c`) runtime save/apply/restore.

use std::sync::Arc;

use osh_core::{DialectId, SemanticsPolicy, SmallBytes, Symbol, SyntaxOptions};
use osh_state::{
    CallSite, EmulationMode, HotOptions, OptionSnapshot, ScopeKind, ShellState, StickyEmulation,
};
use rustc_hash::FxHashSet;

/// Computes the caller label for `$functrace` (active sourced file, enclosing function, or script/arg0).
/// Records that `callee` is called here, or that a file is sourced.
pub(crate) fn push_call_site(state: &mut ShellState, callee: Option<Symbol>) {
    let site = CallSite {
        caller: current_caller_label(state),
        line: state.current_lineno,
        callee,
        file: state.current_source_file.clone(),
    };
    state.call_trace.push(site);
}

fn current_caller_label(state: &ShellState) -> SmallBytes {
    if let Some(last_ctx) = state.eval_context.last().map(SmallBytes::as_bytes) {
        if last_ctx == b"eval" && state.hot_opt(HotOptions::EVAL_LINENO) {
            return SmallBytes::from("(eval)");
        }
        if last_ctx == b"file"
            && let Some(ref sf) = state.current_source_file
        {
            return sf.clone();
        }
    }
    if let Some(fn_sym) = state.scopes.frames.iter().rev().find_map(|f| match f.kind {
        ScopeKind::Function { name, .. } => {
            ((name.0 as usize) < state.interner.len()).then_some(name)
        }
        _ => None,
    }) {
        return state.interner.resolve_small(fn_sym).clone();
    }
    state
        .current_source_file
        .clone()
        .or_else(|| (!state.arg0.is_empty()).then(|| state.arg0.clone()))
        .unwrap_or_else(|| SmallBytes::from("osh"))
}

/// Snapshot of shell options and active sticky emulation restored when leaving a sticky function.
#[derive(Clone, Debug)]
pub(crate) struct SavedStickyState {
    /// The options and disabled patterns. `None` if the function keeps those it changes.
    options: Option<(OptionSnapshot, FxHashSet<SmallBytes>)>,
    prev_sticky: Option<Box<StickyEmulation>>,
}

/// Applies `sticky` to `state` when entering a function call or autoload, returning a snapshot
/// to restore upon return (or `None` if no save/restore is needed).
pub(crate) fn enter_sticky_emulation(
    state: &mut ShellState,
    callee_sticky: Option<&StickyEmulation>,
) -> Option<Box<SavedStickyState>> {
    match (state.active_sticky.as_deref(), callee_sticky) {
        (None, None) => None,
        (Some(cur), Some(target)) if cur == target => {
            // Identical sticky emulation: do not reset or save options; changes propagate (`B07 #8, #13`).
            None
        }
        (_, Some(target)) => {
            let saved = Box::new(SavedStickyState {
                options: Some((state.save_options(), state.disabled_patterns.clone_inner())),
                prev_sticky: state.active_sticky.take(),
            });
            state.enter_sticky_emulation(target);
            state.active_sticky = Some(Box::new(target.clone()));
            Some(saved)
        }
        (Some(_), None) => {
            // Leaving sticky context into a non-sticky function: inherit current options,
            // clear `active_sticky` during call, and restore `active_sticky` on return.
            let saved = Box::new(SavedStickyState {
                options: None,
                prev_sticky: state.active_sticky.take(),
            });
            Some(saved)
        }
    }
}

/// Enters sticky emulation if either caller or callee has a sticky profile, otherwise applies
/// dialect-switching semantics when `func_dialect` differs from `state.policy.dialect`.
pub(crate) fn apply_func_emulation(
    state: &mut ShellState,
    func_dialect: DialectId,
    callee_sticky: Option<&StickyEmulation>,
) -> Option<Box<SavedStickyState>> {
    if callee_sticky.is_some() || state.active_sticky.is_some() {
        return enter_sticky_emulation(state, callee_sticky);
    }
    if func_dialect != state.policy.dialect {
        let mut policy = SemanticsPolicy::for_dialect(func_dialect);
        policy.local_options = true;
        state.policy = Arc::new(policy);
        state.syntax = SyntaxOptions::for_dialect(func_dialect, state.interactive);
        state.emulation = EmulationMode::for_dialect(func_dialect);
        state.sync_hot_options();
        if func_dialect == DialectId::Posix {
            let _ = state.set_zsh_option("posixtraps", true);
            let _ = state.set_zsh_option("posixbuiltins", true);
            let _ = state.set_zsh_option("shwordsplit", true);
        }
    }
    None
}

/// Restores shell state saved by [`enter_sticky_emulation`].
pub(crate) fn leave_sticky_emulation(state: &mut ShellState, saved: SavedStickyState) {
    if let Some((options, disabled_patterns)) = saved.options {
        state.restore_options(options);
        state.disabled_patterns.replace_from(&disabled_patterns);
    }
    state.active_sticky = saved.prev_sticky;
}
