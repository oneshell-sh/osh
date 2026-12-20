//! Subscripted nameref writes (`declare -n r='a[1]'; r=val`) and Bash sparse-array subscript writes.

use std::collections::BTreeMap;
use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, NulPolicy, SmallBytes, Symbol, is_valid_ident};
use osh_hir::{ArrayInitItem, AssignRhs, AssignScope, HirUnit};
use osh_state::{
    InPlaceOutcome, StateError, Value, VarFlags, resolve_sparse_index, strip_nul_bytes,
};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::param::label::name_element;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::slice::SubscriptRhs;
use crate::vm::assign::special::AssignOutcome;
use crate::vm::assign::subscript::{ElementWrite, convert_for, insert_assoc_entry};
use crate::vm::xtrace;

pub(crate) fn is_valid_bash_nameref_rhs(val: &[u8]) -> bool {
    if val.is_empty() {
        return false;
    }
    if is_valid_ident(val) {
        return true;
    }
    let Some(open) = val.iter().position(|&b| b == b'[') else {
        return false;
    };
    if !val.ends_with(b"]") || !is_valid_ident(&val[..open]) {
        return false;
    }
    let sub = &val[open + 1..val.len() - 1];
    !sub.is_empty()
}

/// Handles assignment to an uninitialized Bash nameref (`declare -n r; r=val` or `r=(...)`).
/// Returns `Ok(Some(outcome))` if handled, or `Ok(None)` to proceed with normal assignment.
pub(super) fn try_assign_uninit_bash_nameref<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assign: &osh_hir::Assignment,
    sym: Symbol,
    scope: AssignScope,
) -> Result<Option<AssignOutcome>, VmError> {
    if ctx.state.policy.dialect != DialectId::Bash || scope == AssignScope::EnvPrefix {
        return Ok(None);
    }
    let mode = ctx.state.policy.scope_mode;
    let Some((nr_fi, _, target, None, nr_flags)) = ctx.state.scopes.lookup_nameref_cell(sym, mode)
    else {
        return Ok(None);
    };
    if !ctx.state.scopes.is_empty_nameref_target(target) {
        return Ok(None);
    }
    if nr_flags.contains(VarFlags::READONLY) {
        let vname = crate::vm::assign::resolve_var_name_lossy(ctx, sym);
        let msg = format!("{vname}: readonly variable");
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(Some(AssignOutcome::AbortCommand));
    }
    if matches!(assign.rhs, AssignRhs::Array(_)) {
        let vname = crate::vm::assign::resolve_var_name_lossy(ctx, sym);
        let msg = format!("warning: {vname}: removing nameref attribute");
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        ctx.state.scopes.remove_nameref_attr(
            nr_fi,
            sym,
            None,
            VarFlags::empty(),
            VarFlags::empty(),
        );
        return Ok(None);
    }
    let AssignRhs::Scalar(w) = assign.rhs else {
        return Ok(None);
    };
    let text = expand_word_scalar(ctx, unit, w)?;
    xtrace::record_scalar(ctx, text.as_bytes());
    let rhs = text.as_bytes();
    if !is_valid_bash_nameref_rhs(rhs) {
        let rstr = String::from_utf8_lossy(rhs);
        let msg = format!("`{rstr}': not a valid identifier");
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(Some(AssignOutcome::AbortCommand));
    }
    let vname_bytes = ctx
        .state
        .interner
        .try_resolve(sym)
        .unwrap_or_default()
        .to_vec();
    let self_ref = rhs == vname_bytes.as_slice()
        || rhs
            .iter()
            .position(|&b| b == b'[')
            .is_some_and(|o| &rhs[..o] == vname_bytes.as_slice());
    if self_ref {
        let vname = String::from_utf8_lossy(&vname_bytes);
        if !ctx.state.in_function() {
            let msg = format!("{vname}: nameref variable self references not allowed");
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return Ok(Some(AssignOutcome::AbortCommand));
        }
        let msg = format!("warning: {vname}: circular name reference");
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
    }
    if let Some(open) = rhs.iter().position(|&b| b == b'[') {
        let nt = ctx.state.intern(&rhs[..open]);
        let sub = SmallBytes::from_slice(&rhs[open + 1..rhs.len() - 1]);
        ctx.state.scopes.update_nameref_cell(
            nr_fi,
            sym,
            Some((nt, Some(sub))),
            VarFlags::empty(),
            VarFlags::empty(),
        );
    } else {
        let nt = ctx.state.intern(rhs);
        ctx.state.scopes.update_nameref_cell(
            nr_fi,
            sym,
            Some((nt, None)),
            VarFlags::empty(),
            VarFlags::empty(),
        );
    }
    Ok(Some(AssignOutcome::Ok))
}

