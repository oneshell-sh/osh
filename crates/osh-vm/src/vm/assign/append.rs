//! In-place `+=` append handlers for arrays, associative arrays, scalars, and numeric variables.

use osh_core::{NulPolicy, SmallBytes, Symbol};
use osh_hir::{ArrayInitItem, AssignScope, HirUnit};
use osh_state::{InPlaceOutcome, Value, strip_nul_bytes};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::array_init::{
    apply_assoc_delta, apply_indexed_delta, eval_assoc_array_delta, eval_indexed_array_delta,
    promote_existing_to_dense,
};
use crate::vm::assign::special::{
    AssignOutcome, check_uid_assign, ensure_special_tied_on_assign, maybe_warn_nested_var,
    maybe_warn_nested_var_kind,
};
use crate::vm::assign::{PathVarKind, clear_numeric_flags, sync_path_after_assign};

#[expect(
    clippy::too_many_arguments,
    reason = "in-place array append needs target metadata, special-var flags, and scope"
)]
pub(super) fn apply_array_append_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    items: &[ArrayInitItem],
    scope: AssignScope,
    rhs_scope: AssignScope,
    env_prefix: bool,
    existing_is_assoc: bool,
    uid_name: Option<&'static [u8]>,
    tied_name: Option<&'static [u8]>,
    path_kind: PathVarKind,
) -> Result<AssignOutcome, VmError> {
    let is_assoc =
        rhs_scope == AssignScope::Assoc || (rhs_scope != AssignScope::Array && existing_is_assoc);
    let strip_nuls = ctx.state.policy.nul_in_scalar == NulPolicy::StripSilent;

    if is_assoc {
        let mut delta = Some(eval_assoc_array_delta(ctx, unit, items)?);
        if uid_name.is_none() {
            if !env_prefix && scope == AssignScope::Default {
                maybe_warn_nested_var_kind(ctx.state, ctx.world, sym, "association");
            }
            if !env_prefix
                && scope == AssignScope::Default
                && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                && let Some(name_bytes) = tied_name
            {
                ensure_special_tied_on_assign(ctx.state, name_bytes);
            }
            let outcome =
                ctx.state
                    .scopes
                    .mutate_var_in_place(sym, scope, &ctx.state.policy, |val| {
                        let Value::AssocArray(map) = val else {
                            return false;
                        };
                        if let Some(d) = delta.take() {
                            apply_assoc_delta(map, d, strip_nuls);
                        }
                        true
                    })?;
            if outcome == InPlaceOutcome::Mutated {
                sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
                return Ok(AssignOutcome::Ok);
            }
        }
        let mut map = match ctx
            .state
            .scopes
            .try_get(sym, ctx.state.policy.scope_mode)?
            .and_then(|s| s.value.as_ref())
        {
            Some(Value::AssocArray(old)) => (**old).clone(),
            _ => FxHashMap::default(),
        };
        if let Some(d) = delta {
            apply_assoc_delta(&mut map, d, false);
        }
        let val = Value::AssocArray(Box::new(map));
        if let Some(uid_bytes) = uid_name
            && !check_uid_assign(ctx.world, uid_bytes, &val)
        {
            return Ok(AssignOutcome::AbortCommand);
        }
        if uid_name.is_some() && !env_prefix && scope == AssignScope::Default {
            maybe_warn_nested_var(ctx.state, ctx.world, sym, &val);
        }
        ctx.state
            .scopes
            .set_var(sym, val, scope, &ctx.state.policy)?;
        sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
        return Ok(AssignOutcome::Ok);
    }

    let mut delta = Some(eval_indexed_array_delta(ctx, unit, items)?);
    let base = ctx.state.policy.array_base;
    if uid_name.is_none() {
        if !env_prefix && scope == AssignScope::Default {
            maybe_warn_nested_var_kind(ctx.state, ctx.world, sym, "array");
        }
        if !env_prefix
            && scope == AssignScope::Default
            && ctx.state.policy.dialect == osh_core::DialectId::Zsh
            && let Some(name_bytes) = tied_name
        {
            ensure_special_tied_on_assign(ctx.state, name_bytes);
        }
        let outcome =
            ctx.state
                .scopes
                .mutate_var_in_place(sym, scope, &ctx.state.policy, |val| {
                    let Value::DenseArray(elems) = val else {
                        return false;
                    };
                    if let Some(d) = delta.take() {
                        apply_indexed_delta(elems, d, base, strip_nuls);
                    }
                    true
                })?;
        if outcome == InPlaceOutcome::Mutated {
            sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
            return Ok(AssignOutcome::Ok);
        }
    }

    let (mut elems, demoted) = {
        let existing = ctx
            .state
            .scopes
            .try_get(sym, ctx.state.policy.scope_mode)?
            .and_then(|s| s.value.as_ref());
        promote_existing_to_dense(existing)
    };
    if let Some(d) = delta {
        apply_indexed_delta(&mut elems, d, base, false);
    }
    let val = Value::DenseArray(elems);
    if let Some(uid_bytes) = uid_name
        && !check_uid_assign(ctx.world, uid_bytes, &val)
    {
        return Ok(AssignOutcome::AbortCommand);
    }
    if uid_name.is_some() && !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var(ctx.state, ctx.world, sym, &val);
    }
    if demoted {
        clear_numeric_flags(ctx, sym);
    }
    ctx.state
        .scopes
        .set_var(sym, val, scope, &ctx.state.policy)?;
    sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
    Ok(AssignOutcome::Ok)
}

