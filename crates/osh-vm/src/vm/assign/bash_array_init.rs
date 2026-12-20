//! Bash 5.3 two-phase compound array assignment (`a=(...)`).

use std::collections::BTreeMap;
use std::sync::Arc;

use osh_core::{ArrayBase, SmallBytes, Symbol};
use osh_hir::{ArrayInitItem, AssignScope, HirUnit};
use osh_state::{Value, resolve_sparse_index};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::store_attr::StoreAttr;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::special::AssignOutcome;

enum BashExpandedAssocItem {
    Keyed(SmallBytes, SmallBytes, bool),
    Positional(SmallBytes),
}

enum BashExpandedIndexedItem {
    Push(SmallBytes),
    Keyed {
        k_str: SmallBytes,
        val: SmallBytes,
        append: bool,
    },
}

/// Evaluates and applies a Bash non-append compound array assignment (`a=(...)`) matching Bash
/// 5.3 two-phase semantics: expand compound words first, reset/create the target array, then
/// bind items sequentially so partial successes persist on later subscript errors.
#[expect(
    clippy::too_many_arguments,
    reason = "Bash compound array binding needs target scope, existing-assoc flag, and element attributes"
)]
pub(super) fn apply_bash_array_init_fresh<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    items: &[ArrayInitItem],
    target_scope: AssignScope,
    rhs_scope: AssignScope,
    existing_is_assoc: bool,
    attr: StoreAttr,
) -> Result<AssignOutcome, VmError> {
    let is_assoc =
        rhs_scope == AssignScope::Assoc || (rhs_scope != AssignScope::Array && existing_is_assoc);
    if is_assoc {
        return apply_bash_assoc_init(ctx, unit, sym, items, target_scope, attr);
    }
    apply_bash_indexed_init(ctx, unit, sym, items, target_scope, attr)
}

