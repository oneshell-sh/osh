//! In-place subscript and slice assignment (`_comps[k]=v`, `arr[i]=v`, `arr[i,j]=(...)`, `s[i]=x`).

use std::collections::BTreeMap;

use osh_core::{ArrayBase, DialectId, NulPolicy, SmallBytes, Symbol};
use osh_hir::{
    ArithId, ArrayInitItem, AssignRhs, AssignScope, Assignment, HirUnit, Subscript, WordId,
};
use osh_state::{
    InPlaceOutcome, ShellState, StateError, Value, resolve_sparse_index, strip_nul_bytes,
};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::{coerce_scalar_to_arith, eval_arith, eval_assoc_key};
use crate::error::VmError;
use crate::expand::param::label::{arith_subscript_source, name_element};
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::store_attr::{StoreAttr, store_text};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::resolve_var_name_lossy;
use crate::vm::assign::slice::{
    SubscriptRhs, apply_dense_subscript_plan, apply_scalar_subscript_assign, concat_bytes,
    resolve_dense_subscript_plan,
};
use crate::vm::assign::special::{
    alias_table_kind, define_function_from_body, get_alias_entry, maybe_warn_nested_var_kind,
    set_alias_entry, set_option_entry,
};
use crate::vm::xtrace::{self, Element};

#[derive(Copy, Clone, Eq, PartialEq)]
enum SubscriptTargetKind {
    Assoc,
    Dense,
    Sparse,
    Scalar,
    Numeric,
    NewAssoc,
    NewDense,
    NewSparse,
}

/// Which element a write goes to.
#[derive(Copy, Clone)]
enum ElementIndex {
    Word(WordId),
    /// A plain number or name, as `${name[index]}` stores it.
    Arith(ArithId),
    /// `[@]` or `[*]`.
    All,
}

impl ElementIndex {
    const fn of(subscript: &Subscript) -> Option<Self> {
        match subscript {
            Subscript::Index(arith) => Some(Self::Arith(*arith)),
            Subscript::IndexOrKey { key, .. }
            | Subscript::Key(key)
            | Subscript::Slice {
                raw_key: Some(key), ..
            } => Some(Self::Word(*key)),
            Subscript::At | Subscript::Star => Some(Self::All),
            Subscript::Slice { raw_key: None, .. } | Subscript::Fish(_) => None,
        }
    }

    fn assoc_key<W: OsWorld, B: BuiltinDispatcher<W>>(
        self,
        ctx: &mut ExecCtx<'_, W, B>,
        unit: &HirUnit,
    ) -> Result<SmallBytes, VmError> {
        match self {
            Self::Word(word) => expand_assoc_key_word(ctx, unit, word),
            Self::Arith(arith) => eval_assoc_key(ctx, unit, arith),
            Self::All => Ok(SmallBytes::from("@")),
        }
    }

    /// The subscript as it was written.
    fn source(self, state: &ShellState, unit: &HirUnit) -> SmallBytes {
        match self {
            Self::Word(word) => SmallBytes::from_slice(unit.written_text(word)),
            Self::Arith(arith) => arith_subscript_source(state, unit, arith),
            Self::All => SmallBytes::from("@"),
        }
    }

    /// The text of an index into an indexed array or a scalar.
    fn index_text<W: OsWorld, B: BuiltinDispatcher<W>>(
        self,
        ctx: &mut ExecCtx<'_, W, B>,
        unit: &HirUnit,
    ) -> Result<SmallBytes, VmError> {
        match self {
            Self::Word(word) => expand_word_scalar(ctx, unit, word),
            Self::Arith(arith) => Ok(eval_arith(ctx, unit, arith)?.to_small_bytes()),
            Self::All => Ok(SmallBytes::from("@")),
        }
    }
}

/// Assigns `val` to the element of `var` that `subscript` selects, as `var[subscript]=val` would.
///
/// Returns `false` if `subscript` does not select an element.
pub(crate) fn assign_element<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    subscript: &Subscript,
    val: SmallBytes,
) -> Result<bool, VmError> {
    let Some(index) = ElementIndex::of(subscript) else {
        return Ok(false);
    };
    let write = ElementWrite {
        scope: AssignScope::Default,
        env_prefix: false,
        append: false,
    };
    write_element(ctx, unit, var, index, SubscriptRhs::Scalar(val), write)?;
    Ok(true)
}

