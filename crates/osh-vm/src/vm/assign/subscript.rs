//! In-place subscript and slice assignment (`_comps[k]=v`, `arr[i]=v`, `arr[i,j]=(...)`, `s[i]=x`).

use std::sync::Arc;

use osh_core::{DialectId, NulPolicy, SmallBytes, Symbol};
use osh_hir::{
    ArithId, ArrayInitItem, AssignRhs, AssignScope, Assignment, HirUnit, Subscript, WordId,
};
use osh_state::{InPlaceOutcome, ShellState, StateError, Value, strip_nul_bytes};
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
use crate::vm::assign::sparse::apply_sparse_subscript_raw;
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
            Subscript::Slice { raw_key: None, .. } => None,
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
pub(super) struct ElementWrite {
    pub(super) scope: AssignScope,
    pub(super) env_prefix: bool,
    pub(super) append: bool,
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
    if env_prefix && ctx.state.core.options.dialect == DialectId::Bash {
        let vname = resolve_var_name_lossy(ctx, var);
        let msg = format!(
            "`{vname}[{}]': not a valid identifier",
            String::from_utf8_lossy(unit.written_text(index))
        );
        crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        return Ok(());
    }
    if !env_prefix
        && ctx.state.core.options.dialect == DialectId::Bash
        && ctx
            .state
            .core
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
pub(super) fn convert_for<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var: Symbol,
    text: SmallBytes,
) -> Result<(SmallBytes, StoreAttr), VmError> {
    let flags = StoreAttr::flags_of(ctx.state, var);
    let attr = StoreAttr::of_elements(flags, ctx.state.core.options.dialect);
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
    if !env_prefix
        && ctx.state.core.options.dialect == DialectId::Zsh
        && !ctx.state.session.zgdbm.bindings.is_empty()
        && ctx
            .state
            .core
            .interner
            .try_resolve(var)
            .is_some_and(|name| {
                let depth = ctx.state.core.scopes.frames.len().saturating_sub(1);
                ctx.state.session.zgdbm.find_active(name, depth).is_some()
            })
    {
        let key = index.assoc_key(ctx, unit)?;
        let rhs_scalar = rhs.into_scalar();
        let _ = crate::vm::assign::special_sync::try_write_zgdbm_subscript(
            ctx, var, key, rhs_scalar, append,
        )?;
        return Ok(());
    }
    let existing_kind = {
        let existing_slot = ctx.state.core.scopes.try_get(var)?;
        if existing_slot.is_none() {
            if !env_prefix && ctx.state.core.options.dialect == DialectId::Bash {
                if let Some((_, _, None, None, _)) = ctx.state.core.scopes.lookup_nameref_cell(var)
                {
                    crate::vm::diag::write_diag_stderr(
                        ctx.state,
                        ctx.world,
                        None,
                        b"`': not a valid identifier",
                    );
                    return Ok(());
                }
                if let Ok(Some((target, sub))) =
                    ctx.state.core.scopes.resolve_nameref_subscript(var)
                {
                    let tname = resolve_var_name_lossy(ctx, target);
                    let msg = format!(
                        "`{tname}[{}]': not a valid identifier",
                        String::from_utf8_lossy(sub.as_bytes())
                    );
                    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                    return Ok(());
                }
            }
            if !env_prefix
                && ctx.state.core.options.dialect == osh_core::DialectId::Zsh
                && !crate::vm::assign::special::is_posix_sh_startup_emulation(ctx.state)
                && ctx.state.core.interner.try_resolve(var) == Some(b"argv")
            {
                let key = index.index_text(ctx, unit)?;
                let mut params = ctx.state.core.scopes.positional_params().to_vec();
                let plan =
                    resolve_dense_subscript_plan(ctx, None, &params, key.as_bytes(), append)?;
                apply_dense_subscript_plan(
                    &mut params,
                    ctx.state.core.options.array_base(),
                    plan,
                    rhs,
                    append,
                );
                ctx.state.core.scopes.set_positional_params(params);
                return Ok(());
            }
            if let Some(alias_kind) = ctx
                .state
                .core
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
            if !env_prefix
                && ctx.state.core.options.dialect == DialectId::Bash
                && ctx.state.core.interner.try_resolve(var) == Some(b"BASH_ALIASES")
            {
                let key = index.assoc_key(ctx, unit)?;
                let key_bytes = key.as_bytes();
                if key_bytes.is_empty()
                    || key_bytes
                        .iter()
                        .any(|b| b"/$`\\\"' \t\n|&;()<>=".contains(b))
                {
                    let msg = format!(
                        "`{}': invalid alias name",
                        String::from_utf8_lossy(key_bytes)
                    );
                    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                    return Ok(());
                }
                let rhs_scalar = rhs.into_scalar();
                let ksym = ctx.state.intern(key_bytes);
                let next_val = if append {
                    let existing = ctx
                        .state
                        .core
                        .aliases
                        .get_normal(ksym)
                        .cloned()
                        .unwrap_or_default();
                    concat_bytes(existing.as_bytes(), rhs_scalar.as_bytes())
                } else {
                    rhs_scalar
                };
                ctx.state.aliases_mut().set_normal(ksym, next_val);
                return Ok(());
            }
            if !env_prefix
                && ctx.state.core.options.dialect == DialectId::Bash
                && ctx.state.core.interner.try_resolve(var) == Some(b"DIRSTACK")
            {
                let key = index.index_text(ctx, unit)?;
                let raw_idx = coerce_scalar_to_arith(ctx, key.as_bytes(), 0)?.to_int();
                let stack_len = ctx.state.session.dir_stack.len();
                let total_len = stack_len + 1;
                let eff_idx = if raw_idx < 0 {
                    total_len as i64 + raw_idx
                } else {
                    raw_idx
                };
                if eff_idx < 0 {
                    let msg = format!(
                        "DIRSTACK[{}]: bad array subscript",
                        String::from_utf8_lossy(key.as_bytes())
                    );
                    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                    return Ok(());
                }
                let idx_usize = eff_idx as usize;
                let rhs_scalar = rhs.into_scalar();
                if idx_usize >= 1 && idx_usize <= stack_len {
                    let pos = stack_len - idx_usize;
                    let next_val = if append {
                        concat_bytes(
                            ctx.state.session.dir_stack[pos].as_bytes(),
                            rhs_scalar.as_bytes(),
                        )
                    } else {
                        rhs_scalar
                    };
                    ctx.state.session.dir_stack[pos] = next_val;
                }
                return Ok(());
            }
            if !env_prefix
                && ctx.state.core.options.dialect == DialectId::Bash
                && ctx.state.core.interner.try_resolve(var) == Some(b"BASH_CMDS")
            {
                let key = index.assoc_key(ctx, unit)?;
                let rhs_scalar = rhs.into_scalar();
                crate::vm::assign::bash_special::assign_bash_cmds_entry(
                    ctx,
                    key.as_bytes(),
                    rhs_scalar.as_bytes(),
                    append,
                );
                return Ok(());
            }
            if ctx.state.core.options.dialect == osh_core::DialectId::Zsh
                && ctx.state.core.interner.try_resolve(var) == Some(b"functions")
            {
                let key = index.assoc_key(ctx, unit)?;
                let rhs_scalar = rhs.into_scalar();
                if !key.is_empty() {
                    define_function_from_body(ctx, key.as_bytes(), rhs_scalar.as_bytes());
                }
                return Ok(());
            }
            if !env_prefix
                && ctx.state.core.options.dialect == osh_core::DialectId::Zsh
                && ctx.state.core.interner.try_resolve(var) == Some(b"options")
            {
                let key = index.assoc_key(ctx, unit)?;
                let rhs_scalar = rhs.into_scalar();
                set_option_entry(ctx.state, ctx.world, key.as_bytes(), rhs_scalar.as_bytes());
                return Ok(());
            }
            if !env_prefix
                && ctx.state.core.options.dialect == DialectId::Zsh
                && ctx
                    .state
                    .session
                    .modules
                    .is_param_feature_enabled(b"mapfile")
                && ctx.state.core.interner.try_resolve(var) == Some(b"mapfile")
            {
                let key = index.assoc_key(ctx, unit)?;
                let rhs_scalar = rhs.into_scalar();
                crate::vm::assign::special_sync::write_mapfile_entry(
                    ctx.world,
                    key.as_bytes(),
                    rhs_scalar.as_bytes(),
                    append,
                )?;
                return Ok(());
            }
        }
        let is_bash = ctx.state.core.options.dialect == DialectId::Bash;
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

    let strip_nuls = ctx.state.core.options.nul_in_scalar() == NulPolicy::StripSilent;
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
            if rhs.is_array() {
                let var_name = resolve_var_name_lossy(ctx, var);
                let source = index.source(ctx.state, unit);
                let src = String::from_utf8_lossy(source.as_bytes());
                return Err(VmError::Runtime(format!(
                    "{var_name}[{src}]: cannot assign list to array member"
                )));
            }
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
                .core
                .scopes
                .try_get(var)?
                .and_then(|s| s.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '))
                .unwrap_or_default();
            let (var_name, rhs_scalar) = (resolve_var_name_lossy(ctx, var), rhs.into_scalar());
            let updated = apply_scalar_subscript_assign(
                ctx,
                &var_name,
                &cur,
                key.as_bytes(),
                &rhs_scalar,
                append,
            )?;
            let c = &mut ctx.state.core;
            let res = c
                .scopes
                .set_var(var, Value::Scalar(updated), scope, &c.options);
            res.map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
            if !env_prefix {
                ctx.state.sync_zle_line_var(var);
            }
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
    if key.is_empty() && ctx.state.core.options.dialect == DialectId::Bash {
        let source = index.source(ctx.state, unit);
        let name = ctx.state.core.interner.resolve_small(var).as_bytes();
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
        let slot = ctx.state.core.scopes.try_get(var)?;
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
            .core
            .scopes
            .mutate_var_in_place(var, scope, ctx.state.core.options.allexport(), |val| {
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
                insert_assoc_entry(Arc::make_mut(map), k, v, append, attr);
                true
            })
            .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
        if outcome == InPlaceOutcome::Mutated {
            return Ok(());
        }
    }
    let k = key_opt.unwrap_or_default();
    let v = val_opt.unwrap_or_default();
    let slot = ctx.state.core.scopes.try_get(var)?;
    let mut map = slot
        .and_then(|s| s.value.as_ref())
        .map_or_else(FxHashMap::default, Value::to_assoc);
    insert_assoc_entry(&mut map, k, v, append, attr);
    ctx.state
        .core
        .scopes
        .set_var(
            var,
            Value::AssocArray(Arc::new(map)),
            scope,
            &ctx.state.core.options,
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

pub(super) fn insert_assoc_entry(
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
    let base = ctx.state.core.options.array_base();
    let mut rhs_opt = Some(rhs);
    if try_in_place {
        let outcome = ctx
            .state
            .core
            .scopes
            .mutate_var_in_place(var, scope, ctx.state.core.options.allexport(), |val| {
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
            if matches!(
                ctx.state.core.interner.try_resolve(var),
                Some(b"path" | b"PATH")
            ) {
                ctx.state.core.path_table.clear();
            }
            return Ok(());
        }
    }
    let mut elems = match ctx
        .state
        .core
        .scopes
        .try_get(var)?
        .and_then(|s| s.value.as_ref())
    {
        Some(Value::DenseArray(old)) => old.clone(),
        _ => Vec::new(),
    };
    if let Some(r) = rhs_opt {
        apply_dense_subscript_plan(&mut elems, base, plan, r, append);
    }
    ctx.state
        .core
        .scopes
        .set_var(
            var,
            Value::DenseArray(elems),
            scope,
            &ctx.state.core.options,
        )
        .map_err(|e| VmError::Runtime(ctx.state.describe_error(&e)))?;
    if matches!(
        ctx.state.core.interner.try_resolve(var),
        Some(b"path" | b"PATH")
    ) {
        ctx.state.core.path_table.clear();
    }
    Ok(())
}
