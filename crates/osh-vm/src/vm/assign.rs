//! Variable, positional, subscript, and special alias-table assignment application.

mod append;
pub(crate) mod array_init;
mod bash_array_init;
pub(super) mod bash_special;
pub(crate) mod slice;
pub(crate) mod sparse;
pub(crate) mod special;
mod special_sync;
mod subscript;

use osh_core::{SmallBytes, Symbol};
use osh_hir::{AssignRhs, AssignScope, AssignTarget, Assignment, HirUnit};
use osh_state::{Message, ScopeCell, Value, VarFlags, check_dense_subscript};
use osh_sys::OsWorld;
use std::sync::Arc;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields_with_glob, expand_word_scalar};
use crate::store_attr::StoreAttr;
use crate::traits::BuiltinDispatcher;
use crate::vm::assign::append::{
    append_value_fallback, apply_array_append_assign, try_append_scalar_in_place,
};
use crate::vm::assign::array_init::eval_array_init_fresh;
use crate::vm::assign::sparse::{apply_nameref_subscript_write, try_assign_uninit_bash_nameref};
use crate::vm::assign::special::{
    AssignOutcome, alias_table_kind, apply_alias_table_assign, apply_functions_table_assign,
    apply_options_table_assign, check_uid_assign, ensure_special_tied_on_assign,
    is_restricted_param, maybe_warn_nested_var,
};
use crate::vm::assign::subscript::apply_subscript_assignment;
pub(crate) use crate::vm::assign::subscript::assign_element;
use crate::vm::{ExecCtx, xtrace};
use osh_state::adopt_text_base;

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum PathVarKind {
    None,
    Upper,
    Lower,
}

/// Applies variable assignments, either permanently or into the active `TempEnv` frame.
pub(crate) fn apply_assignments<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[Assignment],
    env_prefix: bool,
) -> Result<AssignOutcome, VmError> {
    let restricted = ctx.state.core.options.get(osh_core::OptId::Restricted);
    let apply = |ctx: &mut ExecCtx<'_, W, B>, assign: &Assignment| {
        let scope = if env_prefix {
            AssignScope::EnvPrefix
        } else {
            assign.scope
        };
        let outcome = match &assign.target {
            AssignTarget::Var(sym) => {
                apply_var_assignment(ctx, unit, assign, *sym, scope, env_prefix, restricted)?
            }
            AssignTarget::Subscript { var, index } => {
                apply_subscript_assignment(ctx, unit, assign, *var, *index, scope, env_prefix)?;
                AssignOutcome::Ok
            }
        };
        Ok::<_, VmError>((outcome != AssignOutcome::Ok).then_some(outcome))
    };
    let stopped = if xtrace::is_xtrace_active(ctx.state) && !assigns.is_empty() {
        xtrace::trace_assigns(ctx, unit, assigns, apply)?
    } else {
        let mut stopped = None;
        for assign in assigns {
            stopped = apply(ctx, assign)?;
            if stopped.is_some() {
                break;
            }
        }
        stopped
    };
    Ok(stopped.unwrap_or(AssignOutcome::Ok))
}

