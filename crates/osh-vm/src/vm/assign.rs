//! Variable, positional, subscript, and special alias-table assignment application.

mod array_init;
mod slice;
pub(crate) mod special;

use osh_core::{Fd, SmallBytes, Symbol};
use osh_hir::{ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, HirUnit};
use osh_state::{ScopeCell, Value, VarFlags};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{
    GlobMode, expand_word_fields, expand_word_fields_with_glob, expand_word_scalar,
};
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::slice::{apply_indexed_or_slice_assign, apply_scalar_subscript_assign};
use crate::vm::assign::special::{
    AssignOutcome, alias_table_kind, apply_alias_table_assign, apply_functions_table_assign,
    check_uid_assign, define_function_from_body, get_alias_entry, is_restricted_param,
    maybe_warn_nested_var, set_alias_entry,
};

/// Applies variable assignments, either permanently or into the active `TempEnv` frame.
pub(crate) fn apply_assignments<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[Assignment],
    env_prefix: bool,
) -> Result<AssignOutcome, VmError> {
    let restricted = ctx.state.hot_opt(osh_state::HotOptions::RESTRICTED);
    for assign in assigns {
        let scope = if env_prefix {
            AssignScope::EnvPrefix
        } else {
            assign.scope
        };
        match &assign.target {
            AssignTarget::Var(sym) => {
                if let Some(name) = ctx.state.interner.try_resolve(*sym) {
                    if restricted && is_restricted_param(name) {
                        let msg = format!("osh: {}: restricted\n", String::from_utf8_lossy(name));
                        let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                        return Ok(AssignOutcome::AbortCommand);
                    }
                    if !name.is_empty() && name.iter().all(u8::is_ascii_digit) {
                        let name_owned = name.to_vec();
                        let (val, _, _) = eval_assign_rhs(
                            ctx,
                            unit,
                            &assign.rhs,
                            assign.scope,
                            false,
                            false,
                            false,
                            false,
                            None,
                        )?;
                        let scalar = val.to_scalar_bytes(b' ');
                        if !env_prefix {
                            assign_numeric_param(ctx, &name_owned, scalar, assign.append);
                        }
                        continue;
                    }
                }
                if !env_prefix
                    && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                    && ctx.state.interner.try_resolve(*sym) == Some(b"argv")
                    && ctx
                        .state
                        .scopes
                        .try_get(*sym, ctx.state.policy.scope_mode)?
                        .is_none()
                {
                    let (val, _, _) = eval_assign_rhs(
                        ctx,
                        unit,
                        &assign.rhs,
                        assign.scope,
                        false,
                        false,
                        false,
                        false,
                        None,
                    )?;
                    let mut next = if assign.append {
                        ctx.state.scopes.positional_params().to_vec()
                    } else {
                        Vec::new()
                    };
                    next.extend(val.as_slice_elements());
                    ctx.state.scopes.set_positional_params(next);
                    continue;
                }
                if !env_prefix
                    && matches!(assign.rhs, AssignRhs::Array(_))
                    && ctx
                        .state
                        .scopes
                        .try_get(*sym, ctx.state.policy.scope_mode)?
                        .is_none()
                    && let Some(alias_kind) = ctx
                        .state
                        .interner
                        .try_resolve(*sym)
                        .and_then(alias_table_kind)
                {
                    let (val, _, _) = eval_assign_rhs(
                        ctx,
                        unit,
                        &assign.rhs,
                        AssignScope::Assoc,
                        true,
                        false,
                        false,
                        false,
                        None,
                    )?;
                    if let Value::AssocArray(pairs) = val {
                        apply_alias_table_assign(ctx, alias_kind, pairs, assign.append);
                    }
                    continue;
                }
                if !env_prefix
                    && matches!(assign.rhs, AssignRhs::Array(_))
                    && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                    && ctx
                        .state
                        .scopes
                        .try_get(*sym, ctx.state.policy.scope_mode)?
                        .is_none()
                    && ctx.state.interner.try_resolve(*sym) == Some(b"functions")
                {
                    let (val, _, _) = eval_assign_rhs(
                        ctx,
                        unit,
                        &assign.rhs,
                        AssignScope::Assoc,
                        true,
                        false,
                        false,
                        false,
                        None,
                    )?;
                    if let Value::AssocArray(pairs) = val {
                        apply_functions_table_assign(ctx, pairs, assign.append);
                    }
                    continue;
                }
                let existing_slot_clone = ctx
                    .state
                    .scopes
                    .try_get(*sym, ctx.state.policy.scope_mode)?
                    .cloned();
                // Zsh `zsh/param/private`: a private scalar cannot be converted to an array by assignment.
                if matches!(assign.rhs, AssignRhs::Array(_))
                    && let Some(ref slot) = existing_slot_clone
                    && slot.flags.contains(VarFlags::PRIVATE)
                    && !matches!(
                        slot.value,
                        Some(Value::DenseArray(_) | Value::SparseArray(_) | Value::AssocArray(_))
                    )
                {
                    let var_name = ctx
                        .state
                        .interner
                        .try_resolve(*sym)
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .unwrap_or_default();
                    return Err(VmError::Runtime(format!(
                        "{var_name}: attempt to assign array value to non-array"
                    )));
                }
                let existing_is_assoc = matches!(assign.rhs, AssignRhs::Array(_))
                    && existing_slot_clone
                        .as_ref()
                        .is_some_and(|slot| matches!(slot.value, Some(Value::AssocArray(_))));
                let existing_is_int = existing_slot_clone
                    .as_ref()
                    .is_some_and(|slot| slot.flags.contains(VarFlags::INTEGER));
                let existing_is_float = existing_slot_clone
                    .as_ref()
                    .is_some_and(|slot| slot.flags.contains(VarFlags::FLOAT));
                let existing_is_numeric = existing_is_int || existing_is_float;
                let existing_val_ref = existing_slot_clone.as_ref().and_then(|s| s.value.as_ref());
                let (mut val, mut clear_numeric, already_appended) = eval_assign_rhs(
                    ctx,
                    unit,
                    &assign.rhs,
                    assign.scope,
                    existing_is_assoc,
                    existing_is_numeric,
                    existing_is_int,
                    assign.append,
                    existing_val_ref,
                )?;
                if assign.append && !already_appended {
                    let (appended, demoted) = append_value(ctx, *sym, val)?;
                    val = appended;
                    clear_numeric |= demoted;
                } else if !assign.append
                    && matches!(val, Value::DenseArray(_))
                    && existing_is_numeric
                {
                    clear_numeric = true;
                }
                let resolved_name = ctx.state.interner.try_resolve(*sym).map(<[u8]>::to_vec);
                if let Some(name_bytes) = resolved_name.as_deref()
                    && !check_uid_assign(ctx.world, name_bytes, &val)
                {
                    return Ok(AssignOutcome::AbortCommand);
                }
                if !env_prefix && scope == AssignScope::Default {
                    maybe_warn_nested_var(ctx.state, ctx.world, *sym, &val);
                }
                if clear_numeric {
                    clear_numeric_flags(ctx, *sym);
                }
                if !env_prefix
                    && scope == AssignScope::Default
                    && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                    && let Some(name_bytes) = resolved_name.as_deref()
                {
                    crate::vm::assign::special::ensure_special_tied_on_assign(
                        ctx.state, name_bytes,
                    );
                }
                let policy = ctx.state.policy.clone();
                ctx.state
                    .scopes
                    .set_var(*sym, val.clone(), scope, &policy)?;
                if let Some(name_bytes) = resolved_name.as_deref() {
                    if name_bytes == b"PATH" {
                        ctx.state.path_cache.clear();
                        if ctx.state.policy.dialect == osh_core::DialectId::Zsh && !env_prefix {
                            let scalar = val.to_scalar_bytes(b':');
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
                            let _ = ctx.state.scopes.set_var(
                                path_sym,
                                Value::DenseArray(elems),
                                scope,
                                &policy,
                            );
                        }
                    } else if name_bytes == b"path"
                        && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                        && !env_prefix
                    {
                        ctx.state.path_cache.clear();
                        let joined = val.to_scalar_bytes(b':');
                        let path_upper = ctx.state.intern_str("PATH");
                        let _ = ctx.state.scopes.set_var(
                            path_upper,
                            Value::Scalar(joined),
                            scope,
                            &policy,
                        );
                    }
                }
            }
            AssignTarget::Subscript { var, index } => {
                let is_array_rhs = matches!(assign.rhs, AssignRhs::Array(_));
                let rhs_elems: Vec<SmallBytes> = match &assign.rhs {
                    AssignRhs::Scalar(w) => vec![expand_word_scalar(ctx, unit, *w)?],
                    AssignRhs::Array(items) => {
                        let mut parts = Vec::new();
                        for item in items {
                            if let ArrayInitItem::Value(w) = item {
                                parts.extend(expand_word_fields(ctx, unit, *w)?);
                            }
                        }
                        parts
                    }
                };
                let rhs = if rhs_elems.len() == 1 && !is_array_rhs {
                    rhs_elems[0].clone()
                } else {
                    Value::DenseArray(rhs_elems.clone()).to_scalar_bytes(b' ')
                };
                let policy = ctx.state.policy.clone();
                let existing_slot = ctx.state.scopes.try_get(*var, policy.scope_mode)?;
                if !env_prefix
                    && policy.dialect == osh_core::DialectId::Zsh
                    && existing_slot.is_none()
                    && ctx.state.interner.try_resolve(*var) == Some(b"argv")
                {
                    let key = expand_word_scalar(ctx, unit, *index)?;
                    let mut params = ctx.state.scopes.positional_params().to_vec();
                    apply_indexed_or_slice_assign(
                        ctx,
                        "argv",
                        &mut params,
                        key.as_bytes(),
                        &rhs_elems,
                        &rhs,
                        is_array_rhs,
                        assign.append,
                    )?;
                    ctx.state.scopes.set_positional_params(params);
                    continue;
                }
                if existing_slot.is_none()
                    && let Some(alias_kind) = ctx
                        .state
                        .interner
                        .try_resolve(*var)
                        .and_then(alias_table_kind)
                {
                    let key = expand_assoc_key_word(ctx, unit, *index)?;
                    let ksym = ctx.state.intern(key.as_bytes());
                    let next_val = if assign.append {
                        let mut buf = get_alias_entry(ctx, alias_kind, ksym)
                            .map(|b| b.as_bytes().to_vec())
                            .unwrap_or_default();
                        buf.extend_from_slice(rhs.as_bytes());
                        SmallBytes::from(buf)
                    } else {
                        rhs
                    };
                    set_alias_entry(ctx, alias_kind, ksym, next_val);
                    continue;
                }
                if existing_slot.is_none()
                    && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                    && ctx.state.interner.try_resolve(*var) == Some(b"functions")
                {
                    let key = expand_assoc_key_word(ctx, unit, *index)?;
                    if !key.is_empty() {
                        define_function_from_body(ctx, key.as_bytes(), rhs.as_bytes());
                    }
                    continue;
                }
                let var_name = ctx
                    .state
                    .interner
                    .try_resolve(*var)
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                let mut container =
                    existing_slot
                        .and_then(|s| s.value.clone())
                        .unwrap_or_else(|| {
                            if scope == AssignScope::Assoc {
                                Value::AssocArray(FxHashMap::default())
                            } else {
                                Value::DenseArray(Vec::new())
                            }
                        });
                match &mut container {
                    Value::AssocArray(_) => {
                        let key = expand_assoc_key_word(ctx, unit, *index)?;
                        if is_array_rhs
                            || key.as_bytes().starts_with(b"(I)")
                            || key.as_bytes().starts_with(b"(i)")
                            || key.as_bytes().starts_with(b"(R)")
                            || key.as_bytes().starts_with(b"(r)")
                        {
                            return Err(VmError::Runtime(format!(
                                "{var_name}: attempt to set slice of associative array"
                            )));
                        }
                        let next_val = if assign.append {
                            let mut buf = container
                                .get_assoc(key.as_bytes())
                                .map(|b| b.as_bytes().to_vec())
                                .unwrap_or_default();
                            buf.extend_from_slice(rhs.as_bytes());
                            SmallBytes::from(buf)
                        } else {
                            rhs
                        };
                        container.set_assoc(key, next_val);
                    }
                    Value::DenseArray(elems) => {
                        let key = expand_word_scalar(ctx, unit, *index)?;
                        apply_indexed_or_slice_assign(
                            ctx,
                            &var_name,
                            elems,
                            key.as_bytes(),
                            &rhs_elems,
                            &rhs,
                            is_array_rhs,
                            assign.append,
                        )?;
                    }
                    Value::Integer(_) | Value::Float(_) => {
                        if is_array_rhs {
                            return Err(VmError::Runtime(format!(
                                "{var_name}: attempt to assign array value to non-array"
                            )));
                        }
                        if assign.append {
                            return Err(VmError::Runtime(
                                "attempt to add to slice of a numeric variable".to_owned(),
                            ));
                        }
                        let key = expand_word_scalar(ctx, unit, *index)?;
                        let as_str = container.to_scalar_bytes(b' ');
                        let updated = apply_scalar_subscript_assign(
                            ctx,
                            &var_name,
                            &as_str,
                            key.as_bytes(),
                            &rhs,
                            false,
                        )?;
                        container = Value::Scalar(updated);
                    }
                    Value::Scalar(cur) => {
                        if is_array_rhs {
                            return Err(VmError::Runtime(format!(
                                "{var_name}: attempt to assign array value to non-array"
                            )));
                        }
                        let key = expand_word_scalar(ctx, unit, *index)?;
                        *cur = apply_scalar_subscript_assign(
                            ctx,
                            &var_name,
                            cur,
                            key.as_bytes(),
                            &rhs,
                            assign.append,
                        )?;
                    }
                    Value::SparseArray(_) => {
                        let key = expand_word_scalar(ctx, unit, *index)?;
                        let idx = coerce_scalar_to_arith(ctx, key.as_bytes(), 0)?.to_int();
                        let next_val = if assign.append {
                            let mut buf = container
                                .get_indexed(idx, policy.array_base)
                                .map(|b| b.as_bytes().to_vec())
                                .unwrap_or_default();
                            buf.extend_from_slice(rhs.as_bytes());
                            SmallBytes::from(buf)
                        } else {
                            rhs
                        };
                        container.set_indexed(idx, policy.array_base, next_val);
                    }
                }
                if !env_prefix && scope == AssignScope::Default {
                    maybe_warn_nested_var(ctx.state, ctx.world, *var, &container);
                }
                ctx.state.scopes.set_var(*var, container, scope, &policy)?;
            }
        }
    }
    Ok(AssignOutcome::Ok)
}

