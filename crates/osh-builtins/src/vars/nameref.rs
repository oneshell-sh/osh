//! Bash 5.3 `declare -n` / `declare +n` / nameref-following variable declarations.

use osh_core::{ExitStatus, SmallBytes, Symbol};
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::apply::{GLOBAL_FRAME_IDX, TypesetOpts, local_frame_idx, report_var_state_err};
use super::subscript::{apply_typeset_subscript, split_bash_subscript};
use crate::util::{is_valid_ident, write_builtin_stderr, write_shell_stderr};

/// Emits a dialect-appropriate `not a valid identifier` diagnostic.
pub(super) fn report_invalid_ident<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &str,
    shown_bytes: &[u8],
    name_b: &[u8],
) {
    let text = String::from_utf8_lossy(shown_bytes);
    let message = if state.policy.dialect != osh_core::DialectId::Zsh
        || name_b.first().is_some_and(u8::is_ascii_digit)
    {
        state.message(osh_state::Message::NotIdentifier { text: &text })
    } else {
        format!("not valid in this context: {text}")
    };
    write_builtin_stderr(state, world, cmd_name, &message);
}

/// Returns `true` when `val` is a valid Bash nameref target (`ident` or `ident[sub]`).
pub(super) fn valid_nameref_value(val: &[u8]) -> bool {
    if val.is_empty() {
        return false;
    }
    if is_valid_ident(val) {
        return true;
    }
    split_bash_subscript(val, false).is_some_and(|(_, sub)| !sub.is_empty())
}

fn is_self_ref(name: &[u8], rhs: &[u8]) -> bool {
    rhs == name || split_bash_subscript(rhs, false).is_some_and(|(base, _)| base == name)
}

fn format_nameref_str(state: &ShellState, target: Symbol, sub: Option<&SmallBytes>) -> SmallBytes {
    if state.scopes.is_empty_nameref_target(target) {
        return SmallBytes::empty();
    }
    let Some(t) = state.interner.try_resolve(target) else {
        return SmallBytes::empty();
    };
    match sub {
        Some(s) => {
            let mut buf = Vec::with_capacity(t.len() + s.len() + 2);
            buf.extend_from_slice(t);
            buf.push(b'[');
            buf.extend_from_slice(s.as_bytes());
            buf.push(b']');
            SmallBytes::from(buf)
        }
        None => SmallBytes::from_slice(t),
    }
}

fn bind_nameref_value(
    state: &mut ShellState,
    frame_idx: usize,
    sym: Symbol,
    rhs: &[u8],
    flags: VarFlags,
) {
    if let Some((base, sub)) = split_bash_subscript(rhs, false) {
        let target = state.intern(base);
        state.scopes.declare_nameref_in_frame(
            frame_idx,
            sym,
            target,
            Some(SmallBytes::from_slice(sub)),
            flags,
        );
    } else {
        let target = state.intern(rhs);
        state
            .scopes
            .declare_nameref_in_frame(frame_idx, sym, target, None, flags);
    }
}

fn target_frame_for_noref(
    state: &ShellState,
    sym: Symbol,
    make_local: bool,
    global_flag: Option<bool>,
) -> (usize, Option<(usize, usize)>) {
    let is_global = global_flag == Some(true) || !make_local || !state.in_function();
    if !is_global {
        let lf = local_frame_idx(state);
        let loc = state.scopes.frames[lf].find_slot(sym).map(|si| (lf, si));
        if loc.is_some() {
            return (lf, loc);
        }
        if lf > GLOBAL_FRAME_IDX
            && matches!(
                state.scopes.frames[lf - 1].kind,
                osh_state::ScopeKind::TempEnv
            )
            && let Some(ti) = state.scopes.frames[lf - 1].find_slot(sym)
        {
            return (lf, Some((lf - 1, ti)));
        }
        return (lf, None);
    }
    let mode = state.policy.scope_mode;
    if global_flag == Some(true) {
        let loc = state.scopes.frames[GLOBAL_FRAME_IDX]
            .find_slot(sym)
            .map(|si| (GLOBAL_FRAME_IDX, si));
        return (GLOBAL_FRAME_IDX, loc);
    }
    let loc = state.scopes.find_cell_in_visible_frames(sym, mode);
    let fi = loc.map_or(GLOBAL_FRAME_IDX, |(f, _)| f);
    (fi, loc)
}

