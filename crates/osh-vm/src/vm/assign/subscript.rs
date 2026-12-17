//! In-place subscript and slice assignment (`_comps[k]=v`, `arr[i]=v`, `arr[i,j]=(...)`, `s[i]=x`).

use osh_core::{NulPolicy, SmallBytes, Symbol};
use osh_hir::{ArrayInitItem, AssignRhs, AssignScope, Assignment, HirUnit, WordId};
use osh_state::{InPlaceOutcome, Value, strip_nul_bytes};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::resolve_var_name_lossy;
use crate::vm::assign::slice::{
    SubscriptRhs, apply_dense_subscript_plan, apply_scalar_subscript_assign,
    resolve_dense_subscript_plan,
};
use crate::vm::assign::special::{
    alias_table_kind, define_function_from_body, get_alias_entry, maybe_warn_nested_var,
    maybe_warn_nested_var_kind, set_alias_entry,
};

#[derive(Copy, Clone, Eq, PartialEq)]
enum SubscriptTargetKind {
    Assoc,
    Dense,
    Sparse,
    Scalar,
    Numeric,
    NewAssoc,
    NewDense,
}

/// Applies `AssignTarget::Subscript { var, index }` in place when the target slot exists.
pub(super) fn apply_subscript_assignment<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assign: &Assignment,
    var: Symbol,
    index: WordId,
    scope: AssignScope,
    env_prefix: bool,
) -> Result<(), VmError> {
    let rhs = match &assign.rhs {
        AssignRhs::Scalar(w) => SubscriptRhs::Scalar(expand_word_scalar(ctx, unit, *w)?),
        AssignRhs::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let ArrayInitItem::Value(w) = item {
                    parts.extend(expand_word_fields(ctx, unit, *w)?);
                }
            }
            SubscriptRhs::Array(parts)
        }
    };

    let existing_kind = {
        let existing_slot = ctx.state.scopes.try_get(var, ctx.state.policy.scope_mode)?;
        if existing_slot.is_none() {
            if !env_prefix
                && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                && ctx.state.interner.try_resolve(var) == Some(b"argv")
            {
                let key = expand_word_scalar(ctx, unit, index)?;
                let mut params = ctx.state.scopes.positional_params().to_vec();
                let plan = resolve_dense_subscript_plan(
                    ctx,
                    None,
                    &params,
                    key.as_bytes(),
                    assign.append,
                )?;
                apply_dense_subscript_plan(
                    &mut params,
                    ctx.state.policy.array_base,
                    plan,
                    rhs,
                    assign.append,
                );
                ctx.state.scopes.set_positional_params(params);
                return Ok(());
            }
            if let Some(alias_kind) = ctx
                .state
                .interner
                .try_resolve(var)
                .and_then(alias_table_kind)
            {
                let key = expand_assoc_key_word(ctx, unit, index)?;
                let rhs_scalar = rhs.into_scalar();
                let ksym = ctx.state.intern(key.as_bytes());
                let next_val = if assign.append {
                    let mut buf = get_alias_entry(ctx, alias_kind, ksym)
                        .map(|b| b.as_bytes().to_vec())
                        .unwrap_or_default();
                    buf.extend_from_slice(rhs_scalar.as_bytes());
                    SmallBytes::from(buf)
                } else {
                    rhs_scalar
                };
                set_alias_entry(ctx, alias_kind, ksym, next_val);
                return Ok(());
            }
            if ctx.state.policy.dialect == osh_core::DialectId::Zsh
                && ctx.state.interner.try_resolve(var) == Some(b"functions")
            {
                let key = expand_assoc_key_word(ctx, unit, index)?;
                let rhs_scalar = rhs.into_scalar();
                if !key.is_empty() {
                    define_function_from_body(ctx, key.as_bytes(), rhs_scalar.as_bytes());
                }
                return Ok(());
            }
        }
        match existing_slot.and_then(|s| s.value.as_ref()) {
            Some(Value::AssocArray(_)) => SubscriptTargetKind::Assoc,
            Some(Value::DenseArray(_)) => SubscriptTargetKind::Dense,
            Some(Value::SparseArray(_)) => SubscriptTargetKind::Sparse,
            Some(Value::Scalar(_)) => SubscriptTargetKind::Scalar,
            Some(Value::Integer(_) | Value::Float(_)) => SubscriptTargetKind::Numeric,
            None => {
                if scope == AssignScope::Assoc {
                    SubscriptTargetKind::NewAssoc
                } else {
                    SubscriptTargetKind::NewDense
                }
            }
        }
    };

    let strip_nuls = ctx.state.policy.nul_in_scalar == NulPolicy::StripSilent;
    match existing_kind {
        SubscriptTargetKind::Assoc | SubscriptTargetKind::NewAssoc => apply_assoc_subscript(
            ctx,
            unit,
            var,
            index,
            rhs,
            scope,
            env_prefix,
            assign.append,
            existing_kind == SubscriptTargetKind::Assoc,
            strip_nuls,
        ),
        SubscriptTargetKind::Dense | SubscriptTargetKind::NewDense => apply_dense_subscript(
            ctx,
            unit,
            var,
            index,
            rhs,
            scope,
            env_prefix,
            assign.append,
            existing_kind == SubscriptTargetKind::Dense,
            strip_nuls,
        ),
        SubscriptTargetKind::Sparse => apply_sparse_subscript(
            ctx,
            unit,
            var,
            index,
            rhs,
            scope,
            env_prefix,
            assign.append,
            strip_nuls,
        ),
        SubscriptTargetKind::Numeric => {
            if rhs.is_array() {
                let var_name = resolve_var_name_lossy(ctx, var);
                return Err(VmError::Runtime(format!(
                    "{var_name}: attempt to assign array value to non-array"
                )));
            }
            if assign.append {
                return Err(VmError::Runtime(
                    "attempt to add to slice of a numeric variable".to_owned(),
                ));
            }
            let key = expand_word_scalar(ctx, unit, index)?;
            let as_str = ctx
                .state
                .scopes
                .try_get(var, ctx.state.policy.scope_mode)?
                .and_then(|s| s.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '))
                .unwrap_or_default();
            let var_name = resolve_var_name_lossy(ctx, var);
            let rhs_scalar = rhs.to_scalar();
            let updated = apply_scalar_subscript_assign(
                ctx,
                &var_name,
                &as_str,
                key.as_bytes(),
                &rhs_scalar,
                false,
            )?;
            let container = Value::Scalar(updated);
            if !env_prefix && scope == AssignScope::Default {
                maybe_warn_nested_var(ctx.state, ctx.world, var, &container);
            }
            ctx.state
                .scopes
                .set_var(var, container, scope, &ctx.state.policy)?;
            Ok(())
        }
        SubscriptTargetKind::Scalar => {
            if rhs.is_array() {
                let var_name = resolve_var_name_lossy(ctx, var);
                return Err(VmError::Runtime(format!(
                    "{var_name}: attempt to assign array value to non-array"
                )));
            }
            let key = expand_word_scalar(ctx, unit, index)?;
            let cur = match ctx
                .state
                .scopes
                .try_get(var, ctx.state.policy.scope_mode)?
                .and_then(|s| s.value.as_ref())
            {
                Some(Value::Scalar(s)) => s.clone(),
                _ => SmallBytes::empty(),
            };
            let var_name = resolve_var_name_lossy(ctx, var);
            let rhs_scalar = rhs.to_scalar();
            let updated = apply_scalar_subscript_assign(
                ctx,
                &var_name,
                &cur,
                key.as_bytes(),
                &rhs_scalar,
                assign.append,
            )?;
            let container = Value::Scalar(updated);
            if !env_prefix && scope == AssignScope::Default {
                maybe_warn_nested_var(ctx.state, ctx.world, var, &container);
            }
            ctx.state
                .scopes
                .set_var(var, container, scope, &ctx.state.policy)?;
            Ok(())
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "subscript write helper carries expanded RHS, target symbol, and scope options"
)]
fn apply_assoc_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: WordId,
    rhs: SubscriptRhs,
    scope: AssignScope,
    env_prefix: bool,
    append: bool,
    try_in_place: bool,
    strip_nuls: bool,
) -> Result<(), VmError> {
    let key = expand_assoc_key_word(ctx, unit, index)?;
    if rhs.is_array()
        || key.as_bytes().starts_with(b"(I)")
        || key.as_bytes().starts_with(b"(i)")
        || key.as_bytes().starts_with(b"(R)")
        || key.as_bytes().starts_with(b"(r)")
    {
        let var_name = resolve_var_name_lossy(ctx, var);
        return Err(VmError::Runtime(format!(
            "{var_name}: attempt to set slice of associative array"
        )));
    }
    if !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var_kind(ctx.state, ctx.world, var, "association");
    }
    let mut key_opt = Some(key);
    let mut val_opt = Some(rhs.into_scalar());
    if try_in_place {
        let outcome =
            ctx.state
                .scopes
                .mutate_var_in_place(var, scope, &ctx.state.policy, |val| {
                    let Value::AssocArray(map) = val else {
                        return false;
                    };
                    let Some(mut k) = key_opt.take() else {
                        return true;
                    };
                    let Some(mut v) = val_opt.take() else {
                        return true;
                    };
                    if strip_nuls {
                        k = strip_nul_bytes(k);
                        v = strip_nul_bytes(v);
                    }
                    insert_assoc_entry(map, k, v, append);
                    true
                })?;
        if outcome == InPlaceOutcome::Mutated {
            return Ok(());
        }
    }
    let k = key_opt.unwrap_or_default();
    let v = val_opt.unwrap_or_default();
    let mut map = match ctx
        .state
        .scopes
        .try_get(var, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.as_ref())
    {
        Some(Value::AssocArray(old)) => (**old).clone(),
        _ => FxHashMap::default(),
    };
    insert_assoc_entry(&mut map, k, v, append);
    ctx.state.scopes.set_var(
        var,
        Value::AssocArray(Box::new(map)),
        scope,
        &ctx.state.policy,
    )?;
    Ok(())
}