fn assign_numeric_param<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    scalar: SmallBytes,
    append: bool,
) {
    let Some(idx) = std::str::from_utf8(name)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return;
    };
    if idx == 0 {
        if append {
            let mut buf = Vec::with_capacity(ctx.state.arg0.len() + scalar.len());
            buf.extend_from_slice(ctx.state.arg0.as_bytes());
            buf.extend_from_slice(scalar.as_bytes());
            ctx.state.arg0 = SmallBytes::from(buf);
        } else {
            ctx.state.arg0 = scalar;
        }
        return;
    }
    let mut params = ctx.state.scopes.positional_params().to_vec();
    if params.len() < idx {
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
    ctx.state.scopes.set_positional_params(params);
}

#[expect(
    clippy::too_many_arguments,
    reason = "assignment RHS evaluation needs scope, existing type, and append state"
)]
fn eval_assign_rhs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    rhs: &AssignRhs,
    scope: AssignScope,
    existing_is_assoc: bool,
    existing_is_numeric: bool,
    existing_is_int: bool,
    is_append: bool,
    existing_val: Option<&Value>,
) -> Result<(Value, bool, bool), VmError> {
    match rhs {
        AssignRhs::Scalar(word_id) => {
            if ctx.state.hot_opt(osh_state::HotOptions::GLOB_ASSIGN) && !existing_is_assoc {
                let raw_word = expand_word_scalar(ctx, unit, *word_id)?;
                if raw_word
                    .as_bytes()
                    .iter()
                    .any(|&b| matches!(b, b'*' | b'?' | b'['))
                {
                    let fields =
                        expand_word_fields_with_glob(ctx, unit, *word_id, GlobMode::Normal)?;
                    if fields.len() > 1 {
                        return Ok((Value::DenseArray(fields), existing_is_numeric, false));
                    }
                    if let Some(single) = fields.into_iter().next() {
                        return Ok((Value::Scalar(single), existing_is_numeric, false));
                    }
                }
                if existing_is_numeric {
                    let av = coerce_scalar_to_arith(ctx, raw_word.as_bytes(), 0)?;
                    return Ok((
                        if existing_is_int {
                            Value::Integer(av.to_int())
                        } else {
                            Value::Float(av.to_float())
                        },
                        false,
                        false,
                    ));
                }
                return Ok((Value::Scalar(raw_word), false, false));
            }
            let raw = expand_word_scalar(ctx, unit, *word_id)?;
            if existing_is_numeric {
                let av = coerce_scalar_to_arith(ctx, raw.as_bytes(), 0)?;
                return Ok((
                    if existing_is_int {
                        Value::Integer(av.to_int())
                    } else {
                        Value::Float(av.to_float())
                    },
                    false,
                    false,
                ));
            }
            Ok((Value::Scalar(raw), false, false))
        }
        AssignRhs::Array(items) => array_init::eval_array_init(
            ctx,
            unit,
            items,
            scope,
            existing_is_assoc,
            is_append,
            existing_val,
        ),
    }
}