/// Handles a Bash `NamerefCycle` during assignment (`x=4` at global scope or fallback in function).
pub(super) fn handle_bash_nameref_cycle_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assign: &osh_hir::Assignment,
    sym: Symbol,
    plain: crate::store_attr::StoreAttr,
) -> Result<AssignOutcome, VmError> {
    let vname = crate::vm::assign::resolve_var_name_lossy(ctx, sym);
    if !ctx.state.in_function() {
        let msg = format!("warning: {vname}: circular name reference");
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(AssignOutcome::AbortCommand);
    }
    let msg = format!(
        "warning: {vname}: maximum nameref depth ({}) exceeded",
        osh_state::MAX_NAMEREF_HOPS
    );
    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
    let (mut val, _) = crate::vm::assign::eval_fresh_rhs(
        ctx,
        unit,
        sym,
        &assign.rhs,
        AssignScope::Global,
        false,
        plain,
    )?;
    if assign.append {
        let cur = ctx.state.scopes.frames[osh_state::GLOBAL_FRAME_IDX]
            .find_slot(sym)
            .and_then(
                |si| match &ctx.state.scopes.frames[osh_state::GLOBAL_FRAME_IDX].slots[si] {
                    osh_state::ScopeCell::Slot(s) => {
                        s.value.as_ref().map(|v| v.to_scalar_bytes(b' '))
                    }
                    _ => None,
                },
            )
            .unwrap_or_default();
        let mut buf = cur.as_bytes().to_vec();
        buf.extend_from_slice(val.to_scalar_bytes(b' ').as_bytes());
        val = Value::Scalar(SmallBytes::from(buf));
    }
    ctx.state
        .scopes
        .set_var(sym, val, AssignScope::Global, &ctx.state.policy)
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    Ok(AssignOutcome::Ok)
}

/// Applies a write through a subscripted nameref (`declare -n r='a[1]'; r=val` or `r+=val`).
pub(super) fn apply_nameref_subscript_write<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assign: &osh_hir::Assignment,
    lhs_sym: Symbol,
    target: Symbol,
    sub_bytes: &[u8],
    scope: AssignScope,
) -> Result<AssignOutcome, VmError> {
    if ctx.state.policy.dialect == DialectId::Bash && matches!(assign.rhs, AssignRhs::Array(_)) {
        let tname = crate::vm::assign::resolve_var_name_lossy(ctx, target);
        let msg = format!(
            "`{tname}[{}]': not a valid identifier",
            String::from_utf8_lossy(sub_bytes)
        );
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(AssignOutcome::AbortCommand);
    }
    if ctx.state.policy.dialect == DialectId::Bash
        && lhs_sym == target
        && let Some((_, _, nr_target, Some(_), _)) = ctx
            .state
            .scopes
            .lookup_nameref_cell(lhs_sym, ctx.state.policy.scope_mode)
        && nr_target == lhs_sym
    {
        let tname = crate::vm::assign::resolve_var_name_lossy(ctx, target);
        let msg = format!(
            "`{tname}[{}]': not a valid identifier",
            String::from_utf8_lossy(sub_bytes)
        );
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(AssignOutcome::AbortCommand);
    }
    if ctx.state.policy.dialect == DialectId::Bash
        && let Some((nr_fi, _, nr_target, _, nr_flags)) = ctx
            .state
            .scopes
            .lookup_nameref_cell(target, ctx.state.policy.scope_mode)
    {
        let tname = crate::vm::assign::resolve_var_name_lossy(ctx, target);
        if nr_flags.contains(VarFlags::READONLY)
            && !ctx.state.scopes.is_empty_nameref_target(nr_target)
        {
            let msg = format!("{tname}: readonly variable");
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return Ok(AssignOutcome::AbortCommand);
        }
        let msg = format!("warning: {tname}: removing nameref attribute");
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        ctx.state.scopes.remove_nameref_attr(
            nr_fi,
            target,
            None,
            VarFlags::empty(),
            VarFlags::empty(),
        );
    }
    let val = match &assign.rhs {
        AssignRhs::Scalar(w) => {
            let text = expand_word_scalar(ctx, unit, *w)?;
            xtrace::record_scalar(ctx, text.as_bytes());
            text
        }
        AssignRhs::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let ArrayInitItem::Value(w) = item {
                    parts.extend(expand_word_fields(ctx, unit, *w)?);
                }
            }
            SubscriptRhs::Array(parts).into_scalar()
        }
    };
    let strip_nuls = ctx.state.policy.nul_in_scalar == NulPolicy::StripSilent;
    let is_assoc = ctx
        .state
        .scopes
        .try_get(target, ctx.state.policy.scope_mode)?
        .is_some_and(|s| {
            matches!(s.value, Some(Value::AssocArray(_)))
                || s.flags.contains(osh_state::VarFlags::ASSOC)
        });
    if is_assoc {
        let slot = ctx
            .state
            .scopes
            .try_get(target, ctx.state.policy.scope_mode)?;
        let mut map = slot
            .and_then(|s| s.value.as_ref())
            .map_or_else(FxHashMap::default, Value::to_assoc);
        let k = if strip_nuls {
            strip_nul_bytes(SmallBytes::from_slice(sub_bytes))
        } else {
            SmallBytes::from_slice(sub_bytes)
        };
        let v = if strip_nuls {
            strip_nul_bytes(val)
        } else {
            val
        };
        let (v, attr) = convert_for(ctx, target, v)?;
        insert_assoc_entry(&mut map, k, v, assign.append, attr);
        ctx.state
            .scopes
            .set_var(
                target,
                Value::AssocArray(Arc::new(map)),
                scope,
                &ctx.state.policy,
            )
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
        return Ok(AssignOutcome::Ok);
    }
    let write = ElementWrite {
        scope,
        env_prefix: false,
        append: assign.append,
    };
    let expanded;
    let eff_sub = if ctx.state.policy.dialect == DialectId::Bash
        && ctx.state.get_bash_shopt("array_expand_once") != Some(true)
        && (sub_bytes.contains(&b'$') || sub_bytes.contains(&b'`'))
    {
        expanded = ctx
            .host
            .expand_text(ctx.state, ctx.world, SmallBytes::from_slice(sub_bytes))?;
        expanded.as_bytes()
    } else {
        sub_bytes
    };
    apply_sparse_subscript_raw(ctx, target, (eff_sub, sub_bytes), val, write)?;
    Ok(AssignOutcome::Ok)
}

