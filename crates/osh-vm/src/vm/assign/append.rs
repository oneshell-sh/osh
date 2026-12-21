//! In-place `+=` append handlers for arrays, associative arrays, scalars, and numeric variables.

use osh_core::{DialectId, NulPolicy, SmallBytes, Symbol};
use osh_hir::{ArrayInitItem, AssignScope, HirUnit};
use osh_state::{InPlaceOutcome, Value, strip_nul_bytes};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;
use std::sync::Arc;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::store_attr::StoreAttr;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::array_init::{
    apply_assoc_delta, apply_indexed_delta, apply_sparse_delta, eval_assoc_array_delta,
    eval_indexed_array_delta, promote_existing_to_dense, promote_existing_to_sparse,
};
use crate::vm::assign::slice::concat_bytes;
use crate::vm::assign::special::{
    AssignOutcome, check_uid_assign, ensure_special_tied_on_assign, maybe_warn_nested_var,
    maybe_warn_nested_var_kind,
};
use crate::vm::assign::{PathVarKind, clear_numeric_flags, sync_path_after_assign};

fn prepare_in_place_append<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    scope: AssignScope,
    env_prefix: bool,
    kind_label: &str,
    tied_name: Option<&'static [u8]>,
) {
    if !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var_kind(ctx.state, ctx.world, sym, kind_label);
        if ctx.state.core.options.dialect == DialectId::Zsh
            && let Some(name_bytes) = tied_name
        {
            ensure_special_tied_on_assign(ctx.state, name_bytes);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "fallback array append commit carries target symbol, scope, and special-var metadata"
)]
fn commit_array_append_fallback<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    val: Value,
    scope: AssignScope,
    env_prefix: bool,
    uid_name: Option<&'static [u8]>,
    path_kind: PathVarKind,
    demoted: bool,
) -> Result<AssignOutcome, VmError> {
    if let Some(uid_bytes) = uid_name
        && !check_uid_assign(ctx.state, ctx.world, uid_bytes, &val)
    {
        return Ok(AssignOutcome::AbortCommand);
    }
    if uid_name.is_some() && !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var(ctx.state, ctx.world, sym, &val);
    }
    if demoted && ctx.state.core.options.dialect == DialectId::Zsh {
        clear_numeric_flags(ctx, sym);
    }
    ctx.state
        .core
        .scopes
        .set_var(sym, val, scope, &ctx.state.core.options)
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
    Ok(AssignOutcome::Ok)
}

fn append_scalar_to_dense(elems: &mut Vec<SmallBytes>, s: SmallBytes, ksh_arrays: bool) {
    if ksh_arrays && !elems.is_empty() {
        elems[0] = concat_bytes(elems[0].as_bytes(), s.as_bytes());
    } else {
        elems.push(s);
    }
}

/// Appends to the element the bare name of a Bash associative array stands for.
fn append_to_key_zero(
    map: &mut FxHashMap<SmallBytes, SmallBytes>,
    s: &SmallBytes,
    attr: StoreAttr,
) {
    let first = map.entry(SmallBytes::from(b"0".as_slice())).or_default();
    *first = attr.append(first, s);
}

