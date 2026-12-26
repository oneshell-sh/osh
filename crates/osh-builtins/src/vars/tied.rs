//! Zsh `typeset -T` tied scalar/array declarations and special tied parameter rules.

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;

use super::TypesetOpts;
use super::apply::{GLOBAL_FRAME_IDX, local_frame_idx, split_name_val, update_slot_flags};
use super::is_in_function;
use crate::util::{is_valid_ident, write_builtin_stderr};

/// Built-in Zsh special tied `(SCALAR, array)` pairs (always joined with `:`).
pub(super) const SPECIAL_TIED_PAIRS: &[(&[u8], &[u8])] = &[
    (b"PATH", b"path"),
    (b"MANPATH", b"manpath"),
    (b"FPATH", b"fpath"),
    (b"CDPATH", b"cdpath"),
    (b"MAILPATH", b"mailpath"),
    (b"MODULE_PATH", b"module_path"),
    (b"ZSH_EVAL_CONTEXT", b"zsh_eval_context"),
];

/// Looks up whether `name` is one side of a built-in special tied pair, which only Zsh has.
/// Returns `(peer_name, is_scalar)`.
pub(super) fn special_tied_peer(state: &ShellState, name: &[u8]) -> Option<(&'static [u8], bool)> {
    if !state.core.options.supports_tied_vars() {
        return None;
    }
    for &(scalar, array) in SPECIAL_TIED_PAIRS {
        if name == scalar {
            return Some((array, true));
        }
        if name == array {
            return Some((scalar, false));
        }
    }
    None
}

/// Returns `true` if `name` is currently hidden from specialness via `typeset -h`.
pub(super) fn is_hidden_special(state: &ShellState, name: &[u8]) -> bool {
    let Some(sym) = state.core.interner.lookup(name) else {
        return false;
    };
    state
        .core
        .scopes
        .get(sym)
        .is_some_and(|slot| slot.flags.contains(VarFlags::HIDE_SPECIAL))
}

/// Returns `true` when the shell is running in top-level POSIX/`sh` startup emulation
/// (`--dialect posix` or `--emulate sh` before entering a function with `emulate -L sh`),
/// where Zsh does not tie special scalar parameters like `PATH` to lowercase array peers.
pub(super) fn is_posix_sh_startup_emulation(state: &ShellState) -> bool {
    state.core.options.dialect == osh_core::DialectId::Posix
        || (state.core.options.get(osh_core::OptId::PosixBuiltins)
            && state.core.options.word_split_default()
            && !state.core.options.local_options()
            && !is_in_function(state))
}

/// Lazily initializes a special tied parameter pair in global scope if not hidden.
pub(super) fn ensure_special_tied_initialized(state: &mut ShellState, name: &[u8]) -> bool {
    if is_posix_sh_startup_emulation(state) {
        return false;
    }
    let Some((peer_name, is_scalar)) = special_tied_peer(state, name) else {
        return false;
    };
    if is_hidden_special(state, name) || is_hidden_special(state, peer_name) {
        return false;
    }
    let (scalar_name, array_name) = if is_scalar {
        (name, peer_name)
    } else {
        (peer_name, name)
    };
    if scalar_name == b"ZSH_EVAL_CONTEXT" {
        return false;
    }
    let scalar_sym = state.intern(scalar_name);
    let array_sym = state.intern(array_name);
    let already_tied = state.core.scopes.frames[GLOBAL_FRAME_IDX]
        .find_slot(scalar_sym)
        .and_then(
            |i| match &state.core.scopes.frames[GLOBAL_FRAME_IDX].slots[i] {
                ScopeCell::Slot(s) => s.tied_peer,
                _ => None,
            },
        )
        .is_some_and(|(p, _)| p == array_sym);
    if !already_tied {
        let _ = state
            .core
            .scopes
            .tie_vars(scalar_sym, array_sym, b':', false);
        for sym in [scalar_sym, array_sym] {
            if let Some(si) = state.core.scopes.frames[GLOBAL_FRAME_IDX].find_slot(sym)
                && let ScopeCell::Slot(ref mut slot) =
                    state.core.scopes.frames[GLOBAL_FRAME_IDX].slots[si]
            {
                slot.flags |= VarFlags::SPECIAL;
                if slot.value.is_none() {
                    slot.value = Some(if sym == scalar_sym {
                        Value::Scalar(SmallBytes::empty())
                    } else {
                        Value::DenseArray(Vec::new())
                    });
                }
            }
        }
    }
    true
}

