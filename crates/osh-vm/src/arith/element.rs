//! Array elements as operands and targets of arithmetic.

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{ArithExpr, ArithId, AssignScope, HirUnit};
use osh_state::{InPlaceOutcome, OptId, StateError, Value, VarFlags, resolve_sparse_index};
use osh_sys::OsWorld;
use std::sync::Arc;

use crate::arith::parse::{
    check_declared_only, check_nounset, coerce_scalar_to_arith, eval_assoc_key,
    is_zsh_inf_or_nan_ident, write_arith_target,
};
use crate::arith::store::number_text;
use crate::arith::{ArithVal, eval_arith};
use crate::error::VmError;
use crate::expand::exists::eval_lazy_exists;
use crate::expand::param::label::{arith_subscript_source, warn_bad_subscript};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::slice::ElementSpan;

pub(super) enum SubscriptLoc {
    Assoc(SmallBytes),
    Index(i64),
    /// `[first,last]` in Zsh.
    Range(i64, i64),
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
        .core
        .scopes
        .try_get(target)?
        .is_some_and(|s| match &s.value {
            Some(v) => matches!(v, Value::AssocArray(_)),
            None => s.flags.contains(VarFlags::ASSOC),
        });
    if is_assoc {
        return Ok(SubscriptLoc::Assoc(eval_assoc_key(ctx, unit, index)?));
    }
    if ctx.state.core.options.dialect == DialectId::Zsh
        && let Some((ArithExpr::Comma { lhs, rhs }, _)) = unit.arith(index)
    {
        let first = eval_arith(ctx, unit, *lhs)?.to_int();
        let last = eval_arith(ctx, unit, *rhs)?.to_int();
        return Ok(SubscriptLoc::Range(first, last));
    }
    Ok(SubscriptLoc::Index(eval_arith(ctx, unit, index)?.to_int()))
}