fn prepend_scalar_to_dense(head: SmallBytes, tail: Vec<SmallBytes>) -> Vec<SmallBytes> {
    let mut out = Vec::with_capacity(1 + tail.len());
    out.push(head);
    out.extend(tail);
    out
}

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
    let strip_nuls = ctx.state.core.options.nul_in_scalar() == NulPolicy::StripSilent;
    let attr = StoreAttr::of_elements(
        StoreAttr::flags_of(ctx.state, sym),
        ctx.state.core.options.dialect,
    );

    if is_assoc {
        let mut delta = Some(eval_assoc_array_delta(ctx, unit, items)?.convert(ctx, attr)?);
        if uid_name.is_none() {
            prepare_in_place_append(ctx, sym, scope, env_prefix, "association", tied_name);
            let outcome = ctx.state.core.scopes.mutate_var_in_place(
                sym,
                scope,
                ctx.state.core.options.allexport(),
                |val| {
                    let Value::AssocArray(map) = val else {
                        return false;
                    };
                    if let Some(d) = delta.take() {
                        apply_assoc_delta(Arc::make_mut(map), d, attr, strip_nuls);
                    }
                    true
                },
            )?;
            if outcome == InPlaceOutcome::Mutated {
                sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
                if !env_prefix {
                    crate::vm::assign::special_sync::sync_zgdbm_after_whole_assign(ctx, sym, true)?;
                }
                return Ok(AssignOutcome::Ok);
            }
        }
        let slot = ctx.state.core.scopes.try_get(sym)?;
        let mut map = slot
            .and_then(|s| s.value.as_ref())
            .map_or_else(FxHashMap::default, Value::to_assoc);
        if let Some(d) = delta {
            apply_assoc_delta(&mut map, d, attr, false);
        }
        return commit_array_append_fallback(
            ctx,
            sym,
            Value::AssocArray(Arc::new(map)),
            scope,
            env_prefix,
            uid_name,
            path_kind,
            false,
        );
    }

    let mut delta = Some(eval_indexed_array_delta(ctx, unit, items)?.convert(ctx, attr)?);
    let use_sparse = ctx.state.core.options.dialect == osh_core::DialectId::Bash
        || matches!(
            ctx.state
                .core
                .scopes
                .try_get(sym)?
                .and_then(|s| s.value.as_ref()),
            Some(Value::SparseArray(_))
        );
    if use_sparse {
        if uid_name.is_none() {
            prepare_in_place_append(ctx, sym, scope, env_prefix, "array", tied_name);
            let mut sparse_err: Option<String> = None;
            let outcome = ctx.state.core.scopes.mutate_var_in_place(
                sym,
                scope,
                ctx.state.core.options.allexport(),
                |val| {
                    let Value::SparseArray(map) = val else {
                        return false;
                    };
                    if let Some(d) = delta.take()
                        && let Err(e) = apply_sparse_delta(map, d, attr, strip_nuls)
                    {
                        sparse_err = Some(e);
                    }
                    true
                },
            )?;
            if let Some(e) = sparse_err {
                return Err(VmError::Runtime(e));
            }
            if outcome == InPlaceOutcome::Mutated {
                sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
                if !env_prefix {
                    crate::vm::assign::special_sync::sync_zgdbm_after_whole_assign(ctx, sym, true)?;
                }
                return Ok(AssignOutcome::Ok);
            }
        }
        let (mut map, demoted) = {
            let existing = ctx
                .state
                .core
                .scopes
                .try_get(sym)?
                .and_then(|s| s.value.as_ref());
            promote_existing_to_sparse(existing)
        };
        if let Some(d) = delta {
            apply_sparse_delta(&mut map, d, attr, false).map_err(VmError::Runtime)?;
        }
        return commit_array_append_fallback(
            ctx,
            sym,
            Value::SparseArray(Box::new(map)),
            scope,
            env_prefix,
            uid_name,
            path_kind,
            demoted,
        );
    }

    let base = ctx.state.core.options.array_base();
    if uid_name.is_none() {
        prepare_in_place_append(ctx, sym, scope, env_prefix, "array", tied_name);
        let outcome = ctx.state.core.scopes.mutate_var_in_place(
            sym,
            scope,
            ctx.state.core.options.allexport(),
            |val| {
                let Value::DenseArray(elems) = val else {
                    return false;
                };
                if let Some(d) = delta.take() {
                    apply_indexed_delta(elems, d, base, strip_nuls);
                }
                true
            },
        )?;
        if outcome == InPlaceOutcome::Mutated {
            sync_path_after_assign(ctx, path_kind, sym, scope, env_prefix);
            return Ok(AssignOutcome::Ok);
        }
    }

    let (mut elems, demoted) = {
        let existing = ctx
            .state
            .core
            .scopes
            .try_get(sym)?
            .and_then(|s| s.value.as_ref());
        promote_existing_to_dense(existing)
    };
    if let Some(d) = delta {
        apply_indexed_delta(&mut elems, d, base, false);
    }
    commit_array_append_fallback(
        ctx,
        sym,
        Value::DenseArray(elems),
        scope,
        env_prefix,
        uid_name,
        path_kind,
        demoted,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "in-place append needs target metadata, special-var flags, and scope"
)]
pub(super) fn try_append_scalar_in_place<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    rhs: &mut Value,
    scope: AssignScope,
    env_prefix: bool,
    tied_name: Option<&'static [u8]>,
    path_kind: PathVarKind,
    attr: StoreAttr,
) -> Result<bool, VmError> {
    let kind_label = {
        let Some(existing) = ctx
            .state
            .core
            .scopes
            .try_get(sym)?
            .and_then(|s| s.value.as_ref())
        else {
            return Ok(false);
        };
        match (existing, &*rhs) {
            (Value::DenseArray(_) | Value::SparseArray(_), _) => "array",
            (Value::Scalar(_), Value::Scalar(_)) => "scalar",
            (Value::AssocArray(_), Value::AssocArray(_)) => "association",
            (Value::AssocArray(_), _) => "scalar",
            _ => return Ok(false),
        }
    };

    prepare_in_place_append(ctx, sym, scope, env_prefix, kind_label, tied_name);

    let ksh_arrays = ctx.state.core.options.array_base() == osh_core::ArrayBase::ZeroBased;
    let strip_nuls = ctx.state.core.options.nul_in_scalar() == NulPolicy::StripSilent;
    let is_zsh = ctx.state.core.options.dialect == DialectId::Zsh;
    let outcome = ctx
        .state
        .core
        .scopes
        .mutate_var_in_place(
            sym,
            scope,
            ctx.state.core.options.allexport(),
            |val| match val {
                Value::DenseArray(a) => {
                    match std::mem::take(rhs) {
                        Value::DenseArray(b) if strip_nuls => {
                            a.extend(b.into_iter().map(strip_nul_bytes));
                        }
                        Value::DenseArray(b) => a.extend(b),
                        other => {
                            let s = other.to_scalar_bytes(b' ');
                            let s = if strip_nuls { strip_nul_bytes(s) } else { s };
                            append_scalar_to_dense(a, s, ksh_arrays);
                        }
                    }
                    true
                }
                Value::SparseArray(map) => {
                    let s = std::mem::take(rhs).to_scalar_bytes(b' ');
                    let s = if strip_nuls { strip_nul_bytes(s) } else { s };
                    if let Some(existing) = map.get_mut(&0) {
                        *existing = attr.append(existing, &s);
                    } else {
                        map.insert(0, s);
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
                        *cur = attr.append(cur, &add);
                    }
                    true
                }
                Value::AssocArray(a) => {
                    match std::mem::take(rhs) {
                        Value::AssocArray(b) if strip_nuls => {
                            Arc::make_mut(a).extend(
                                Arc::unwrap_or_clone(b)
                                    .into_iter()
                                    .map(|(k, v)| (strip_nul_bytes(k), strip_nul_bytes(v))),
                            );
                        }
                        Value::AssocArray(b) => Arc::make_mut(a).extend(Arc::unwrap_or_clone(b)),
                        other => {
                            let s = other.to_scalar_bytes(b' ');
                            let s = if strip_nuls { strip_nul_bytes(s) } else { s };
                            if is_zsh {
                                *val = Value::Scalar(s);
                            } else {
                                append_to_key_zero(Arc::make_mut(a), &s, attr);
                            }
                        }
                    }
                    true
                }
                _ => false,
            },
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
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
    attr: StoreAttr,
) -> Result<(Value, bool), VmError> {
    let existing = ctx
        .state
        .core
        .scopes
        .try_get(sym)?
        .and_then(|s| s.value.as_ref());
    let Some(old) = existing else {
        return Ok((rhs, false));
    };
    let ksh_arrays = ctx.state.core.options.array_base() == osh_core::ArrayBase::ZeroBased;
    match (old, rhs) {
        (Value::DenseArray(a), Value::DenseArray(b)) => {
            let mut out = a.clone();
            out.extend(b);
            Ok((Value::DenseArray(out), false))
        }
        (Value::DenseArray(a), other) => {
            let mut out = a.clone();
            append_scalar_to_dense(&mut out, other.to_scalar_bytes(b' '), ksh_arrays);
            Ok((Value::DenseArray(out), false))
        }
        (Value::SparseArray(a), other) => {
            let mut out = (**a).clone();
            let mut first = other.to_scalar_bytes(b' ');
            if let Some(old) = out.remove(&0) {
                first = attr.join(old, &first, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
            }
            out.insert(0, first);
            Ok((Value::SparseArray(Box::new(out)), false))
        }
        (Value::AssocArray(a), Value::AssocArray(b)) => {
            let mut out = (**a).clone();
            out.extend(Arc::unwrap_or_clone(b));
            Ok((Value::AssocArray(Arc::new(out)), false))
        }
        (Value::AssocArray(a), other) if ctx.state.core.options.dialect != DialectId::Zsh => {
            let mut out = (**a).clone();
            let mut first = other.to_scalar_bytes(b' ');
            if let Some(old) = out.remove(b"0".as_slice()) {
                first = attr.join(old, &first, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
            }
            out.insert(SmallBytes::from("0"), first);
            Ok((Value::AssocArray(Arc::new(out)), false))
        }
        (Value::AssocArray(_), other) => Ok((Value::Scalar(other.to_scalar_bytes(b' ')), false)),
        (Value::Integer(n), Value::DenseArray(b)) => Ok((
            Value::DenseArray(prepend_scalar_to_dense(SmallBytes::from(n.to_string()), b)),
            true,
        )),
        (Value::Float(f), Value::DenseArray(b)) => Ok((
            Value::DenseArray(prepend_scalar_to_dense(SmallBytes::from(format!("{f}")), b)),
            true,
        )),
        (Value::Scalar(s), Value::DenseArray(b)) => Ok((
            Value::DenseArray(prepend_scalar_to_dense(s.clone(), b)),
            false,
        )),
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
        (Value::Scalar(old), Value::Integer(add)) if attr == StoreAttr::Integer => {
            let old = old.clone();
            let old = coerce_scalar_to_arith(ctx, old.as_bytes(), 0)?.to_int();
            Ok((Value::Integer(old.wrapping_add(add)), false))
        }
        (old_scalar, new_scalar) => {
            let a = old_scalar.to_scalar_bytes(b' ');
            let b = new_scalar.to_scalar_bytes(b' ');
            Ok((Value::Scalar(attr.append(&a, &b)), false))
        }
    }
}