#[derive(Copy, Clone)]
struct ElementWrite {
    scope: AssignScope,
    env_prefix: bool,
    append: bool,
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
    if !env_prefix
        && ctx.state.policy.dialect == DialectId::Bash
        && ctx
            .state
            .interner
            .try_resolve(var)
            .is_some_and(crate::vm::assign::bash_special::is_bash_noassign_var)
    {
        return Ok(());
    }
    let rhs = match &assign.rhs {
        AssignRhs::Scalar(w) => {
            let text = expand_word_scalar(ctx, unit, *w)?;
            xtrace::record_scalar(ctx, text.as_bytes());
            SubscriptRhs::Scalar(text)
        }
        AssignRhs::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let ArrayInitItem::Value(w) = item {
                    parts.extend(expand_word_fields(ctx, unit, *w)?);
                }
            }
            let elements = parts.iter().map(|part| Element::plain(part.as_bytes()));
            xtrace::record_array(ctx, elements);
            SubscriptRhs::Array(parts)
        }
    };

    let write = ElementWrite {
        scope,
        env_prefix,
        append: assign.append,
    };
    write_element(ctx, unit, var, ElementIndex::Word(index), rhs, write)
}

/// Converts `text` as an element of `var` and returns how `+=` joins it.
fn convert_for<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var: Symbol,
    text: SmallBytes,
) -> Result<(SmallBytes, StoreAttr), VmError> {
    let flags = StoreAttr::flags_of(ctx.state, var);
    let attr = StoreAttr::of_elements(flags, ctx.state.policy.dialect);
    let text = attr.element(text, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
    Ok((text, attr))
}

fn write_element<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: ElementIndex,
    rhs: SubscriptRhs,
    write: ElementWrite,
) -> Result<(), VmError> {
    let ElementWrite {
        scope,
        env_prefix,
        append,
    } = write;
    let existing_kind = {
        let existing_slot = ctx.state.scopes.try_get(var, ctx.state.policy.scope_mode)?;
        if existing_slot.is_none() {
            if !env_prefix
                && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                && ctx.state.interner.try_resolve(var) == Some(b"argv")
            {
                let key = index.index_text(ctx, unit)?;
                let mut params = ctx.state.scopes.positional_params().to_vec();
                let plan =
                    resolve_dense_subscript_plan(ctx, None, &params, key.as_bytes(), append)?;
                apply_dense_subscript_plan(
                    &mut params,
                    ctx.state.policy.array_base,
                    plan,
                    rhs,
                    append,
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
                let key = index.assoc_key(ctx, unit)?;
                let rhs_scalar = rhs.into_scalar();
                let ksym = ctx.state.intern(key.as_bytes());
                let next_val = if append {
                    let existing = get_alias_entry(ctx, alias_kind, ksym).unwrap_or_default();
                    concat_bytes(existing.as_bytes(), rhs_scalar.as_bytes())
                } else {
                    rhs_scalar
                };
                set_alias_entry(ctx, alias_kind, ksym, next_val);
                return Ok(());
            }
            if ctx.state.policy.dialect == osh_core::DialectId::Zsh
                && ctx.state.interner.try_resolve(var) == Some(b"functions")
            {
                let key = index.assoc_key(ctx, unit)?;
                let rhs_scalar = rhs.into_scalar();
                if !key.is_empty() {
                    define_function_from_body(ctx, key.as_bytes(), rhs_scalar.as_bytes());
                }
                return Ok(());
            }
            if !env_prefix
                && ctx.state.policy.dialect == osh_core::DialectId::Zsh
                && ctx.state.interner.try_resolve(var) == Some(b"options")
            {
                let key = index.assoc_key(ctx, unit)?;
                let rhs_scalar = rhs.into_scalar();
                set_option_entry(ctx.state, ctx.world, key.as_bytes(), rhs_scalar.as_bytes());
                return Ok(());
            }
        }
        let is_bash = ctx.state.policy.dialect == DialectId::Bash;
        match existing_slot.and_then(|s| s.value.as_ref()) {
            Some(Value::AssocArray(_)) => SubscriptTargetKind::Assoc,
            Some(Value::SparseArray(_)) => SubscriptTargetKind::Sparse,
            Some(Value::DenseArray(_)) => SubscriptTargetKind::Dense,
            Some(Value::Scalar(_)) if is_bash => SubscriptTargetKind::NewSparse,
            Some(Value::Scalar(_)) => SubscriptTargetKind::Scalar,
            Some(Value::Integer(_) | Value::Float(_)) if is_bash => SubscriptTargetKind::NewSparse,
            Some(Value::Integer(_) | Value::Float(_)) => SubscriptTargetKind::Numeric,
            None => {
                let existing_is_assoc =
                    existing_slot.is_some_and(|s| s.flags.contains(osh_state::VarFlags::ASSOC));
                if scope == AssignScope::Assoc || existing_is_assoc {
                    SubscriptTargetKind::NewAssoc
                } else if is_bash {
                    SubscriptTargetKind::NewSparse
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
            append,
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
            append,
            existing_kind == SubscriptTargetKind::Dense,
            strip_nuls,
        ),
        SubscriptTargetKind::Sparse | SubscriptTargetKind::NewSparse => {
            let key = index.index_text(ctx, unit)?;
            let source = index.source(ctx.state, unit);
            let place = (key.as_bytes(), source.as_bytes());
            apply_sparse_subscript_raw(ctx, var, place, rhs.into_scalar(), write)
        }
        SubscriptTargetKind::Numeric | SubscriptTargetKind::Scalar => {
            if rhs.is_array() {
                let var_name = resolve_var_name_lossy(ctx, var);
                return Err(VmError::Runtime(format!(
                    "{var_name}: attempt to assign array value to non-array"
                )));
            }
            if existing_kind == SubscriptTargetKind::Numeric && append {
                return Err(VmError::Runtime(
                    "attempt to add to slice of a numeric variable".to_owned(),
                ));
            }
            if existing_kind == SubscriptTargetKind::Numeric {
                // A number has no characters, so the subscript does not matter.
                return store_text(var, rhs.into_scalar(), ctx.state, ctx.world, ctx.host);
            }
            let key = index.index_text(ctx, unit)?;
            let cur = ctx
                .state
                .scopes
                .try_get(var, ctx.state.policy.scope_mode)?
                .and_then(|s| s.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '))
                .unwrap_or_default();
            let var_name = resolve_var_name_lossy(ctx, var);
            let rhs_scalar = rhs.into_scalar();
            let updated = apply_scalar_subscript_assign(
                ctx,
                &var_name,
                &cur,
                key.as_bytes(),
                &rhs_scalar,
                append,
            )?;
            let container = Value::Scalar(updated);
            ctx.state
                .scopes
                .set_var(var, container, scope, &ctx.state.policy)
                .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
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
    index: ElementIndex,
    rhs: SubscriptRhs,
    scope: AssignScope,
    env_prefix: bool,
    append: bool,
    try_in_place: bool,
    strip_nuls: bool,
) -> Result<(), VmError> {
    let key = index.assoc_key(ctx, unit)?;
    if key.is_empty() && ctx.state.policy.dialect == DialectId::Bash {
        let source = index.source(ctx.state, unit);
        let name = ctx.state.interner.resolve_small(var).as_bytes();
        return Err(name_element(
            StateError::BadSubscript,
            name,
            source.as_bytes(),
        ));
    }
    if rhs.is_array()
        || is_unquoted_wildcard_assoc_subscript(unit, index)
        || matches!(
            key.as_bytes().get(..3),
            Some(b"(I)" | b"(i)" | b"(R)" | b"(r)")
        )
    {
        let var_name = resolve_var_name_lossy(ctx, var);
        return Err(VmError::Runtime(format!(
            "{var_name}: attempt to set slice of associative array"
        )));
    }
    if !try_in_place && !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var_kind(ctx.state, ctx.world, var, "association");
    }
    let (mut val, attr) = convert_for(ctx, var, rhs.into_scalar())?;
    let mut append = append;
    if append && attr.is_numeric() {
        let slot = ctx.state.scopes.try_get(var, ctx.state.policy.scope_mode)?;
        let old = slot
            .and_then(|slot| slot.value.as_ref())
            .and_then(|map| map.get_assoc(key.as_bytes()));
        if let Some(old) = old {
            val = attr.join(old, &val, |raw| coerce_scalar_to_arith(ctx, raw, 0))?;
        }
        append = false;
    }
    let mut key_opt = Some(key);
    let mut val_opt = Some(val);
    if try_in_place {
        let outcome = ctx
            .state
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
                insert_assoc_entry(map, k, v, append, attr);
                true
            })
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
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
    insert_assoc_entry(&mut map, k, v, append, attr);
    ctx.state
        .scopes
        .set_var(
            var,
            Value::AssocArray(Box::new(map)),
            scope,
            &ctx.state.policy,
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    Ok(())
}

fn is_unquoted_wildcard_assoc_subscript(unit: &HirUnit, index: ElementIndex) -> bool {
    let index = match index {
        ElementIndex::Word(index) => index,
        ElementIndex::Arith(_) => return false,
        ElementIndex::All => return true,
    };
    let Some((word, _)) = unit.word(index) else {
        return false;
    };
    matches!(
        word.parts.as_slice(),
        [osh_hir::WordPart::Literal { bytes, quoted: false }]
            if matches!(bytes.as_bytes(), b"*" | b"@")
    ) || matches!(
        word.parts.as_slice(),
        [osh_hir::WordPart::Glob(osh_hir::GlobPart::Star)]
    )
}

fn insert_assoc_entry(
    map: &mut FxHashMap<SmallBytes, SmallBytes>,
    key: SmallBytes,
    val: SmallBytes,
    append: bool,
    attr: StoreAttr,
) {
    if append && let Some(existing) = map.get_mut(&key) {
        *existing = attr.append(existing, &val);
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
    index: ElementIndex,
    rhs: SubscriptRhs,
    scope: AssignScope,
    env_prefix: bool,
    append: bool,
    try_in_place: bool,
    strip_nuls: bool,
) -> Result<(), VmError> {
    let key = index.index_text(ctx, unit)?;
    let plan = resolve_dense_subscript_plan(ctx, Some(var), &[], key.as_bytes(), append)?;
    if !try_in_place && !env_prefix && scope == AssignScope::Default {
        maybe_warn_nested_var_kind(ctx.state, ctx.world, var, "array");
    }
    let base = ctx.state.policy.array_base;
    let mut rhs_opt = Some(rhs);
    if try_in_place {
        let outcome = ctx
            .state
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
            })
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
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
        .set_var(var, Value::DenseArray(elems), scope, &ctx.state.policy)
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    if matches!(ctx.state.interner.try_resolve(var), Some(b"path" | b"PATH")) {
        ctx.state.path_cache.clear();
    }
    Ok(())
}

/// Applies a write through a subscripted nameref (`declare -n r='a[1]'; r=val` or `r+=val`).
pub(super) fn apply_nameref_subscript_write<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assign: &Assignment,
    target: Symbol,
    sub_bytes: &[u8],
    scope: AssignScope,
    _env_prefix: bool,
) -> Result<(), VmError> {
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
        let mut map = match ctx
            .state
            .scopes
            .try_get(target, ctx.state.policy.scope_mode)?
            .and_then(|s| s.value.as_ref())
        {
            Some(Value::AssocArray(old)) => (**old).clone(),
            _ => FxHashMap::default(),
        };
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
                Value::AssocArray(Box::new(map)),
                scope,
                &ctx.state.policy,
            )
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
        return Ok(());
    }
    let write = ElementWrite {
        scope,
        env_prefix: false,
        append: assign.append,
    };
    apply_sparse_subscript_raw(ctx, target, (sub_bytes, sub_bytes), val, write)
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
fn apply_sparse_subscript_raw<W: OsWorld, B: BuiltinDispatcher<W>>(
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
    if source.is_empty() {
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