fn apply_var_assignment<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assign: &Assignment,
    sym: Symbol,
    scope: AssignScope,
    env_prefix: bool,
    restricted: bool,
) -> Result<AssignOutcome, VmError> {
    let plain = StoreAttr::Plain;
    if let Some(name) = ctx.state.core.interner.try_resolve(sym) {
        if restricted && is_restricted_param(name) {
            let msg = if ctx.state.core.options.dialect == osh_core::DialectId::Bash {
                ctx.state.message(Message::Readonly {
                    name: &String::from_utf8_lossy(name),
                })
            } else {
                format!("{}: restricted", String::from_utf8_lossy(name))
            };
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return Ok(AssignOutcome::AbortCommand);
        }
        if !name.is_empty() && name.iter().all(u8::is_ascii_digit) {
            let name_owned = name.to_vec();
            let (val, _) = eval_fresh_rhs(ctx, unit, sym, &assign.rhs, assign.scope, false, plain)?;
            let scalar = val.to_scalar_bytes(b' ');
            if !env_prefix {
                assign_numeric_param(ctx, &name_owned, scalar, assign.append)?;
            }
            return Ok(AssignOutcome::Ok);
        }
    }
    if !env_prefix
        && ctx.state.core.options.dialect == osh_core::DialectId::Bash
        && let Some(name) = ctx.state.core.interner.try_resolve(sym)
    {
        if bash_special::is_bash_noassign_var(name) {
            let _ = eval_fresh_rhs(ctx, unit, sym, &assign.rhs, assign.scope, false, plain)?;
            return Ok(AssignOutcome::Ok);
        }
        if name == b"RANDOM" && !ctx.state.is_bash_dynamic_unset(b"RANDOM") {
            let (val, _) = eval_fresh_rhs(ctx, unit, sym, &assign.rhs, assign.scope, false, plain)?;
            let rhs_bytes = val.to_scalar_bytes(b' ');
            bash_special::seed_bash_random(ctx.state, rhs_bytes.as_bytes());
            return Ok(AssignOutcome::Ok);
        }
        if name == b"POSIXLY_CORRECT" {
            ctx.state.set_bash_option("posix", true);
        } else if name == b"BASH_ARGV0" && !ctx.state.is_bash_dynamic_unset(b"BASH_ARGV0") {
            let (val, _) = eval_fresh_rhs(ctx, unit, sym, &assign.rhs, assign.scope, false, plain)?;
            let rhs_bytes = val.to_scalar_bytes(b' ');
            let next = if assign.append {
                let mut buf = ctx.state.core.arg0.as_bytes().to_vec();
                buf.extend_from_slice(rhs_bytes.as_bytes());
                SmallBytes::from(buf)
            } else {
                rhs_bytes
            };
            ctx.state.core.arg0 = next;
            ctx.state.core.arg0_explicit = true;
            return Ok(AssignOutcome::Ok);
        }
    }
    if !env_prefix
        && ctx.state.core.options.dialect == osh_core::DialectId::Zsh
        && !special::is_posix_sh_startup_emulation(ctx.state)
        && ctx.state.core.interner.try_resolve(sym) == Some(b"argv")
        && ctx.state.core.scopes.try_get(sym)?.is_none()
    {
        let (val, _) = eval_fresh_rhs(ctx, unit, sym, &assign.rhs, assign.scope, false, plain)?;
        let mut next = if assign.append {
            ctx.state.core.scopes.positional_params().to_vec()
        } else {
            Vec::new()
        };
        next.extend(val.as_slice_elements());
        ctx.state.core.scopes.set_positional_params(next);
        return Ok(AssignOutcome::Ok);
    }
    if !env_prefix
        && matches!(assign.rhs, AssignRhs::Array(_))
        && ctx.state.core.scopes.try_get(sym)?.is_none()
        && let Some(alias_kind) = ctx
            .state
            .core
            .interner
            .try_resolve(sym)
            .and_then(alias_table_kind)
    {
        let (val, _) =
            eval_fresh_rhs(ctx, unit, sym, &assign.rhs, AssignScope::Assoc, true, plain)?;
        if let Value::AssocArray(pairs) = val {
            apply_alias_table_assign(ctx, alias_kind, Arc::unwrap_or_clone(pairs), assign.append);
        }
        return Ok(AssignOutcome::Ok);
    }
    if !env_prefix
        && matches!(assign.rhs, AssignRhs::Array(_))
        && ctx.state.core.options.dialect == osh_core::DialectId::Zsh
        && ctx.state.core.scopes.try_get(sym)?.is_none()
        && ctx.state.core.interner.try_resolve(sym) == Some(b"functions")
    {
        let (val, _) =
            eval_fresh_rhs(ctx, unit, sym, &assign.rhs, AssignScope::Assoc, true, plain)?;
        if let Value::AssocArray(pairs) = val {
            apply_functions_table_assign(ctx, Arc::unwrap_or_clone(pairs), assign.append);
        }
        return Ok(AssignOutcome::Ok);
    }
    if !env_prefix
        && matches!(assign.rhs, AssignRhs::Array(_))
        && ctx.state.core.options.dialect == osh_core::DialectId::Zsh
        && ctx.state.core.scopes.try_get(sym)?.is_none()
        && ctx.state.core.interner.try_resolve(sym) == Some(b"options")
    {
        let (val, _) =
            eval_fresh_rhs(ctx, unit, sym, &assign.rhs, AssignScope::Assoc, true, plain)?;
        if let Value::AssocArray(pairs) = val {
            apply_options_table_assign(ctx, Arc::unwrap_or_clone(pairs));
        }
        return Ok(AssignOutcome::Ok);
    }

    if let Some(outcome) = try_assign_uninit_bash_nameref(ctx, unit, assign, sym, scope)? {
        return Ok(outcome);
    }

    let sub_nr = match ctx.state.core.scopes.resolve_nameref_subscript(sym) {
        Ok(res) => res,
        Err(osh_state::StateError::NamerefCycle { .. })
            if ctx.state.core.options.dialect == osh_core::DialectId::Bash =>
        {
            None
        }
        Err(e) => return Err(VmError::Runtime(ctx.state.describe_error(&e))),
    };
    if let Some((target_sym, sub_bytes)) = sub_nr {
        return apply_nameref_subscript_write(
            ctx,
            unit,
            assign,
            sym,
            target_sym,
            sub_bytes.as_bytes(),
            scope,
        );
    }

    // Inspect existing slot metadata without cloning `VarSlot` or its container `Value`.
    let (
        private_non_array,
        hidden_enclosing_private,
        existing_is_readonly,
        existing_is_assoc,
        existing_flags,
        existing_slot_name,
    ) = {
        let existing = match ctx.state.core.scopes.try_get(sym) {
            Ok(slot) => slot,
            Err(osh_state::StateError::NamerefCycle { .. })
                if ctx.state.core.options.dialect == osh_core::DialectId::Bash =>
            {
                return crate::vm::assign::sparse::handle_bash_nameref_cycle_assign(
                    ctx, unit, assign, sym, plain,
                );
            }
            Err(e) => return Err(e.into()),
        };
        match existing {
            Some(slot) => (
                slot.flags.contains(VarFlags::PRIVATE)
                    && !slot.value.as_ref().is_some_and(Value::is_array),
                false,
                slot.flags.contains(VarFlags::READONLY),
                matches!(slot.value, Some(Value::AssocArray(_)))
                    || (slot.value.is_none() && slot.flags.contains(VarFlags::ASSOC)),
                slot.flags,
                Some(slot.name),
            ),
            None => {
                let hidden_priv =
                    scope == AssignScope::Default && ctx.state.core.scopes.has_private_vars && {
                        let active = ctx.state.core.scopes.active_local_frame_idx();
                        ctx.state.core.scopes.frames[..active].iter().any(|frame| {
                            frame.find_slot(sym).is_some_and(|si| {
                                matches!(
                                    &frame.slots[si],
                                    osh_state::ScopeCell::Slot(s)
                                        if s.flags.contains(VarFlags::PRIVATE)
                                )
                            })
                        })
                    };
                (false, hidden_priv, false, false, VarFlags::empty(), None)
            }
        }
    };
    let is_array_rhs = matches!(assign.rhs, AssignRhs::Array(_));
    // Zsh `zsh/param/private`: a hidden enclosing private variable blocks global creation via
    // unqualified assignment from a nested scope, and a private scalar cannot become an array.
    if hidden_enclosing_private {
        let var_name = resolve_var_name_lossy(ctx, sym);
        return Err(VmError::Runtime(format!(
            "{var_name}: can't change parameter attribute"
        )));
    }
    if is_array_rhs && private_non_array {
        let var_name = resolve_var_name_lossy(ctx, sym);
        return Err(VmError::Runtime(format!(
            "{var_name}: attempt to assign array value to non-array"
        )));
    }

    let (uid_name, tied_name, path_kind) = classify_special_var_name(ctx, sym);
    let dialect = ctx.state.core.options.dialect;
    let is_zsh = dialect == osh_core::DialectId::Zsh;
    let attr = if env_prefix && !is_zsh {
        plain
    } else if is_array_rhs {
        StoreAttr::of_elements(existing_flags, dialect)
    } else {
        StoreAttr::of(existing_flags, dialect)
    };
    let existing_is_numeric = StoreAttr::of(existing_flags, dialect).is_numeric();

    if assign.append
        && let AssignRhs::Array(items) = &assign.rhs
    {
        return apply_array_append_assign(
            ctx,
            unit,
            sym,
            items,
            scope,
            assign.scope,
            env_prefix,
            existing_is_assoc,
            uid_name,
            tied_name,
            path_kind,
        );
    }

    if !assign.append
        && !env_prefix
        && !existing_is_readonly
        && dialect == osh_core::DialectId::Bash
        && let AssignRhs::Array(items) = &assign.rhs
    {
        let outcome = crate::vm::assign::bash_array_init::apply_bash_array_init_fresh(
            ctx,
            unit,
            sym,
            items,
            scope,
            assign.scope,
            existing_is_assoc,
            attr,
        )?;
        sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
        return Ok(outcome);
    }

    let (mut val, mut clear_numeric) = eval_fresh_rhs(
        ctx,
        unit,
        sym,
        &assign.rhs,
        assign.scope,
        is_array_rhs && existing_is_assoc,
        attr,
    )?;

    if assign.append {
        if uid_name.is_none()
            && !existing_is_numeric
            && !clear_numeric
            && try_append_scalar_in_place(
                ctx, sym, &mut val, scope, env_prefix, tied_name, path_kind, attr,
            )?
        {
            return Ok(AssignOutcome::Ok);
        }
        let (appended, demoted) = append_value_fallback(ctx, sym, val, attr)?;
        val = appended;
        clear_numeric |= demoted;
    } else if matches!(val, Value::DenseArray(_) | Value::SparseArray(_)) && existing_is_numeric {
        clear_numeric = true;
    }

    if let Some(uid_bytes) = uid_name
        && !check_uid_assign(ctx.state, ctx.world, uid_bytes, &val)
    {
        return Ok(AssignOutcome::AbortCommand);
    }
    if !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var(ctx.state, ctx.world, sym, &val);
    }
    if clear_numeric && is_zsh {
        clear_numeric_flags(ctx, sym);
    }
    if !env_prefix
        && scope == AssignScope::Default
        && ctx.state.core.options.dialect == osh_core::DialectId::Zsh
        && let Some(name_bytes) = tied_name
    {
        ensure_special_tied_on_assign(ctx.state, name_bytes);
    }
    if let Some(name) = ctx.state.core.interner.try_resolve(sym) {
        crate::vm::assign::special::normalize_ifs_assign(ctx.state, ctx.world, name, &mut val);
        if !env_prefix {
            bash_special::validate_bash_xtracefd_assign(ctx.state, ctx.world, name, &val);
        }
    }
    if existing_is_readonly {
        let var_name = resolve_var_name_lossy(ctx, existing_slot_name.unwrap_or(sym));
        let msg = ctx.state.message(Message::Readonly { name: &var_name });
        if ctx.state.core.options.get(osh_core::OptId::ContinueOnError) {
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return Ok(AssignOutcome::AbortCommand);
        }
        return Err(VmError::Runtime(msg));
    }
    if !env_prefix
        && scope == AssignScope::Default
        && existing_flags.is_empty()
        && let Value::Scalar(s) = val
    {
        if let Some(rem) = ctx
            .state
            .core
            .scopes
            .try_set_plain_scalar(sym, s, scope, &ctx.state.core.options)
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?
        {
            ctx.state
                .core
                .scopes
                .set_var(sym, Value::Scalar(rem), scope, &ctx.state.core.options)
                .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
        }
    } else {
        ctx.state
            .core
            .scopes
            .set_var(sym, val, scope, &ctx.state.core.options)
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    }
    sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
    bash_special::sync_bash_ignoreeof(ctx.state, sym, env_prefix);
    if !env_prefix {
        special_sync::sync_zgdbm_after_whole_assign(ctx, sym, assign.append)?;
    }
    Ok(AssignOutcome::Ok)
}