fn clear_numeric_flags<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
) {
    for frame in ctx.state.scopes.frames.iter_mut().rev() {
        if let Some(si) = frame.find_slot(sym)
            && let ScopeCell::Slot(ref mut slot) = frame.slots[si]
        {
            slot.flags.remove(VarFlags::INTEGER | VarFlags::FLOAT);
            break;
        }
    }
}

/// Returns `(merged_value, demoted_numeric_to_array)`.
fn append_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    rhs: Value,
) -> Result<(Value, bool), VmError> {
    let existing = ctx
        .state
        .scopes
        .try_get(sym, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.clone());
    let Some(old) = existing else {
        return Ok((rhs, false));
    };
    let ksh_arrays = ctx.state.policy.array_base == osh_core::ArrayBase::ZeroBased;
    match (old, rhs) {
        (Value::DenseArray(mut a), Value::DenseArray(b)) => {
            a.extend(b);
            Ok((Value::DenseArray(a), false))
        }
        (Value::DenseArray(mut a), other) => {
            let s = other.to_scalar_bytes(b' ');
            if ksh_arrays {
                if a.is_empty() {
                    a.push(s);
                } else {
                    let mut buf = a[0].as_bytes().to_vec();
                    buf.extend_from_slice(s.as_bytes());
                    a[0] = SmallBytes::from(buf);
                }
            } else {
                a.push(s);
            }
            Ok((Value::DenseArray(a), false))
        }
        (Value::AssocArray(mut a), Value::AssocArray(b)) => {
            a.extend(b);
            Ok((Value::AssocArray(a), false))
        }
        (Value::AssocArray(_), other) => Ok((Value::Scalar(other.to_scalar_bytes(b' ')), false)),
        (Value::Integer(n), Value::DenseArray(b)) => {
            let mut out = Vec::with_capacity(1 + b.len());
            out.push(SmallBytes::from(n.to_string()));
            out.extend(b);
            Ok((Value::DenseArray(out), true))
        }
        (Value::Float(f), Value::DenseArray(b)) => {
            let mut out = Vec::with_capacity(1 + b.len());
            out.push(SmallBytes::from(format!("{f}")));
            out.extend(b);
            Ok((Value::DenseArray(out), true))
        }
        (Value::Scalar(s), Value::DenseArray(b)) => {
            let mut out = Vec::with_capacity(1 + b.len());
            out.push(s);
            out.extend(b);
            Ok((Value::DenseArray(out), false))
        }
        (Value::Integer(n), other) => {
            let add_val = coerce_scalar_to_arith(ctx, other.to_scalar_bytes(b' ').as_bytes(), 0)?;
            Ok((Value::Integer(n.wrapping_add(add_val.to_int())), false))
        }
        (Value::Float(f), other) => {
            let add_val = coerce_scalar_to_arith(ctx, other.to_scalar_bytes(b' ').as_bytes(), 0)?;
            Ok((Value::Float(f + add_val.to_float()), false))
        }
        (old_scalar, new_scalar) => {
            let a = old_scalar.to_scalar_bytes(b' ');
            let b = new_scalar.to_scalar_bytes(b' ');
            let mut out = Vec::with_capacity(a.len() + b.len());
            out.extend_from_slice(a.as_bytes());
            out.extend_from_slice(b.as_bytes());
            Ok((Value::Scalar(SmallBytes::from(out)), false))
        }
    }
}