pub(super) fn try_append_scalar_in_place<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    rhs: &mut Value,
    scope: AssignScope,
    env_prefix: bool,
    tied_name: Option<&'static [u8]>,
    path_kind: PathVarKind,
) -> Result<bool, VmError> {
    let kind_label = {
        let Some(existing) = ctx
            .state
            .scopes
            .try_get(sym, ctx.state.policy.scope_mode)?
            .and_then(|s| s.value.as_ref())
        else {
            return Ok(false);
        };
        match (existing, &*rhs) {
            (Value::DenseArray(_), _) => "array",
            (Value::Scalar(_), Value::Scalar(_)) => "scalar",
            (Value::AssocArray(_), Value::AssocArray(_)) => "association",
            (Value::AssocArray(_), _) => "scalar",
            _ => return Ok(false),
        }
    };

    if !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var_kind(ctx.state, ctx.world, sym, kind_label);
    }
    if !env_prefix
        && scope == AssignScope::Default
        && ctx.state.policy.dialect == osh_core::DialectId::Zsh
        && let Some(name_bytes) = tied_name
    {
        ensure_special_tied_on_assign(ctx.state, name_bytes);
    }

    let ksh_arrays = ctx.state.policy.array_base == osh_core::ArrayBase::ZeroBased;
    let strip_nuls = ctx.state.policy.nul_in_scalar == NulPolicy::StripSilent;
    let outcome = ctx
        .state
        .scopes
        .mutate_var_in_place(sym, scope, &ctx.state.policy, |val| match val {
            Value::DenseArray(a) => {
                match std::mem::take(rhs) {
                    Value::DenseArray(b) => {
                        if strip_nuls {
                            a.extend(b.into_iter().map(strip_nul_bytes));
                        } else {
                            a.extend(b);
                        }
                    }
                    other => {
                        let s = other.to_scalar_bytes(b' ');
                        let s = if strip_nuls { strip_nul_bytes(s) } else { s };
                        if ksh_arrays {
                            if a.is_empty() {
                                a.push(s);
                            } else {
                                let mut buf = Vec::with_capacity(a[0].len() + s.len());
                                buf.extend_from_slice(a[0].as_bytes());
                                buf.extend_from_slice(s.as_bytes());
                                a[0] = SmallBytes::from(buf);
                            }
                        } else {
                            a.push(s);
                        }
                    }
                }
                true
            }
            Value::Scalar(cur) if matches!(rhs, Value::Scalar(_)) => {
                let Value::Scalar(add) = std::mem::take(rhs) else {
                    return false;
                };
                let add = if strip_nuls {
                    strip_nul_bytes(add)
                } else {
                    add
                };
                if !add.is_empty() {
                    let mut buf = Vec::with_capacity(cur.len() + add.len());
                    buf.extend_from_slice(cur.as_bytes());
                    buf.extend_from_slice(add.as_bytes());
                    *cur = SmallBytes::from(buf);
                }
                true
            }
            Value::AssocArray(a) => {
                match std::mem::take(rhs) {
                    Value::AssocArray(b) => {
                        if strip_nuls {
                            a.extend(
                                (*b).into_iter()
                                    .map(|(k, v)| (strip_nul_bytes(k), strip_nul_bytes(v))),
                            );
                        } else {
                            a.extend(*b);
                        }
                    }
                    other => {
                        let s = other.to_scalar_bytes(b' ');
                        let s = if strip_nuls { strip_nul_bytes(s) } else { s };
                        *val = Value::Scalar(s);
                    }
                }
                true
            }
            _ => false,
        })?;
    if outcome == InPlaceOutcome::Mutated {
        sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
        return Ok(true);
    }
    Ok(false)
}

/// Fallback merge for `+=` when in-place mutation does not apply (unset, numeric, local shadow).
pub(super) fn append_value_fallback<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    rhs: Value,
) -> Result<(Value, bool), VmError> {
    let existing = ctx
        .state
        .scopes
        .try_get(sym, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.as_ref());
    let Some(old) = existing else {
        return Ok((rhs, false));
    };
    let ksh_arrays = ctx.state.policy.array_base == osh_core::ArrayBase::ZeroBased;
    match (old, rhs) {
        (Value::DenseArray(a), Value::DenseArray(b)) => {
            let mut out = a.clone();
            out.extend(b);
            Ok((Value::DenseArray(out), false))
        }
        (Value::DenseArray(a), other) => {
            let mut out = a.clone();
            let s = other.to_scalar_bytes(b' ');
            if ksh_arrays {
                if out.is_empty() {
                    out.push(s);
                } else {
                    let mut buf = out[0].as_bytes().to_vec();
                    buf.extend_from_slice(s.as_bytes());
                    out[0] = SmallBytes::from(buf);
                }
            } else {
                out.push(s);
            }
            Ok((Value::DenseArray(out), false))
        }
        (Value::AssocArray(a), Value::AssocArray(b)) => {
            let mut out = (**a).clone();
            out.extend(*b);
            Ok((Value::AssocArray(Box::new(out)), false))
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
            out.push(s.clone());
            out.extend(b);
            Ok((Value::DenseArray(out), false))
        }
        (Value::Integer(n), other) => {
            let n = *n;
            let rhs_bytes = other.to_scalar_bytes(b' ');
            let add_val = coerce_scalar_to_arith(ctx, rhs_bytes.as_bytes(), 0)?;
            Ok((Value::Integer(n.wrapping_add(add_val.to_int())), false))
        }
        (Value::Float(f), other) => {
            let f = *f;
            let rhs_bytes = other.to_scalar_bytes(b' ');
            let add_val = coerce_scalar_to_arith(ctx, rhs_bytes.as_bytes(), 0)?;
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