fn classify_special_var_name<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> (Option<&'static [u8]>, Option<&'static [u8]>, PathVarKind) {
    let Some(name) = ctx.state.core.interner.try_resolve(sym) else {
        return (None, None, PathVarKind::None);
    };
    let uid = match name {
        b"UID" => Some(b"UID".as_slice()),
        b"EUID" => Some(b"EUID".as_slice()),
        _ => None,
    };
    let tied = match name {
        b"PATH" => Some(b"PATH".as_slice()),
        b"path" => Some(b"path".as_slice()),
        b"MANPATH" => Some(b"MANPATH".as_slice()),
        b"manpath" => Some(b"manpath".as_slice()),
        b"FPATH" => Some(b"FPATH".as_slice()),
        b"fpath" => Some(b"fpath".as_slice()),
        b"CDPATH" => Some(b"CDPATH".as_slice()),
        b"cdpath" => Some(b"cdpath".as_slice()),
        b"MAILPATH" => Some(b"MAILPATH".as_slice()),
        b"mailpath" => Some(b"mailpath".as_slice()),
        b"MODULE_PATH" => Some(b"MODULE_PATH".as_slice()),
        b"module_path" => Some(b"module_path".as_slice()),
        _ => None,
    };
    let path_kind = match name {
        b"PATH" => PathVarKind::Upper,
        b"path" => PathVarKind::Lower,
        _ => PathVarKind::None,
    };
    (uid, tied, path_kind)
}

