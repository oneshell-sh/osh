//! Variable, positional, subscript, and special alias-table assignment application.

use osh_core::{SmallBytes, Symbol};
use osh_hir::{ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, HirUnit};
use osh_state::Value;
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Applies variable assignments, either permanently or into the active `TempEnv` frame.
pub(crate) fn apply_assignments<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[Assignment],
    env_prefix: bool,
) -> Result<(), VmError> {
    for assign in assigns {
        let scope = if env_prefix {
            AssignScope::EnvPrefix
        } else {
            assign.scope
        };
        match &assign.target {
            AssignTarget::Var(sym) => {
                if let Some(name) = ctx.state.interner.try_resolve(*sym)
                    && !name.is_empty()
                    && name.iter().all(u8::is_ascii_digit)
                {
                    let name_owned = name.to_vec();
                    let val = eval_assign_rhs(ctx, unit, &assign.rhs, assign.scope, false)?;
                    let scalar = val.to_scalar_bytes(b' ');
                    if !env_prefix {
                        assign_numeric_param(ctx, &name_owned, scalar, assign.append);
                    }
                    continue;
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
                    let val = eval_assign_rhs(ctx, unit, &assign.rhs, assign.scope, false)?;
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
                    let val = eval_assign_rhs(ctx, unit, &assign.rhs, assign.scope, true)?;
                    if let Value::AssocArray(pairs) = val {
                        apply_alias_table_assign(ctx, alias_kind, pairs, assign.append);
                    }
                    continue;
                }
                let existing_is_assoc = matches!(assign.rhs, AssignRhs::Array(_))
                    && ctx
                        .state
                        .scopes
                        .try_get(*sym, ctx.state.policy.scope_mode)?
                        .is_some_and(|slot| matches!(slot.value, Some(Value::AssocArray(_))));
                let val = eval_assign_rhs(ctx, unit, &assign.rhs, assign.scope, existing_is_assoc)?;
                let final_val = if assign.append {
                    append_value(ctx, *sym, val)?
                } else {
                    val
                };
                let policy = ctx.state.policy.clone();
                ctx.state.scopes.set_var(*sym, final_val, scope, &policy)?;
                if ctx.state.interner.try_resolve(*sym) == Some(b"PATH") {
                    ctx.state.path_cache.clear();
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
                            elems,
                            key.as_bytes(),
                            &rhs_elems,
                            &rhs,
                            is_array_rhs,
                            assign.append,
                        )?;
                    }
                    _ => {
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
                ctx.state.scopes.set_var(*var, container, scope, &policy)?;
            }
        }
    }
    Ok(())
}

fn apply_indexed_or_slice_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    elems: &mut Vec<SmallBytes>,
    key_bytes: &[u8],
    rhs_elems: &[SmallBytes],
    rhs_scalar: &SmallBytes,
    is_array_rhs: bool,
    append: bool,
) -> Result<(), VmError> {
    let base = ctx.state.policy.array_base;
    if let Some(comma) = key_bytes.iter().position(|&b| b == b',') {
        let lhs_s = &key_bytes[..comma];
        let rhs_s = &key_bytes[comma + 1..];
        let start = coerce_scalar_to_arith(ctx, lhs_s, 0)?.to_int();
        let end = if rhs_s.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            Some(coerce_scalar_to_arith(ctx, rhs_s, 0)?.to_int())
        };
        let len = elems.len();
        let sp = resolve_slice_pos(start, len, base, false);
        let ep = match end {
            Some(e) => resolve_slice_pos(e, len, base, true),
            None => len,
        };
        let lo = sp.min(len);
        let hi = ep.max(lo).min(len);
        elems.splice(lo..hi, rhs_elems.iter().cloned());
        return Ok(());
    }

    let idx = coerce_scalar_to_arith(ctx, key_bytes, 0)?.to_int();
    if is_array_rhs && !append {
        let len = elems.len();
        let pos = match base {
            osh_core::ArrayBase::OneBased => {
                if idx < 0 {
                    len.saturating_sub(idx.unsigned_abs() as usize)
                } else if idx == 0 {
                    0
                } else {
                    (idx - 1) as usize
                }
            }
            osh_core::ArrayBase::ZeroBased => {
                if idx < 0 {
                    len.saturating_sub(idx.unsigned_abs() as usize)
                } else {
                    idx as usize
                }
            }
        };
        if pos < len {
            elems.splice(pos..pos + 1, rhs_elems.iter().cloned());
        } else {
            elems.resize(pos, SmallBytes::empty());
            elems.extend(rhs_elems.iter().cloned());
        }
        return Ok(());
    }

    let mut tmp = Value::DenseArray(std::mem::take(elems));
    let next_val = if append {
        let mut buf = tmp
            .get_indexed(idx, base)
            .map(|b| b.as_bytes().to_vec())
            .unwrap_or_default();
        buf.extend_from_slice(rhs_scalar.as_bytes());
        SmallBytes::from(buf)
    } else {
        rhs_scalar.clone()
    };
    tmp.set_indexed(idx, base, next_val);
    if let Value::DenseArray(updated) = tmp {
        *elems = updated;
    }
    Ok(())
}

fn resolve_slice_pos(
    idx: i64,
    len: usize,
    base: osh_core::ArrayBase,
    inclusive_end: bool,
) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len + 1);
        if inclusive_end {
            len.saturating_add(1).saturating_sub(dist).min(len)
        } else {
            len.saturating_sub(dist)
        }
    } else {
        match base {
            osh_core::ArrayBase::ZeroBased => {
                let raw = usize::try_from(idx).unwrap_or(len);
                if inclusive_end {
                    raw.saturating_add(1).min(len)
                } else {
                    raw.min(len)
                }
            }
            osh_core::ArrayBase::OneBased => {
                if inclusive_end {
                    usize::try_from(idx).unwrap_or(0).min(len)
                } else {
                    usize::try_from(idx.saturating_sub(1)).unwrap_or(0).min(len)
                }
            }
        }
    }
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