fn insert_assoc_entry(
    map: &mut FxHashMap<SmallBytes, SmallBytes>,
    key: SmallBytes,
    val: SmallBytes,
    append: bool,
) {
    if append {
        if let Some(existing) = map.get_mut(&key) {
            let mut buf = Vec::with_capacity(existing.len() + val.len());
            buf.extend_from_slice(existing.as_bytes());
            buf.extend_from_slice(val.as_bytes());
            *existing = SmallBytes::from(buf);
        } else {
            map.insert(key, val);
        }
    } else {
        map.insert(key, val);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "subscript write helper carries expanded RHS, target symbol, and scope options"
)]
fn apply_dense_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: WordId,
    rhs: SubscriptRhs,
    scope: AssignScope,
    env_prefix: bool,
    append: bool,
    try_in_place: bool,
    strip_nuls: bool,
) -> Result<(), VmError> {
    let key = expand_word_scalar(ctx, unit, index)?;
    let plan = resolve_dense_subscript_plan(ctx, Some(var), &[], key.as_bytes(), append)?;
    if !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var_kind(ctx.state, ctx.world, var, "array");
    }
    let base = ctx.state.policy.array_base;
    let mut rhs_opt = Some(rhs);
    if try_in_place {
        let outcome =
            ctx.state
                .scopes
                .mutate_var_in_place(var, scope, &ctx.state.policy, |val| {
                    let Value::DenseArray(elems) = val else {
                        return false;
                    };
                    if let Some(mut r) = rhs_opt.take() {
                        if strip_nuls {
                            r = r.strip_nuls();
                        }
                        apply_dense_subscript_plan(elems, base, plan, r, append);
                    }
                    true
                })?;
        if outcome == InPlaceOutcome::Mutated {
            if matches!(ctx.state.interner.try_resolve(var), Some(b"path" | b"PATH")) {
                ctx.state.path_cache.clear();
            }
            return Ok(());
        }
    }
    let mut elems = match ctx
        .state
        .scopes
        .try_get(var, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.as_ref())
    {
        Some(Value::DenseArray(old)) => old.clone(),
        _ => Vec::new(),
    };
    if let Some(r) = rhs_opt {
        apply_dense_subscript_plan(&mut elems, base, plan, r, append);
    }
    ctx.state
        .scopes
        .set_var(var, Value::DenseArray(elems), scope, &ctx.state.policy)?;
    if matches!(ctx.state.interner.try_resolve(var), Some(b"path" | b"PATH")) {
        ctx.state.path_cache.clear();
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "subscript write helper carries expanded RHS, target symbol, and scope options"
)]
fn apply_sparse_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: WordId,
    rhs: SubscriptRhs,
    scope: AssignScope,
    env_prefix: bool,
    append: bool,
    strip_nuls: bool,
) -> Result<(), VmError> {
    let key = expand_word_scalar(ctx, unit, index)?;
    let idx = coerce_scalar_to_arith(ctx, key.as_bytes(), 0)?.to_int();
    if !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var_kind(ctx.state, ctx.world, var, "array");
    }
    let base = ctx.state.policy.array_base;
    let mut val_opt = Some(rhs.into_scalar());
    let outcome = ctx
        .state
        .scopes
        .mutate_var_in_place(var, scope, &ctx.state.policy, |val| {
            if !matches!(val, Value::SparseArray(_)) {
                return false;
            }
            let Some(mut v) = val_opt.take() else {
                return true;
            };
            if strip_nuls {
                v = strip_nul_bytes(v);
            }
            let next_val = if append {
                let mut buf = val
                    .get_indexed(idx, base)
                    .map(|b| b.as_bytes().to_vec())
                    .unwrap_or_default();
                buf.extend_from_slice(v.as_bytes());
                SmallBytes::from(buf)
            } else {
                v
            };
            val.set_indexed(idx, base, next_val);
            true
        })?;
    if outcome == InPlaceOutcome::Mutated {
        return Ok(());
    }
    let v = val_opt.unwrap_or_default();
    let mut container = ctx
        .state
        .scopes
        .try_get(var, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.clone())
        .unwrap_or_else(|| Value::DenseArray(Vec::new()));
    let next_val = if append {
        let mut buf = container
            .get_indexed(idx, base)
            .map(|b| b.as_bytes().to_vec())
            .unwrap_or_default();
        buf.extend_from_slice(v.as_bytes());
        SmallBytes::from(buf)
    } else {
        v
    };
    container.set_indexed(idx, base, next_val);
    ctx.state
        .scopes
        .set_var(var, container, scope, &ctx.state.policy)?;
    Ok(())
}