pub(super) fn sync_path_after_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    path_kind: PathVarKind,
    sym: Symbol,
    scope: AssignScope,
    env_prefix: bool,
) {
    match path_kind {
        PathVarKind::None => {}
        PathVarKind::Upper => {
            ctx.state.core.path_table.clear();
            if ctx.state.core.options.dialect == osh_core::DialectId::Zsh
                && !env_prefix
                && !special::is_posix_sh_startup_emulation(ctx.state)
            {
                let scalar = ctx
                    .state
                    .core
                    .scopes
                    .get(sym)
                    .and_then(|s| s.value.as_ref())
                    .map(|v| v.to_scalar_bytes(b':'))
                    .unwrap_or_default();
                let elems: Vec<SmallBytes> = if scalar.is_empty() {
                    Vec::new()
                } else {
                    scalar
                        .as_bytes()
                        .split(|&b| b == b':')
                        .map(SmallBytes::from_slice)
                        .collect()
                };
                let path_sym = ctx.state.intern_str("path");
                let _ = ctx.state.core.scopes.set_var(
                    path_sym,
                    Value::DenseArray(elems),
                    scope,
                    &ctx.state.core.options,
                );
            }
        }
        PathVarKind::Lower => {
            if ctx.state.core.options.dialect == osh_core::DialectId::Zsh
                && !env_prefix
                && !special::is_posix_sh_startup_emulation(ctx.state)
            {
                ctx.state.core.path_table.clear();
                let joined = ctx
                    .state
                    .core
                    .scopes
                    .get(sym)
                    .and_then(|s| s.value.as_ref())
                    .map(|v| v.to_scalar_bytes(b':'))
                    .unwrap_or_default();
                let path_upper = ctx.state.intern_str("PATH");
                let _ = ctx.state.core.scopes.set_var(
                    path_upper,
                    Value::Scalar(joined),
                    scope,
                    &ctx.state.core.options,
                );
            }
        }
    }
    if !env_prefix {
        special::normalize_region_highlight_if_zle(ctx.state, sym);
    }
}