fn eval_assign_rhs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    rhs: &AssignRhs,
    scope: AssignScope,
    existing_is_assoc: bool,
) -> Result<Value, VmError> {
    match rhs {
        AssignRhs::Scalar(word_id) => Ok(Value::Scalar(expand_word_scalar(ctx, unit, *word_id)?)),
        AssignRhs::Array(items) => {
            let is_assoc = scope == AssignScope::Assoc
                || (scope != AssignScope::Array && existing_is_assoc)
                || items
                    .iter()
                    .any(|i| matches!(i, ArrayInitItem::Keyed { .. }));
            if is_assoc {
                let mut map = FxHashMap::default();
                let mut flat: Vec<SmallBytes> = Vec::new();
                for item in items {
                    match item {
                        ArrayInitItem::Keyed { key, value } => {
                            let k = expand_assoc_key_word(ctx, unit, *key)?;
                            let v = expand_word_scalar(ctx, unit, *value)?;
                            map.insert(k, v);
                        }
                        ArrayInitItem::Value(w) => {
                            flat.extend(expand_word_fields(ctx, unit, *w)?);
                        }
                    }
                }
                for [k, v] in flat.as_chunks::<2>().0 {
                    map.insert(k.clone(), v.clone());
                }
                Ok(Value::AssocArray(map))
            } else {
                let mut elems = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        ArrayInitItem::Value(w) => {
                            elems.extend(expand_word_fields(ctx, unit, *w)?);
                        }
                        ArrayInitItem::Keyed { value, .. } => {
                            elems.push(expand_word_scalar(ctx, unit, *value)?);
                        }
                    }
                }
                Ok(Value::DenseArray(elems))
            }
        }
    }
}

fn append_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
    rhs: Value,
) -> Result<Value, VmError> {
    let existing = ctx
        .state
        .scopes
        .try_get(sym, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.clone());
    let Some(old) = existing else {
        return Ok(rhs);
    };
    match (old, rhs) {
        (Value::DenseArray(mut a), Value::DenseArray(b)) => {
            a.extend(b);
            Ok(Value::DenseArray(a))
        }
        (Value::DenseArray(mut a), other) => {
            a.push(other.to_scalar_bytes(b' '));
            Ok(Value::DenseArray(a))
        }
        (Value::AssocArray(mut a), Value::AssocArray(b)) => {
            a.extend(b);
            Ok(Value::AssocArray(a))
        }
        (old_scalar, new_scalar) => {
            let a = old_scalar.to_scalar_bytes(b' ');
            let b = new_scalar.to_scalar_bytes(b' ');
            let mut out = Vec::with_capacity(a.len() + b.len());
            out.extend_from_slice(a.as_bytes());
            out.extend_from_slice(b.as_bytes());
            Ok(Value::Scalar(SmallBytes::from(out)))
        }
    }
}

#[derive(Copy, Clone)]
enum SpecialAliasTable {
    Normal,
    Global,
    Suffix,
}

fn alias_table_kind(name: &[u8]) -> Option<SpecialAliasTable> {
    match name {
        b"aliases" => Some(SpecialAliasTable::Normal),
        b"galiases" => Some(SpecialAliasTable::Global),
        b"saliases" => Some(SpecialAliasTable::Suffix),
        _ => None,
    }
}

fn get_alias_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    kind: SpecialAliasTable,
    sym: Symbol,
) -> Option<SmallBytes> {
    match kind {
        SpecialAliasTable::Normal => ctx.state.aliases.get_normal(sym).cloned(),
        SpecialAliasTable::Global => ctx.state.aliases.get_global(sym).cloned(),
        SpecialAliasTable::Suffix => ctx.state.aliases.get_suffix(sym).cloned(),
    }
}

fn set_alias_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    kind: SpecialAliasTable,
    sym: Symbol,
    val: SmallBytes,
) {
    let tbl = ctx.state.aliases_mut();
    match kind {
        SpecialAliasTable::Normal => {
            tbl.set_normal(sym, val);
        }
        SpecialAliasTable::Global => {
            tbl.set_global(sym, val);
        }
        SpecialAliasTable::Suffix => {
            tbl.set_suffix(sym, val);
        }
    }
}

fn apply_alias_table_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    kind: SpecialAliasTable,
    pairs: FxHashMap<SmallBytes, SmallBytes>,
    append: bool,
) {
    if !append {
        let tbl = ctx.state.aliases_mut();
        match kind {
            SpecialAliasTable::Normal => tbl.normal.clear(),
            SpecialAliasTable::Global => tbl.global.clear(),
            SpecialAliasTable::Suffix => tbl.suffix.clear(),
        }
        tbl.recompute_fingerprint();
    }
    for (k, v) in pairs {
        let sym = ctx.state.intern(k.as_bytes());
        set_alias_entry(ctx, kind, sym, v);
    }
}

fn define_function_from_body<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    body: &[u8],
) {
    let mut script = Vec::with_capacity(name.len() + body.len() + 24);
    script.extend_from_slice(b"function -- '");
    for &b in name {
        if b == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(b);
        }
    }
    script.extend_from_slice(b"' {\n");
    script.extend_from_slice(body);
    script.extend_from_slice(b"\n}");
    let dialect = ctx.state.policy.dialect;
    let _ = ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &script);
}