fn apply_bash_assoc_init<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    items: &[ArrayInitItem],
    target_scope: AssignScope,
    attr: StoreAttr,
) -> Result<AssignOutcome, VmError> {
    let has_keyed = items
        .iter()
        .any(|it| matches!(it, ArrayInitItem::Keyed { .. }));
    let expanded: Vec<BashExpandedAssocItem> = if has_keyed {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                ArrayInitItem::Keyed { key, value, append } => {
                    let k = expand_assoc_key_word(ctx, unit, *key)?;
                    let v = expand_word_scalar(ctx, unit, *value)?;
                    out.push(BashExpandedAssocItem::Keyed(k, v, *append));
                }
                ArrayInitItem::Value(w) => {
                    out.push(BashExpandedAssocItem::Positional(expand_word_scalar(
                        ctx, unit, *w,
                    )?));
                }
            }
        }
        out
    } else {
        let mut raw = Vec::with_capacity(items.len());
        for item in items {
            if let ArrayInitItem::Value(w) = item {
                raw.push(expand_word_scalar(ctx, unit, *w)?);
            }
        }
        let mut out = Vec::with_capacity(raw.len().div_ceil(2));
        let mut iter = raw.into_iter();
        while let Some(k) = iter.next() {
            let v = iter.next().unwrap_or_default();
            if k.is_empty() {
                crate::vm::diag::write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    None,
                    br#""": bad array subscript"#,
                );
                continue;
            }
            out.push(BashExpandedAssocItem::Keyed(k, v, false));
        }
        out
    };

    ctx.state
        .core
        .scopes
        .set_var(
            sym,
            Value::AssocArray(Arc::default()),
            target_scope,
            &ctx.state.core.options,
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;

    let mut map = FxHashMap::default();
    let mut aborted = false;
    for item in expanded {
        match item {
            BashExpandedAssocItem::Positional(word) => {
                let vname = crate::vm::assign::resolve_var_name_lossy(ctx, sym);
                let msg = format!(
                    "{vname}: {}: must use subscript when assigning associative array",
                    String::from_utf8_lossy(word.as_bytes())
                );
                crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                aborted = true;
            }
            BashExpandedAssocItem::Keyed(k, raw_v, append) => {
                let v = attr.element(raw_v, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
                if append && let Some(existing) = map.get_mut(&k) {
                    *existing = attr.append(existing, &v);
                } else {
                    map.insert(k, v);
                }
            }
        }
    }
    ctx.state
        .core
        .scopes
        .set_var(
            sym,
            Value::AssocArray(Arc::new(map)),
            target_scope,
            &ctx.state.core.options,
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    Ok(if aborted {
        AssignOutcome::AbortCommand
    } else {
        AssignOutcome::Ok
    })
}

fn apply_bash_indexed_init<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: Symbol,
    items: &[ArrayInitItem],
    target_scope: AssignScope,
    attr: StoreAttr,
) -> Result<AssignOutcome, VmError> {
    let has_keyed = items
        .iter()
        .any(|it| matches!(it, ArrayInitItem::Keyed { .. }));
    let mut expanded = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ArrayInitItem::Value(w) => {
                for field in expand_word_fields(ctx, unit, *w)? {
                    expanded.push(BashExpandedIndexedItem::Push(field));
                }
            }
            ArrayInitItem::Keyed { key, value, append } => {
                let k_str = expand_word_scalar(ctx, unit, *key)?;
                let val = expand_word_scalar(ctx, unit, *value)?;
                expanded.push(BashExpandedIndexedItem::Keyed {
                    k_str,
                    val,
                    append: *append,
                });
            }
        }
    }

    ctx.state
        .core
        .scopes
        .set_var(
            sym,
            Value::SparseArray(Box::default()),
            target_scope,
            &ctx.state.core.options,
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;

    let mut map = BTreeMap::new();
    let mut next_key = 0usize;
    let mut aborted = false;
    let mut fatal_bad_sub: Option<String> = None;
    for item in expanded {
        match item {
            BashExpandedIndexedItem::Push(field) => {
                let v = attr.element(field, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
                map.insert(next_key, v);
                next_key = next_key.saturating_add(1);
            }
            BashExpandedIndexedItem::Keyed { k_str, val, append } => {
                if !has_keyed {
                    continue;
                }
                if k_str.is_empty() {
                    let msg = format!(
                        "[]={}: bad array subscript",
                        String::from_utf8_lossy(val.as_bytes())
                    );
                    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                    aborted = true;
                    break;
                }
                if matches!(k_str.as_bytes(), b"*" | b"@") {
                    let msg = format!(
                        "[{}]={}: cannot assign to non-numeric index",
                        String::from_utf8_lossy(k_str.as_bytes()),
                        String::from_utf8_lossy(val.as_bytes())
                    );
                    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                    aborted = true;
                    break;
                }
                if ctx.state.get_bash_shopt("array_expand_once") == Some(true)
                    && (k_str.as_bytes().windows(2).any(|w| w == b"$(")
                        || k_str.as_bytes().contains(&b'`'))
                {
                    let tok = String::from_utf8_lossy(k_str.as_bytes());
                    let msg = format!(
                        "{tok}: arithmetic syntax error: operand expected (error token is \"{tok}\")"
                    );
                    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                    aborted = true;
                    break;
                }
                let arith_key;
                let eff_k = if k_str.as_bytes().contains(&0x01) {
                    let mut buf = Vec::with_capacity(k_str.len());
                    let mut it = k_str.as_bytes().iter().copied();
                    while let Some(b) = it.next() {
                        if b == 0x01 {
                            if let Some(next_b) = it.next() {
                                buf.push(next_b);
                            }
                        } else {
                            buf.push(b);
                        }
                    }
                    arith_key = buf;
                    arith_key.as_slice()
                } else {
                    k_str.as_bytes()
                };
                let idx = match coerce_scalar_to_arith(ctx, eff_k, 0) {
                    Ok(v) => v.to_int(),
                    Err(VmError::Arith(msg)) => {
                        crate::vm::diag::write_diag_stderr(
                            ctx.state,
                            ctx.world,
                            None,
                            msg.as_bytes(),
                        );
                        aborted = true;
                        break;
                    }
                    Err(err) => return Err(err),
                };
                let Some(k) = resolve_sparse_index(idx, &map, ArrayBase::ZeroBased) else {
                    let msg = format!(
                        "[{idx}]={}: bad array subscript",
                        String::from_utf8_lossy(val.as_bytes())
                    );
                    fatal_bad_sub = Some(msg);
                    break;
                };
                let v = attr.element(val, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
                if append && let Some(existing) = map.get_mut(&k) {
                    *existing = attr.append(existing, &v);
                } else {
                    map.insert(k, v);
                }
                next_key = k.saturating_add(1);
            }
        }
    }
    ctx.state
        .core
        .scopes
        .set_var(
            sym,
            Value::SparseArray(Box::new(map)),
            target_scope,
            &ctx.state.core.options,
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    if let Some(msg) = fatal_bad_sub {
        return Err(VmError::Runtime(msg));
    }
    Ok(if aborted {
        AssignOutcome::AbortCommand
    } else {
        AssignOutcome::Ok
    })
}