pub(super) fn resolve_var_name_lossy<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> String {
    ctx.state
        .core
        .interner
        .try_resolve(sym)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

fn assign_numeric_param<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    scalar: SmallBytes,
    append: bool,
) -> Result<(), VmError> {
    let Some(idx) = std::str::from_utf8(name)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return Ok(());
    };
    if idx == 0 {
        if append {
            let mut buf = Vec::with_capacity(ctx.state.core.arg0.len() + scalar.len());
            buf.extend_from_slice(ctx.state.core.arg0.as_bytes());
            buf.extend_from_slice(scalar.as_bytes());
            ctx.state.core.arg0 = SmallBytes::from(buf);
        } else {
            ctx.state.core.arg0 = scalar;
        }
        return Ok(());
    }
    let mut params = ctx.state.core.scopes.positional_params().to_vec();
    if params.len() < idx {
        check_dense_subscript(i64::try_from(idx).unwrap_or(i64::MAX))?;
        params.resize(idx, SmallBytes::empty());
    }
    let slot = &mut params[idx - 1];
    if append {
        let mut buf = Vec::with_capacity(slot.len() + scalar.len());
        buf.extend_from_slice(slot.as_bytes());
        buf.extend_from_slice(scalar.as_bytes());
        *slot = SmallBytes::from(buf);
    } else {
        *slot = scalar;
    }
    ctx.state.core.scopes.set_positional_params(params);
    Ok(())
}