/// Where a subscript of a Bash array points, or `None` if it lies before the first element.
fn element_position(value: Option<&Value>, idx: i64) -> Option<usize> {
    match value {
        Some(Value::SparseArray(map)) => resolve_sparse_index(idx, map, ArrayBase::ZeroBased),
        _ if idx >= 0 => usize::try_from(idx).ok(),
        Some(Value::DenseArray(elems)) => elems
            .len()
            .checked_sub(usize::try_from(idx.unsigned_abs()).ok()?),
        Some(_) => (idx == -1).then_some(0),
        None => None,
    }
}

/// Writes an element of a Bash array. `source` is the subscript as it was written.
pub(super) fn apply_sparse_subscript_raw<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var: Symbol,
    (key_bytes, source): (&[u8], &[u8]),
    val: SmallBytes,
    write: ElementWrite,
) -> Result<(), VmError> {
    let ElementWrite {
        scope, mut append, ..
    } = write;
    let bad_subscript = |ctx: &ExecCtx<'_, W, B>| {
        let name = ctx.state.interner.resolve_small(var).as_bytes();
        name_element(StateError::BadSubscript, name, source)
    };
    if source.is_empty() || matches!(key_bytes, b"*" | b"@") {
        return Err(bad_subscript(ctx));
    }
    let idx = coerce_scalar_to_arith(ctx, key_bytes, 0)?.to_int();
    let val = if ctx.state.policy.nul_in_scalar == NulPolicy::StripSilent {
        strip_nul_bytes(val)
    } else {
        val
    };
    let (mut val, attr) = convert_for(ctx, var, val)?;
    if idx < 0 || (append && attr.is_numeric()) {
        let slot = ctx.state.scopes.try_get(var, ctx.state.policy.scope_mode)?;
        let value = slot.and_then(|slot| slot.value.as_ref());
        if element_position(value, idx).is_none() {
            return Err(bad_subscript(ctx));
        }
        if append && attr.is_numeric() {
            let old = match value {
                Some(array) if array.is_array() => array.get_indexed(idx, ArrayBase::ZeroBased),
                Some(text) if matches!(idx, 0 | -1) => Some(text.to_scalar_bytes(b' ')),
                _ => None,
            };
            if let Some(old) = old {
                val = attr.join(old, &val, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
            }
            append = false;
        }
    }
    let mut val_opt = Some(val);
    let mut insert = |map: &mut BTreeMap<usize, SmallBytes>| {
        let key = resolve_sparse_index(idx, map, ArrayBase::ZeroBased);
        if let (Some(key), Some(val)) = (key, val_opt.take()) {
            if append && let Some(existing) = map.get_mut(&key) {
                *existing = attr.append(existing, &val);
            } else {
                map.insert(key, val);
            }
        }
    };
    let outcome = ctx
        .state
        .scopes
        .mutate_var_in_place(var, scope, &ctx.state.policy, |cur| match cur {
            Value::SparseArray(map) => {
                insert(map);
                true
            }
            _ => false,
        })
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    if outcome == InPlaceOutcome::Mutated {
        return Ok(());
    }
    let mut map = match ctx
        .state
        .scopes
        .try_get(var, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.as_ref())
    {
        Some(Value::SparseArray(old)) => (**old).clone(),
        Some(Value::DenseArray(old)) => old.iter().cloned().enumerate().collect(),
        Some(other) => BTreeMap::from([(0, other.to_scalar_bytes(b' '))]),
        None => BTreeMap::new(),
    };
    insert(&mut map);
    ctx.state
        .scopes
        .set_var(
            var,
            Value::SparseArray(Box::new(map)),
            scope,
            &ctx.state.policy,
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    Ok(())
}
