//! Array elements as operands and targets of arithmetic.

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{ArithId, AssignScope, HirUnit};
use osh_state::{InPlaceOutcome, StateError, Value, VarFlags, resolve_sparse_index};
use osh_sys::OsWorld;

use crate::arith::parse::{
    check_declared_only, check_nounset, coerce_scalar_to_arith, eval_assoc_key,
    is_zsh_inf_or_nan_ident,
};
use crate::arith::{ArithVal, eval_arith};
use crate::error::VmError;
use crate::expand::exists::eval_lazy_exists;
use crate::expand::param::label::{arith_subscript_source, warn_bad_subscript};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

pub(super) enum SubscriptLoc {
    Assoc(SmallBytes),
    Index(i64),
}

pub(super) fn eval_subscript_loc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: Symbol,
    index: ArithId,
) -> Result<SubscriptLoc, VmError> {
    if is_zsh_inf_or_nan_ident(ctx.state, target) {
        return Err(VmError::Arith("bad base syntax".to_owned()));
    }
    let is_assoc = ctx
        .state
        .scopes
        .try_get(target, ctx.state.policy.scope_mode)?
        .is_some_and(|s| match &s.value {
            Some(v) => matches!(v, Value::AssocArray(_)),
            None => s.flags.contains(VarFlags::ASSOC),
        });
    if is_assoc {
        Ok(SubscriptLoc::Assoc(eval_assoc_key(ctx, unit, index)?))
    } else {
        Ok(SubscriptLoc::Index(eval_arith(ctx, unit, index)?.to_int()))
    }
}

pub(super) fn read_subscript_at_loc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var: Symbol,
    loc: &SubscriptLoc,
) -> Result<ArithVal, VmError> {
    let policy = &ctx.state.policy;
    let Some(slot) = ctx.state.scopes.try_get(var, policy.scope_mode)? else {
        check_nounset(ctx.state, var, Some(loc))?;
        return Ok(ArithVal::Int(0));
    };
    let Some(val) = &slot.value else {
        check_declared_only(ctx.state, var)?;
        return Ok(ArithVal::Int(0));
    };
    let is_float = slot.flags.contains(VarFlags::FLOAT);
    let is_bash = policy.dialect == DialectId::Bash;
    let (is_valid, elem) = match loc {
        SubscriptLoc::Assoc(k) => (true, val.get_assoc(k.as_bytes())),
        // A scalar is an array with one element in Bash.
        SubscriptLoc::Index(i) if is_bash && !val.is_array() => {
            (*i >= 0, (*i == 0).then(|| val.to_scalar_bytes(b' ')))
        }
        SubscriptLoc::Index(i) => {
            let is_valid = match val {
                Value::SparseArray(map) => {
                    resolve_sparse_index(*i, map, policy.array_base).is_some()
                }
                _ => true,
            };
            (is_valid, val.get_indexed(*i, policy.array_base))
        }
    };
    if !is_valid {
        let name = ctx.state.interner.resolve_small(var).clone();
        warn_bad_subscript(ctx.state, ctx.world, name.as_bytes());
    }
    let num = match elem {
        Some(bytes) => coerce_scalar_to_arith(ctx, bytes.as_bytes(), 0)?,
        None => ArithVal::Int(0),
    };
    Ok(if is_float {
        ArithVal::Float(num.to_float())
    } else {
        num
    })
}

/// Writes the element at `loc`, which `index` evaluated to.
pub(super) fn write_arith_target_at_loc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: Symbol,
    index: ArithId,
    loc: SubscriptLoc,
    val: ArithVal,
) -> Result<ArithVal, VmError> {
    let existing = ctx
        .state
        .scopes
        .try_get(target, ctx.state.policy.scope_mode)?;
    let coerced = if existing.is_some_and(|s| s.flags.contains(VarFlags::FLOAT)) {
        ArithVal::Float(val.to_float())
    } else {
        val
    };
    let base = ctx.state.policy.array_base;
    if matches!(loc, SubscriptLoc::Index(0)) && base == osh_core::ArrayBase::OneBased {
        let name = ctx
            .state
            .interner
            .try_resolve(target)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        return Err(VmError::Arith(format!(
            "{name}: assignment to invalid subscript range"
        )));
    }

    let is_zsh = ctx.state.policy.dialect == DialectId::Zsh;
    let text = coerced.to_small_bytes();
    let mut grown = Ok(());
    let outcome = ctx.state.scopes.mutate_var_in_place(
        target,
        AssignScope::Default,
        &ctx.state.policy,
        |container| match (container, &loc) {
            (Value::AssocArray(map), SubscriptLoc::Assoc(k)) => {
                map.insert(k.clone(), text.clone());
                true
            }
            // Zsh prepends when a negative subscript reaches before the first element.
            (Value::DenseArray(elems), SubscriptLoc::Index(idx))
                if is_zsh && *idx < 0 && idx.unsigned_abs() > elems.len() as u64 =>
            {
                elems.insert(0, text.clone());
                true
            }
            (c @ (Value::DenseArray(_) | Value::SparseArray(_)), SubscriptLoc::Index(idx)) => {
                grown = c.set_indexed(*idx, base, text.clone());
                true
            }
            _ => false,
        },
    )?;
    if grown == Err(StateError::BadSubscript) {
        warn_bad_element(ctx, unit, target, index);
        return Ok(coerced);
    }
    grown?;
    if outcome == InPlaceOutcome::Mutated {
        return Ok(coerced);
    }

    // New variables, scalars promoted to arrays, and element attributes rebuild the value.
    let mut container = ctx
        .state
        .scopes
        .try_get(target, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.clone())
        .unwrap_or_else(|| {
            if ctx.state.policy.dialect == DialectId::Bash {
                Value::SparseArray(Box::default())
            } else {
                Value::DenseArray(Vec::new())
            }
        });
    match loc {
        SubscriptLoc::Assoc(k) => container.set_assoc(k, text),
        SubscriptLoc::Index(idx) => match container.set_indexed(idx, base, text) {
            Err(StateError::BadSubscript) => {
                warn_bad_element(ctx, unit, target, index);
                return Ok(coerced);
            }
            result => result?,
        },
    }
    ctx.state
        .scopes
        .set_var(target, container, AssignScope::Default, &ctx.state.policy)?;
    Ok(coerced)
}

/// Warns that `target[index]` lies before the first element. Bash goes on without the write.
fn warn_bad_element<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: Symbol,
    index: ArithId,
) {
    let source = arith_subscript_source(ctx.state, unit, index);
    let name = ctx.state.interner.resolve_small(target).as_bytes();
    let element = [name, b"[", source.as_bytes(), b"]"].concat();
    warn_bad_subscript(ctx.state, ctx.world, &element);
}

pub(super) fn read_subscript_arith<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: ArithId,
) -> Result<ArithVal, VmError> {
    if is_zsh_inf_or_nan_ident(ctx.state, var) {
        return Err(VmError::Arith("bad base syntax".to_owned()));
    }
    if let Some(name) = ctx.state.interner.try_resolve(var)
        && let Some(table) = name.strip_prefix(b"$+")
    {
        let table_owned = table.to_vec();
        let key = eval_assoc_key(ctx, unit, index)?;
        return Ok(ArithVal::Int(i64::from(eval_lazy_exists(
            ctx,
            &table_owned,
            Some(key.as_bytes()),
        ))));
    }

    let loc = eval_subscript_loc(ctx, unit, var, index)?;
    read_subscript_at_loc(ctx, var, &loc)
}