fn eval_fresh_rhs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    rhs: &AssignRhs,
    scope: AssignScope,
    existing_is_assoc: bool,
    attr: StoreAttr,
) -> Result<(Value, bool), VmError> {
    match rhs {
        AssignRhs::Scalar(word_id) => {
            if ctx.state.core.options.get(osh_core::OptId::GlobAssign) && !existing_is_assoc {
                let raw_word = expand_word_scalar(ctx, unit, *word_id)?;
                xtrace::record_scalar(ctx, raw_word.as_bytes());
                if raw_word
                    .as_bytes()
                    .iter()
                    .any(|&b| matches!(b, b'*' | b'?' | b'['))
                {
                    let fields =
                        expand_word_fields_with_glob(ctx, unit, *word_id, GlobMode::Normal)?;
                    if fields.len() > 1 {
                        return Ok((Value::DenseArray(fields), attr.is_numeric()));
                    }
                    if let Some(single) = fields.into_iter().next() {
                        return Ok((Value::Scalar(single), attr.is_numeric()));
                    }
                }
                let val = attr.scalar(raw_word, |text| coerce_scalar_to_arith(ctx, text, 0))?;
                return Ok((val, false));
            }
            let raw = crate::expand::bash_ops::expand_bash_word_scalar(ctx, unit, *word_id)?;
            xtrace::record_scalar(ctx, raw.as_bytes());
            let val = attr.scalar(raw, |text| {
                let number = coerce_scalar_to_arith(ctx, text, 0)?;
                adopt_text_base(ctx.state, sym, text);
                Ok(number)
            })?;
            Ok((val, false))
        }
        AssignRhs::Array(items) => Ok((
            eval_array_init_fresh(ctx, unit, items, scope, existing_is_assoc, attr)?,
            false,
        )),
    }
}

pub(super) fn clear_numeric_flags<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
) {
    for frame in ctx.state.core.scopes.frames.iter_mut().rev() {
        if let Some(si) = frame.find_slot(sym)
            && let ScopeCell::Slot(ref mut slot) = frame.slots[si]
        {
            slot.flags.remove(VarFlags::INTEGER | VarFlags::FLOAT);
            break;
        }
    }
}

pub(super) fn is_special_assign_name(name: &[u8]) -> bool {
    name.is_empty()
        || name.iter().all(u8::is_ascii_digit)
        || matches!(
            name,
            b"UID"
                | b"EUID"
                | b"PATH"
                | b"path"
                | b"MANPATH"
                | b"manpath"
                | b"FPATH"
                | b"fpath"
                | b"CDPATH"
                | b"cdpath"
                | b"MAILPATH"
                | b"mailpath"
                | b"MODULE_PATH"
                | b"module_path"
                | b"RANDOM"
                | b"POSIXLY_CORRECT"
        )
}

pub(super) fn try_exec_simple_arith_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[Assignment],
) -> Result<bool, VmError> {
    if assigns.len() != 1
        || ctx.state.core.options.get(osh_core::OptId::Restricted)
        || ctx.state.core.options.get(osh_core::OptId::GlobAssign)
        || xtrace::is_xtrace_active(ctx.state)
    {
        return Ok(false);
    }
    let a = &assigns[0];
    let (AssignTarget::Var(sym), AssignRhs::Scalar(wid), false) = (&a.target, &a.rhs, a.append)
    else {
        return Ok(false);
    };
    let Some(name) = ctx.state.core.interner.try_resolve(*sym) else {
        return Ok(false);
    };
    if is_special_assign_name(name)
        || matches!(name, b"IFS" | b"BASH_ARGV0" | b"BASH_XTRACEFD")
        || (ctx.state.core.options.dialect == osh_core::DialectId::Bash
            && bash_special::is_bash_noassign_var(name))
        || !ctx
            .state
            .core
            .scopes
            .is_plain_scalar_slot(*sym, ctx.state.core.options.allexport())
    {
        return Ok(false);
    }
    let Some((word, _)) = unit.word(*wid) else {
        return Ok(false);
    };
    let [osh_hir::WordPart::Arith(arith_id)] = word.parts.as_slice() else {
        return Ok(false);
    };
    if word.concat_override.is_some() {
        return Ok(false);
    }
    let val = crate::arith::eval_arith(ctx, unit, *arith_id)?;
    ctx.state.core.last_arith_val = val.as_last_result();
    let s = val.to_small_bytes();
    if let Some(rem) = ctx
        .state
        .core
        .scopes
        .try_set_plain_scalar(*sym, s, AssignScope::Default, &ctx.state.core.options)
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?
    {
        ctx.state
            .core
            .scopes
            .set_var(
                *sym,
                Value::Scalar(rem),
                AssignScope::Default,
                &ctx.state.core.options,
            )
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    }
    Ok(true)
}