pub(super) fn handle_tied_typeset<W: OsWorld>(
    cmd_name: &str,
    rest: &[SmallBytes],
    opts: &TypesetOpts,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if rest.len() < 2 {
        write_builtin_stderr(state, world, cmd_name, "-T requires scalar and array names");
        return Ok(ExitStatus::FAILURE);
    }
    if rest.len() > 3 {
        write_builtin_stderr(state, world, cmd_name, "too many arguments for -T");
        return Ok(ExitStatus::FAILURE);
    }
    let (scalar_name, init_val) = split_name_val(rest[0].as_bytes());
    let (array_name, _) = split_name_val(rest[1].as_bytes());
    if !is_valid_ident(scalar_name) || !is_valid_ident(array_name) {
        write_builtin_stderr(state, world, cmd_name, "not valid in this context");
        return Ok(ExitStatus::FAILURE);
    }
    let sep = match rest.get(2) {
        Some(s) => s.as_bytes().first().copied().unwrap_or(0),
        None => b':',
    };

    let mut is_special_pair = false;
    if !opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
        let scalar_special = special_tied_peer(state, scalar_name)
            .filter(|_| !is_hidden_special(state, scalar_name));
        let array_special =
            special_tied_peer(state, array_name).filter(|_| !is_hidden_special(state, array_name));
        if let Some((expected_arr, true)) = scalar_special
            && (array_name != expected_arr || is_hidden_special(state, array_name))
        {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "{} special parameter can only be tied to special parameter {}",
                    String::from_utf8_lossy(scalar_name),
                    String::from_utf8_lossy(expected_arr),
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if let Some((expected_scalar, false)) = array_special
            && (scalar_name != expected_scalar || is_hidden_special(state, scalar_name))
        {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!(
                    "{} special parameter can only be tied to special parameter {}",
                    String::from_utf8_lossy(array_name),
                    String::from_utf8_lossy(expected_scalar),
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if scalar_special.is_some() || array_special.is_some() {
            if sep != b':' {
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    "cannot change the join character of special tied parameters",
                );
                return Ok(ExitStatus::FAILURE);
            }
            is_special_pair = true;
            ensure_special_tied_initialized(state, scalar_name);
        }
    }

    let is_global = match opts.global_flag {
        Some(g) => g,
        None => is_special_pair,
    };
    let local = opts.force_local || (!is_global && is_in_function(state));
    let scalar_sym = state.intern(scalar_name);
    let array_sym = state.intern(array_name);

    let check_frame = if local {
        local_frame_idx(state)
    } else {
        GLOBAL_FRAME_IDX
    };
    if let Some(si) = state.core.scopes.frames[check_frame].find_slot(scalar_sym)
        && let ScopeCell::Slot(ref slot) = state.core.scopes.frames[check_frame].slots[si]
        && slot.tied_peer.is_some()
        && (slot.flags.contains(VarFlags::ARRAY)
            || matches!(slot.value, Some(Value::DenseArray(_))))
    {
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!(
                "already tied as non-scalar: {}",
                String::from_utf8_lossy(scalar_name)
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    if let Some(si) = state.core.scopes.frames[check_frame].find_slot(array_sym)
        && let ScopeCell::Slot(ref slot) = state.core.scopes.frames[check_frame].slots[si]
        && slot.tied_peer.is_some()
        && !slot.flags.contains(VarFlags::ARRAY)
        && !matches!(slot.value, Some(Value::DenseArray(_)))
    {
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!(
                "already tied as scalar: {}",
                String::from_utf8_lossy(array_name)
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }

    state
        .core
        .scopes
        .tie_vars(scalar_sym, array_sym, sep, local)?;

    if !opts.add_flags.is_empty() || !opts.remove_flags.is_empty() || opts.justify_width.is_some() {
        let scalar_only = VarFlags::EXPORT
            | VarFlags::UPPERCASE
            | VarFlags::LOWERCASE
            | VarFlags::LEFT_JUSTIFY
            | VarFlags::RIGHT_JUSTIFY
            | VarFlags::ZERO_FILL;
        let array_add = opts.add_flags.difference(scalar_only);
        let array_rem = opts.remove_flags.difference(scalar_only);
        update_slot_flags(
            state,
            scalar_sym,
            opts.add_flags,
            opts.remove_flags,
            opts.justify_width,
            local,
        )?;
        if !array_add.is_empty() || !array_rem.is_empty() {
            update_slot_flags(state, array_sym, array_add, array_rem, None, local)?;
        }
    }

    if let Some(val) = init_val {
        let scope = if local {
            AssignScope::Local
        } else {
            AssignScope::Global
        };
        let policy = state.core.options;
        state.core.scopes.set_var(
            scalar_sym,
            Value::Scalar(SmallBytes::from_slice(val)),
            scope,
            &policy,
        )?;
    } else if opts.add_flags.contains(VarFlags::UNIQUE) {
        let frame_idx = if local {
            local_frame_idx(state)
        } else {
            GLOBAL_FRAME_IDX
        };
        let existing = state.core.scopes.frames[frame_idx]
            .find_slot(scalar_sym)
            .and_then(|si| match &state.core.scopes.frames[frame_idx].slots[si] {
                ScopeCell::Slot(s) => s.value.clone(),
                _ => None,
            })
            .or_else(|| {
                state
                    .core
                    .scopes
                    .get(scalar_sym)
                    .and_then(|s| s.value.clone())
            });
        if let Some(existing) = existing {
            let scope = if local {
                AssignScope::Local
            } else {
                AssignScope::Global
            };
            let policy = state.core.options;
            state
                .core
                .scopes
                .set_var(scalar_sym, existing, scope, &policy)?;
        }
    }
    Ok(ExitStatus::SUCCESS)
}

/// Materializes an enabled VM-lazy readonly special parameter (e.g. `EPOCHSECONDS`) into the
/// target scope when unhidden via `typeset +h <name>`, preserving `READONLY | SPECIAL`.
pub(super) fn materialize_unhidden_lazy_special<W: OsWorld>(
    name: &[u8],
    make_local: bool,
    state: &mut ShellState,
    world: &W,
) -> bool {
    if !crate::zmodload_catalog::is_vm_lazy_param(name)
        || !state.session.modules.is_param_feature_enabled(name)
    {
        return false;
    }
    let (val, extra_flags) = match name {
        b"EPOCHSECONDS" => (
            Value::Integer(world.realtime_now().0),
            VarFlags::INTEGER | VarFlags::HIDE,
        ),
        b"EPOCHREALTIME" => {
            let (sec, nsec) = world.realtime_now();
            (
                Value::Scalar(SmallBytes::from(format!("{sec}.{:06}", nsec / 1000))),
                VarFlags::HIDE,
            )
        }
        b"epochtime" => {
            let (sec, nsec) = world.realtime_now();
            (
                Value::DenseArray(vec![
                    SmallBytes::from(sec.to_string()),
                    SmallBytes::from(nsec.to_string()),
                ]),
                VarFlags::ARRAY | VarFlags::HIDE,
            )
        }
        _ => return false,
    };
    let sym = state.intern(name);
    let mut flags = VarFlags::READONLY | VarFlags::SPECIAL | extra_flags;
    let frame_idx = if make_local {
        flags |= VarFlags::LOCAL;
        local_frame_idx(state)
    } else {
        GLOBAL_FRAME_IDX
    };
    state.core.scopes.note_export_sym(sym);
    state.core.scopes.frames[frame_idx].put_slot(osh_state::VarSlot::new(sym, Some(val), flags));
    true
}

/// Handles unhidden readonly special parameter checks when declaring a new local slot.
/// Returns `Ok(true)` if the special was materialized and the caller should skip normal local
/// creation, `Err(ReadonlyVariable)` if assigning to an unhidden readonly special, or `Ok(false)`.
pub(super) fn check_local_special_decl<W: OsWorld>(
    name: &[u8],
    sym: osh_core::Symbol,
    val_present: bool,
    opts: &TypesetOpts,
    state: &mut ShellState,
    world: &W,
) -> Result<bool, VmError> {
    if opts.remove_flags.contains(VarFlags::HIDE_SPECIAL)
        && !val_present
        && materialize_unhidden_lazy_special(name, true, state, world)
    {
        return Ok(true);
    }
    if !opts.add_flags.contains(VarFlags::HIDE_SPECIAL)
        && val_present
        && state.core.scopes.get(sym).is_some_and(|slot| {
            slot.flags.contains(VarFlags::SPECIAL | VarFlags::READONLY)
                && !slot.flags.contains(VarFlags::HIDE_SPECIAL)
        })
    {
        return Err(VmError::State(osh_state::StateError::ReadonlyVariable {
            name: sym,
        }));
    }
    Ok(false)
}