pub(super) fn read_subscript_at_loc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var: Symbol,
    loc: &SubscriptLoc,
) -> Result<ArithVal, VmError> {
    let policy = &ctx.state.core.options;
    let Some(slot) = ctx.state.core.scopes.try_get(var)? else {
        check_nounset(ctx.state, var, Some(loc))?;
        return Ok(ArithVal::Int(0));
    };
    let Some(val) = &slot.value else {
        check_declared_only(ctx.state, var)?;
        return Ok(ArithVal::Int(0));
    };
    let is_float = slot.flags.contains(VarFlags::FLOAT);
    let is_bash = policy.dialect == DialectId::Bash;
    // A Zsh number has no characters to select.
    if !is_bash && let Some(number) = number_of(slot.flags, val) {
        return Ok(number);
    }
    let (is_valid, elem) = match loc {
        SubscriptLoc::Assoc(k) => (true, val.get_assoc(k.as_bytes())),
        // A scalar is an array with one element in Bash.
        SubscriptLoc::Range(first, last) => {
            let span = ElementSpan::Range(*first, Some(*last));
            let text = match val {
                Value::DenseArray(elems) => {
                    let range = span.resolve(elems.len(), policy.array_base());
                    Value::DenseArray(elems[range].to_vec()).to_scalar_bytes(b' ')
                }
                _ => {
                    let text = val.to_scalar_bytes(b' ');
                    let utf8 = crate::expand::locale::active_str_indexing(ctx).is_utf8();
                    let range = span.resolve_in_text(text.as_bytes(), policy.array_base(), utf8);
                    SmallBytes::from_slice(&text.as_bytes()[range])
                }
            };
            (true, Some(text))
        }
        SubscriptLoc::Index(i) if is_bash && !val.is_array() => {
            (*i >= 0, (*i == 0).then(|| val.to_scalar_bytes(b' ')))
        }
        SubscriptLoc::Index(i) => {
            let is_valid = match val {
                Value::SparseArray(map) => {
                    resolve_sparse_index(*i, map, policy.array_base()).is_some()
                }
                _ => true,
            };
            (is_valid, val.get_indexed(*i, policy.array_base()))
        }
    };
    if !is_valid {
        let name = ctx.state.core.interner.resolve_small(var).clone();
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

/// The number a Zsh variable with the integer or the float attribute holds.
fn number_of(flags: VarFlags, val: &Value) -> Option<ArithVal> {
    if val.is_array() {
        None
    } else if flags.contains(VarFlags::INTEGER) {
        Some(ArithVal::Int(val.to_int()))
    } else if flags.contains(VarFlags::FLOAT) {
        Some(ArithVal::Float(val.to_float()))
    } else {
        None
    }
}

/// Writes the element at `loc` for the store at node `id`. `index` is what `loc` comes from.
pub(super) fn write_arith_target_at_loc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    (id, target, index): (ArithId, Symbol, ArithId),
    mut loc: SubscriptLoc,
    val: ArithVal,
) -> Result<ArithVal, VmError> {
    let existing = ctx.state.core.scopes.try_get(target)?;
    let coerced = if existing.is_some_and(|s| s.flags.contains(VarFlags::FLOAT)) {
        ArithVal::Float(val.to_float())
    } else {
        val
    };
    let base = ctx.state.core.options.array_base();
    if matches!(loc, SubscriptLoc::Index(0)) && base == osh_core::ArrayBase::OneBased {
        if !ctx.state.core.options.get(OptId::KshZeroSubscript) {
            let name = ctx.state.core.interner.resolve_small(target).as_bytes();
            let name = String::from_utf8_lossy(name);
            return Err(VmError::Arith(format!(
                "{name}: assignment to invalid subscript range"
            )));
        }
        loc = SubscriptLoc::Index(1);
    }
    let format = unit.arith_format(id);
    if ctx.state.core.options.dialect == DialectId::Zsh
        && let Some(old) = existing.and_then(|s| s.value.as_ref().filter(|v| !v.is_array()))
        && let Some(span) = loc.span()
    {
        let flags = existing.map_or(VarFlags::empty(), |s| s.flags);
        if number_of(flags, old).is_some() {
            return write_arith_target(ctx, target, val, format);
        }
        let old = old.to_scalar_bytes(b' ');
        let utf8 = crate::expand::locale::active_str_indexing(ctx).is_utf8();
        let digits = number_text(ctx.state, val, format.and_then(|f| f.output));
        let text = span.replace_in_text(old.as_bytes(), digits.as_bytes(), base, utf8);
        let policy = &ctx.state.core.options;
        ctx.state
            .core
            .scopes
            .set_var(target, Value::Scalar(text), AssignScope::Default, policy)?;
        return Ok(val);
    }

    let is_zsh = ctx.state.core.options.dialect == DialectId::Zsh;
    let text = number_text(ctx.state, coerced, format.and_then(|f| f.output));
    let mut grown = Ok(());
    let allexport = ctx.state.core.options.allexport();
    let outcome = ctx.state.core.scopes.mutate_var_in_place(
        target,
        AssignScope::Default,
        allexport,
        |container| match (container, &loc) {
            (Value::AssocArray(map), SubscriptLoc::Assoc(k)) => {
                Arc::make_mut(map).insert(k.clone(), text.clone());
                true
            }
            // Zsh prepends when a negative subscript reaches before the first element.
            (Value::DenseArray(elems), SubscriptLoc::Index(idx))
                if is_zsh && *idx < 0 && idx.unsigned_abs() > elems.len() as u64 =>
            {
                elems.insert(0, text.clone());
                true
            }
            (Value::DenseArray(elems), SubscriptLoc::Range(first, last)) => {
                let range = ElementSpan::Range(*first, Some(*last)).resolve(elems.len(), base);
                elems.splice(range, [text.clone()]);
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
        .core
        .scopes
        .try_get(target)?
        .and_then(|s| s.value.clone())
        .unwrap_or_else(|| {
            if ctx.state.core.options.dialect == DialectId::Bash {
                Value::SparseArray(Box::default())
            } else {
                Value::DenseArray(Vec::new())
            }
        });
    match loc {
        SubscriptLoc::Assoc(k) => container.set_assoc(k, text),
        SubscriptLoc::Index(idx) | SubscriptLoc::Range(_, idx) => {
            match container.set_indexed(idx, base, text) {
                Err(StateError::BadSubscript) => {
                    warn_bad_element(ctx, unit, target, index);
                    return Ok(coerced);
                }
                result => result?,
            }
        }
    }
    ctx.state.core.scopes.set_var(
        target,
        container,
        AssignScope::Default,
        &ctx.state.core.options,
    )?;
    Ok(coerced)
}

impl SubscriptLoc {
    /// The characters of a string at this place, unless it is a key.
    const fn span(&self) -> Option<ElementSpan> {
        match *self {
            Self::Assoc(_) => None,
            Self::Index(idx) => Some(ElementSpan::One(idx)),
            Self::Range(first, last) => Some(ElementSpan::Range(first, Some(last))),
        }
    }
}

/// Warns that `target[index]` lies before the first element. Bash goes on without the write.
fn warn_bad_element<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: Symbol,
    index: ArithId,
) {
    let source = arith_subscript_source(ctx.state, unit, index);
    let name = ctx.state.core.interner.resolve_small(target).as_bytes();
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
    if let Some(name) = ctx.state.core.interner.try_resolve(var)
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