/// Handles `declare -n`, `declare +n`, or `declare`/`readonly`/`export` targeting a nameref.
///
/// Returns `Ok(Some(resolved))` if the caller should continue declaring `resolved` (with nameref
/// redirected or attribute removed), `Ok(None)` if handled completely, or `Err(...)` on VM error.
#[expect(
    clippy::too_many_arguments,
    reason = "nameref declaration needs command context, target name/rhs, options, and eval host"
)]
pub(super) fn process_bash_nameref<W: OsWorld>(
    cmd_name: &str,
    name_b: &[u8],
    val_opt: Option<&[u8]>,
    append: bool,
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    status: &mut ExitStatus,
) -> Result<Option<SmallBytes>, VmError> {
    if opts.nameref {
        if !is_valid_ident(name_b) {
            let text = String::from_utf8_lossy(name_b);
            if split_bash_subscript(name_b, false).is_some() {
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{text}: reference variable cannot be an array"),
                );
            } else {
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("`{text}': not a valid identifier"),
                );
            }
            *status = ExitStatus::FAILURE;
            return Ok(None);
        }

        let sym = state.intern(name_b);
        let (target_fi, existing_loc) =
            target_frame_for_noref(state, sym, make_local, opts.global_flag);
        let existing_cell = existing_loc.map(|(fi, si)| &state.scopes.frames[fi].slots[si]);

        match existing_cell {
            Some(ScopeCell::Slot(s)) if s.flags.contains(VarFlags::READONLY) => {
                report_var_state_err(
                    state,
                    world,
                    cmd_name,
                    &osh_state::StateError::ReadonlyVariable { name: sym },
                );
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            Some(ScopeCell::Nameref { flags, .. }) if flags.contains(VarFlags::READONLY) => {
                let text = String::from_utf8_lossy(name_b);
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{text}: readonly variable"),
                );
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            _ => {}
        }

        let old_flags = match existing_cell {
            Some(ScopeCell::Slot(s)) => s.flags,
            Some(ScopeCell::Nameref { flags, .. }) => *flags,
            _ => VarFlags::empty(),
        };
        let existing_scalar_val: Option<SmallBytes> = match existing_cell {
            Some(ScopeCell::Slot(s)) => s.value.as_ref().map(|v| v.to_scalar_bytes(b' ')),
            Some(ScopeCell::Nameref {
                target, subscript, ..
            }) => {
                let cur = format_nameref_str(state, *target, subscript.as_ref());
                (!cur.is_empty()).then_some(cur)
            }
            _ => None,
        };
        let existing_is_array = matches!(
            existing_cell,
            Some(ScopeCell::Slot(s))
                if s.flags.intersects(VarFlags::ARRAY | VarFlags::ASSOC)
                    || s.value.as_ref().is_some_and(Value::is_array)
        );
        let existing_is_nameref = matches!(existing_cell, Some(ScopeCell::Nameref { .. }));
        let base_flags = if existing_is_nameref {
            old_flags
        } else {
            old_flags & VarFlags::LOCAL
        };
        let merged_flags = (base_flags | opts.add_flags).difference(opts.remove_flags)
            | if make_local && opts.global_flag != Some(true) && state.in_function() {
                VarFlags::LOCAL
            } else {
                VarFlags::empty()
            };

        if let Some(raw_rhs) = val_opt {
            // `declare -in b='a[0]'` evaluates arithmetic before setting nameref target.
            let mut eff_rhs = if append {
                let mut buf = existing_scalar_val
                    .as_ref()
                    .map(|b| b.as_bytes().to_vec())
                    .unwrap_or_default();
                buf.extend_from_slice(raw_rhs);
                SmallBytes::from(buf)
            } else {
                SmallBytes::from_slice(raw_rhs)
            };
            if opts.add_flags.contains(VarFlags::INTEGER) && !existing_is_nameref {
                if let Ok(val) = host.eval_arith(state, world, eff_rhs.as_bytes()) {
                    eff_rhs = val.to_small_bytes();
                    if !valid_nameref_value(eff_rhs.as_bytes()) {
                        *status = ExitStatus::FAILURE;
                        return Ok(None);
                    }
                } else {
                    *status = ExitStatus::FAILURE;
                    return Ok(None);
                }
            }
            if eff_rhs.is_empty() {
                write_builtin_stderr(state, world, cmd_name, "`': not a valid identifier");
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            if !valid_nameref_value(eff_rhs.as_bytes()) {
                let text = String::from_utf8_lossy(eff_rhs.as_bytes());
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("`{text}': invalid variable name for name reference"),
                );
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            if existing_is_array {
                let text = String::from_utf8_lossy(name_b);
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{text}: reference variable cannot be an array"),
                );
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            if is_self_ref(name_b, eff_rhs.as_bytes()) {
                let text = String::from_utf8_lossy(name_b);
                if !state.in_function() || opts.global_flag == Some(true) {
                    let msg = format!("{text}: nameref variable self references not allowed");
                    if append {
                        write_shell_stderr(state, world, &msg);
                    } else {
                        write_builtin_stderr(state, world, cmd_name, &msg);
                    }
                    *status = ExitStatus::FAILURE;
                    return Ok(None);
                }
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("warning: {text}: circular name reference"),
                );
                write_shell_stderr(
                    state,
                    world,
                    &format!("warning: {text}: circular name reference"),
                );
            }
            bind_nameref_value(state, target_fi, sym, eff_rhs.as_bytes(), merged_flags);
            return Ok(None);
        }

        if existing_is_array {
            let text = String::from_utf8_lossy(name_b);
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!("{text}: reference variable cannot be an array"),
            );
            *status = ExitStatus::FAILURE;
            return Ok(None);
        }

        // `declare -n foo` without `=value`.
        if existing_is_nameref {
            state.scopes.update_nameref_cell(
                target_fi,
                sym,
                None,
                opts.add_flags,
                opts.remove_flags,
            );
            return Ok(None);
        }
        if let Some(existing_rhs) = existing_scalar_val {
            if existing_rhs.is_empty() {
                let empty_sym = state.intern(b"");
                state.scopes.declare_nameref_empty(
                    sym,
                    empty_sym,
                    merged_flags,
                    opts.global_flag == Some(true) || !make_local,
                );
                return Ok(None);
            }
            if !valid_nameref_value(existing_rhs.as_bytes()) {
                let text = String::from_utf8_lossy(existing_rhs.as_bytes());
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("`{text}': invalid variable name for name reference"),
                );
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            if is_self_ref(name_b, existing_rhs.as_bytes()) {
                let text = String::from_utf8_lossy(name_b);
                if !state.in_function() || opts.global_flag == Some(true) {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        &format!("{text}: nameref variable self references not allowed"),
                    );
                    *status = ExitStatus::FAILURE;
                    return Ok(None);
                }
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("warning: {text}: circular name reference"),
                );
                write_shell_stderr(
                    state,
                    world,
                    &format!("warning: {text}: circular name reference"),
                );
            }
            bind_nameref_value(state, target_fi, sym, existing_rhs.as_bytes(), merged_flags);
            return Ok(None);
        }
        let empty_sym = state.intern(b"");
        state.scopes.declare_nameref_empty(
            sym,
            empty_sym,
            merged_flags,
            opts.global_flag == Some(true) || !make_local,
        );
        return Ok(None);
    }

    // Handle `declare +n`.
    if opts.remove_nameref {
        let Some(sym) = state.interner.lookup(name_b) else {
            return Ok(Some(SmallBytes::from_slice(name_b)));
        };
        let mode = state.policy.scope_mode;
        let nr_info = if make_local && opts.global_flag != Some(true) && state.in_function() {
            let lf = local_frame_idx(state);
            state
                .scopes
                .lookup_nameref_in_frame(lf, sym)
                .map(|(_, t, sub, f)| (lf, t, sub.cloned(), f))
        } else {
            state
                .scopes
                .lookup_nameref_cell(sym, mode)
                .map(|(fi, _, t, sub, f)| (fi, t, sub.cloned(), f))
        };
        let Some((nr_fi, target, sub_opt, nr_flags)) = nr_info else {
            return Ok(Some(SmallBytes::from_slice(name_b)));
        };
        let has_target = !state.scopes.is_empty_nameref_target(target);
        if nr_flags.contains(VarFlags::READONLY) && has_target {
            let text = String::from_utf8_lossy(name_b);
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!("{text}: readonly variable"),
            );
            *status = ExitStatus::FAILURE;
            return Ok(None);
        }
        let old_str = has_target.then(|| format_nameref_str(state, target, sub_opt.as_ref()));
        let applies_to_target =
            val_opt.is_some() || !opts.add_flags.is_empty() || !opts.remove_flags.is_empty();
        if has_target && sub_opt.is_none() && applies_to_target {
            state.scopes.remove_nameref_attr(
                nr_fi,
                sym,
                old_str,
                VarFlags::empty(),
                VarFlags::empty(),
            );
            let target_str = format_nameref_str(state, target, None);
            return Ok(Some(target_str));
        }
        if let Some(new_val) = val_opt
            && has_target
            && let Some(sub) = sub_opt
        {
            let target_b = state
                .interner
                .try_resolve(target)
                .unwrap_or_default()
                .to_vec();
            let _ = apply_typeset_subscript(
                cmd_name,
                &target_b,
                sub.as_bytes(),
                new_val,
                append,
                opts,
                false,
                state,
                world,
                host,
            )?;
            state.scopes.remove_nameref_attr(
                nr_fi,
                sym,
                old_str,
                VarFlags::empty(),
                VarFlags::empty(),
            );
            return Ok(None);
        }
        state
            .scopes
            .remove_nameref_attr(nr_fi, sym, old_str, opts.add_flags, opts.remove_flags);
        return Ok(None);
    }

    // Neither `-n` nor `+n`: check subscripted nameref removal or follow nameref chain.
    let assoc_noexpand = state.get_bash_shopt("assoc_expand_once") == Some(true);
    if let Some((base, _)) = split_bash_subscript(name_b, assoc_noexpand) {
        if let Some(base_sym) = state.interner.lookup(base)
            && let Some((nr_fi, _, target, _, nr_flags)) = state
                .scopes
                .lookup_nameref_cell(base_sym, state.policy.scope_mode)
        {
            if nr_flags.contains(VarFlags::READONLY)
                && !state.scopes.is_empty_nameref_target(target)
            {
                let text = String::from_utf8_lossy(base);
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{text}: readonly variable"),
                );
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            let text = String::from_utf8_lossy(base);
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!("warning: {text}: removing nameref attribute"),
            );
            state.scopes.remove_nameref_attr(
                nr_fi,
                base_sym,
                None,
                VarFlags::empty(),
                VarFlags::empty(),
            );
        }
        return Ok(Some(SmallBytes::from_slice(name_b)));
    }

    let Some(sym) = state.interner.lookup(name_b) else {
        return Ok(Some(SmallBytes::from_slice(name_b)));
    };
    let (target_sym, sub_opt, is_empty_nr, nr_frame) =
        match state.scopes.resolve_nameref_for_declare(
            sym,
            state.policy.scope_mode,
            make_local,
            opts.global_flag == Some(true),
        ) {
            Ok(res) => res,
            Err(_) => {
                let text = String::from_utf8_lossy(name_b);
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("warning: {text}: maximum nameref depth (8) exceeded"),
                );
                return Ok(Some(SmallBytes::from_slice(name_b)));
            }
        };

    if is_empty_nr {
        let nr_fi = nr_frame.unwrap_or(GLOBAL_FRAME_IDX);
        let nr_flags = state
            .scopes
            .lookup_nameref_in_frame(nr_fi, target_sym)
            .map_or(VarFlags::empty(), |(_, _, _, f)| f);
        if nr_flags.contains(VarFlags::READONLY) && val_opt.is_some() {
            let text =
                String::from_utf8_lossy(state.interner.try_resolve(target_sym).unwrap_or(name_b));
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!("{text}: readonly variable"),
            );
            *status = ExitStatus::FAILURE;
            return Ok(None);
        }
        if val_opt.is_none() && !opts.array && !opts.assoc && !opts.remove_flags.is_empty() {
            return Ok(None);
        }
        if (opts.array || opts.assoc) && val_opt.is_none() {
            state.scopes.remove_nameref_attr(
                nr_fi,
                target_sym,
                None,
                opts.add_flags,
                opts.remove_flags,
            );
            return Ok(Some(SmallBytes::from_slice(name_b)));
        }
        if let Some(raw_rhs) = val_opt {
            if opts.array || opts.assoc || (raw_rhs.starts_with(b"(") && raw_rhs.ends_with(b")")) {
                let text = String::from_utf8_lossy(
                    state.interner.try_resolve(target_sym).unwrap_or(name_b),
                );
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("warning: {text}: removing nameref attribute"),
                );
                state.scopes.remove_nameref_attr(
                    nr_fi,
                    target_sym,
                    None,
                    VarFlags::empty(),
                    VarFlags::empty(),
                );
                return Ok(Some(SmallBytes::from_slice(name_b)));
            }
            if !valid_nameref_value(raw_rhs) {
                let text = String::from_utf8_lossy(raw_rhs);
                if state.in_function()
                    && opts.global_flag != Some(true)
                    && opts.add_flags.is_empty()
                    && opts.remove_flags.is_empty()
                {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        &format!("`{text}': invalid variable name for name reference"),
                    );
                } else {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        &format!("`{text}': not a valid identifier"),
                    );
                    if !state.in_function() {
                        let _ = state
                            .scopes
                            .unset_nameref_self(target_sym, state.policy.scope_mode);
                    }
                }
                *status = ExitStatus::FAILURE;
                return Ok(None);
            }
            let target_b = state.interner.try_resolve(target_sym).unwrap_or(name_b);
            if is_self_ref(target_b, raw_rhs) {
                let text = String::from_utf8_lossy(target_b);
                if !state.in_function() || opts.global_flag == Some(true) {
                    let msg = format!("{text}: nameref variable self references not allowed");
                    if append {
                        write_shell_stderr(state, world, &msg);
                    } else {
                        write_builtin_stderr(state, world, cmd_name, &msg);
                    }
                    *status = ExitStatus::FAILURE;
                    return Ok(None);
                }
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("warning: {text}: circular name reference"),
                );
            }
            if let Some((base, sub)) = split_bash_subscript(raw_rhs, false) {
                let nt = state.intern(base);
                state.scopes.update_nameref_cell(
                    nr_fi,
                    target_sym,
                    Some((nt, Some(SmallBytes::from_slice(sub)))),
                    opts.add_flags,
                    opts.remove_flags,
                );
            } else {
                let nt = state.intern(raw_rhs);
                state.scopes.update_nameref_cell(
                    nr_fi,
                    target_sym,
                    Some((nt, None)),
                    opts.add_flags,
                    opts.remove_flags,
                );
            }
            return Ok(None);
        }
        state.scopes.update_nameref_cell(
            nr_fi,
            target_sym,
            None,
            opts.add_flags,
            opts.remove_flags,
        );
        return Ok(None);
    }

    if let Some(sub) = sub_opt {
        if let Some(v) = val_opt {
            let target_b = state
                .interner
                .try_resolve(target_sym)
                .unwrap_or_default()
                .to_vec();
            if !apply_typeset_subscript(
                cmd_name,
                &target_b,
                sub.as_bytes(),
                v,
                append,
                opts,
                false,
                state,
                world,
                host,
            )? {
                *status = ExitStatus::FAILURE;
            }
        } else if matches!(cmd_name, "readonly" | "export") {
            return Ok(Some(format_nameref_str(state, target_sym, Some(&sub))));
        }
        return Ok(None);
    }

    if target_sym != sym {
        let resolved = state
            .interner
            .try_resolve(target_sym)
            .map(SmallBytes::from_slice)
            .unwrap_or_else(|| SmallBytes::from_slice(name_b));
        return Ok(Some(resolved));
    }

    Ok(Some(SmallBytes::from_slice(name_b)))
}
