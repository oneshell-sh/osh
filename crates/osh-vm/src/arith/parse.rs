//! Arithmetic literal parsing, variable/subscript lookup, and target writes.

use std::borrow::Cow;

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{ArithExpr, ArithId, AssignScope, HirUnit};
use osh_state::{InPlaceOutcome, ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::mathfunc::eval_math_func_with_raw;
use crate::arith::{ArithVal, eval_arith};
use crate::error::VmError;
use crate::expand::exists::eval_lazy_exists;
use crate::expand::param::ops::unset_error;
use crate::expand::subscript::{expand_assoc_key_word, strip_exact_subscript_flag_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Maximum recursive scalar-name dereference depth inside arithmetic context.
const MAX_ARITH_DEREF_DEPTH: u8 = 16;

/// Coerces raw scalar bytes into an [`ArithVal`], honoring Zsh float/integer syntax and
/// variable name indirection.
pub(crate) fn coerce_scalar_to_arith<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    depth: u8,
) -> Result<ArithVal, VmError> {
    if ctx.state.policy.dialect != DialectId::Zsh {
        return crate::arith::str_eval::eval_sh_value(ctx, raw);
    }
    let trimmed = trim_ascii_whitespace(raw);
    if trimmed.is_empty() {
        return Ok(ArithVal::Int(0));
    }
    if trimmed == b"?" {
        return Ok(ArithVal::Int(i64::from(ctx.state.last_status.0)));
    }
    let allow_inf_nan = !is_posix_sh_arith(ctx.state);
    if let Some(num) = parse_zsh_number_opts(trimmed, allow_inf_nan) {
        return Ok(if ctx.state.hot_opt(osh_state::HotOptions::FORCE_FLOAT) {
            ArithVal::Float(num.to_float())
        } else {
            num
        });
    }
    if let Some(rest) = trimmed.strip_prefix(b"$+") {
        return Ok(ArithVal::Int(i64::from(eval_dollar_plus_text(ctx, rest))));
    }
    if depth < MAX_ARITH_DEREF_DEPTH
        && let Some((fn_name, arg_slice)) = split_math_call(trimmed)
    {
        if fn_name == b"rand48" {
            if !ctx.state.modules.is_loaded(b"zsh/mathfunc") {
                return Err(VmError::Arith("unknown function: rand48".to_owned()));
            }
            return crate::arith::eval_rand48(ctx, arg_slice);
        }
        let mut evaluated_args = Vec::new();
        for arg_raw in split_top_level_commas(arg_slice) {
            let trimmed_arg = trim_ascii_whitespace(arg_raw);
            if !trimmed_arg.is_empty() {
                evaluated_args.push(coerce_scalar_to_arith(ctx, trimmed_arg, depth + 1)?);
            }
        }
        return eval_math_func_with_raw(fn_name, &evaluated_args, Some(arg_slice));
    }
    if depth < MAX_ARITH_DEREF_DEPTH && is_valid_ident(trimmed) {
        if let Some(sym) = ctx.state.interner.lookup(trimmed) {
            return read_var_arith(ctx, sym, depth + 1);
        }
        return Ok(ArithVal::Int(0));
    }
    if depth < MAX_ARITH_DEREF_DEPTH
        && let Some(val) = crate::arith::str_eval::eval_arith_str(ctx, trimmed, depth + 1)?
    {
        return Ok(val);
    }
    if trimmed.contains(&b')') {
        return Err(VmError::Arith(
            "bad math expression: unexpected ')'".to_owned(),
        ));
    }
    if trimmed.contains(&b'(') {
        return Err(VmError::Arith(format!(
            "bad math expression: {}",
            String::from_utf8_lossy(trimmed)
        )));
    }
    if depth < MAX_ARITH_DEREF_DEPTH {
        return crate::arith::str_eval::eval_arith_str_strict(ctx, trimmed, depth + 1);
    }
    Ok(ArithVal::Int(0))
}

/// Returns `true` when running in POSIX `sh` or Bash arithmetic mode (where `inf`/`nan` are
/// ordinary variable identifiers rather than floating-point literals).
#[must_use]
pub(super) fn is_posix_sh_arith(state: &osh_state::ShellState) -> bool {
    (matches!(
        state.policy.dialect,
        osh_core::DialectId::Posix | osh_core::DialectId::Bash
    ) || (state.policy.word_split_default
        && state.get_zsh_option("shoptionletters") == Some(true)))
        && !state.syntax.ksh_glob
}

/// Returns `true` when `sym` is a reserved Zsh `inf`/`nan` floating-point keyword in the active
/// arithmetic dialect.
#[must_use]
pub(super) fn is_zsh_inf_or_nan_ident(state: &osh_state::ShellState, sym: Symbol) -> bool {
    !is_posix_sh_arith(state)
        && state.interner.try_resolve(sym).is_some_and(|name| {
            name.eq_ignore_ascii_case(b"inf") || name.eq_ignore_ascii_case(b"nan")
        })
}

/// Parses a Zsh/POSIX integer or floating-point literal.
#[must_use]
pub(crate) fn parse_zsh_number(raw: &[u8]) -> Option<ArithVal> {
    parse_zsh_number_opts(raw, true)
}

fn parse_zsh_number_opts(raw: &[u8], allow_inf_nan: bool) -> Option<ArithVal> {
    let text = std::str::from_utf8(trim_ascii_whitespace(raw)).ok()?;
    if text.is_empty() {
        return None;
    }
    let (neg, rest) = if let Some(r) = text.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = text.strip_prefix('+') {
        (false, r)
    } else {
        (false, text)
    };
    if rest.is_empty() {
        return None;
    }
    if allow_inf_nan {
        if rest.eq_ignore_ascii_case("inf") {
            return Some(ArithVal::Float(if neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }));
        }
        if rest.eq_ignore_ascii_case("nan") {
            return Some(ArithVal::Float(f64::NAN));
        }
    }

    if let Some(bin) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
        let clean = strip_underscores(bin);
        let mag = u64::from_str_radix(&clean, 2).ok()?;
        let val = if neg {
            (mag as i64).wrapping_neg()
        } else {
            mag as i64
        };
        return Some(ArithVal::Int(val));
    }
    if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        let clean = strip_underscores(hex);
        let mag = u64::from_str_radix(&clean, 16).ok()?;
        let val = if neg {
            (mag as i64).wrapping_neg()
        } else {
            mag as i64
        };
        return Some(ArithVal::Int(val));
    }
    if let Some((radix_str, digits)) = rest.split_once('#') {
        let radix: u32 = strip_underscores(radix_str).parse().ok()?;
        if !(2..=36).contains(&radix) || digits.is_empty() {
            return None;
        }
        let clean = strip_underscores(digits);
        let mag = u64::from_str_radix(&clean, radix).ok()?;
        let val = if neg {
            (mag as i64).wrapping_neg()
        } else {
            mag as i64
        };
        return Some(ArithVal::Int(val));
    }

    if rest.contains('.') || rest.contains('e') || rest.contains('E') {
        let clean = strip_underscores(text);
        let f = clean.parse::<f64>().ok()?;
        return Some(ArithVal::Float(f));
    }

    let clean = strip_underscores(rest);
    let mag = clean.parse::<u64>().ok()?;
    let val = if neg {
        (mag as i64).wrapping_neg()
    } else {
        mag as i64
    };
    Some(ArithVal::Int(val))
}

pub(super) fn read_var_arith<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    depth: u8,
) -> Result<ArithVal, VmError> {
    if let Some(name) = ctx.state.interner.try_resolve(sym) {
        if !is_posix_sh_arith(ctx.state) {
            if name.eq_ignore_ascii_case(b"inf") {
                return Ok(ArithVal::Float(f64::INFINITY));
            }
            if name.eq_ignore_ascii_case(b"nan") {
                return Ok(ArithVal::Float(f64::NAN));
            }
        }
        if let Some(rest) = name.strip_prefix(b"$+") {
            let rest_owned = rest.to_vec();
            return Ok(ArithVal::Int(i64::from(eval_dollar_plus_text(
                ctx,
                &rest_owned,
            ))));
        }
    }

    let mode = ctx.state.policy.scope_mode;
    let slot = ctx
        .state
        .scopes
        .try_get(sym, mode)?
        .map(|s| (s.flags, s.value.as_ref().map(scalar_operand)));
    let Some((flags, value)) = slot else {
        if let Some(name) = ctx.state.interner.try_resolve(sym) {
            match name {
                b"OPTIND" => return Ok(ArithVal::Int(1)),
                b"SECONDS" => return Ok(ArithVal::Int(ctx.state.elapsed_seconds_f64() as i64)),
                b"RANDOM" => return Ok(ArithVal::Int(i64::from(ctx.vm.next_random()))),
                b"ZSH_SUBSHELL" => return Ok(ArithVal::Int(i64::from(ctx.state.subshell_depth))),
                b"UID" => return Ok(ArithVal::Int(i64::from(ctx.world.uid()))),
                b"EUID" => return Ok(ArithVal::Int(i64::from(ctx.world.euid()))),
                b"GID" => return Ok(ArithVal::Int(i64::from(ctx.world.gid()))),
                b"EGID" => return Ok(ArithVal::Int(i64::from(ctx.world.egid()))),
                b"PPID" => return Ok(ArithVal::Int(i64::from(ctx.world.ppid().0))),
                b"LINENO" => return Ok(ArithVal::Int(i64::from(ctx.state.current_lineno))),
                b"EPOCHSECONDS" => {
                    let (sec, _) = ctx.world.realtime_now();
                    return Ok(ArithVal::Int(sec));
                }
                b"EPOCHREALTIME" => {
                    let (sec, nsec) = ctx.world.realtime_now();
                    return Ok(ArithVal::Float(sec as f64 + f64::from(nsec) / 1e9));
                }
                _ => {}
            }
        }
        check_nounset(ctx.state, sym, None)?;
        return Ok(ArithVal::Int(0));
    };

    let Some(val) = value else {
        check_declared_only(ctx.state, sym)?;
        return Ok(if flags.contains(VarFlags::FLOAT) {
            ArithVal::Float(0.0)
        } else {
            ArithVal::Int(0)
        });
    };

    if flags.contains(VarFlags::FLOAT) {
        let base = val.to_float();
        if !flags.intersects(VarFlags::LOCAL | VarFlags::HIDE_SPECIAL)
            && ctx.state.interner.try_resolve(sym) == Some(b"SECONDS")
        {
            return Ok(ArithVal::Float(base + ctx.state.elapsed_seconds_f64()));
        }
        return Ok(ArithVal::Float(base));
    }
    match val {
        Value::Integer(n) => Ok(ArithVal::Int(n)),
        Value::Float(f) => Ok(ArithVal::Float(f)),
        Value::Scalar(s) => coerce_scalar_to_arith(ctx, s.as_bytes(), depth),
        Value::DenseArray(_) | Value::SparseArray(_) | Value::AssocArray(_) => Ok(ArithVal::Int(0)),
    }
}

/// Reports `sym` as unset under `set -u`. Zsh names the element that was read.
#[inline]
fn check_nounset(
    state: &ShellState,
    sym: Symbol,
    element: Option<&SubscriptLoc>,
) -> Result<(), VmError> {
    if !state.policy.nounset {
        return Ok(());
    }
    let mut label = state
        .interner
        .try_resolve(sym)
        .map(|name| String::from_utf8_lossy(name).into_owned());
    if state.policy.dialect == DialectId::Zsh
        && let Some(name) = &mut label
    {
        match element {
            Some(SubscriptLoc::Assoc(key)) => {
                name.push_str(&format!("[{}]", String::from_utf8_lossy(key.as_bytes())));
            }
            Some(SubscriptLoc::Index(i)) => name.push_str(&format!("[{i}]")),
            None => {}
        }
    }
    Err(match unset_error(state, label.as_deref()) {
        VmError::Runtime(msg) => VmError::Arith(msg),
        other => other,
    })
}

/// Reports a variable that was declared without a value, which only Zsh gives one.
fn check_declared_only(state: &ShellState, sym: Symbol) -> Result<(), VmError> {
    if state.policy.dialect == DialectId::Zsh {
        return Ok(());
    }
    check_nounset(state, sym, None)
}

/// The part of `val` a bare arithmetic operand reads, without copying a whole array.
fn scalar_operand(val: &Value) -> Value {
    let first = match val {
        Value::DenseArray(elems) => elems.first(),
        Value::SparseArray(map) => map.get(&0),
        Value::AssocArray(map) => map.get(b"0".as_slice()),
        scalar => return scalar.clone(),
    };
    first.map_or(Value::Integer(0), |b| Value::Scalar(b.clone()))
}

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
    let elem = match loc {
        SubscriptLoc::Assoc(k) => val.get_assoc(k.as_bytes()),
        SubscriptLoc::Index(i) => val.get_indexed(*i, policy.array_base),
    };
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

pub(super) fn write_arith_target_at_loc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    target: Symbol,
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
        SubscriptLoc::Index(idx) => container.set_indexed(idx, base, text)?,
    }
    ctx.state
        .scopes
        .set_var(target, container, AssignScope::Default, &ctx.state.policy)?;
    Ok(coerced)
}

pub(super) fn read_char_code_var<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> i64 {
    let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode) else {
        return 0;
    };
    let Some(ref val) = slot.value else {
        return 0;
    };
    let scalar = val.to_scalar_bytes(b' ');
    let bytes = scalar.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    if crate::expand::locale::active_str_indexing(ctx).is_utf8()
        && let Some(ch) = crate::expand::locale::decode_first_utf8_char(bytes)
    {
        return i64::from(ch as u32);
    }
    i64::from(bytes[0])
}

pub(super) fn eval_char_literal<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    raw: &[u8],
    next_byte: Option<u8>,
) -> Result<i64, VmError> {
    if !ctx.state.hot_opt(osh_state::HotOptions::MULTIBYTE) {
        if raw.len() == 1 {
            return Ok(i64::from(raw[0]));
        }
        return Err(VmError::Arith(
            "bad math expression: illegal character".to_owned(),
        ));
    }
    if crate::expand::locale::is_utf8_locale_state(ctx.state)
        && let Some(ch) = crate::expand::locale::decode_first_utf8_char(raw)
    {
        return Ok(i64::from(ch as u32));
    }
    match next_byte {
        Some(b) => Ok(i64::from(b)),
        None => Err(VmError::Arith(
            "bad math expression: bad character after ##".to_owned(),
        )),
    }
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

pub(super) fn write_arith_target<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: Symbol,
    index: Option<ArithId>,
    val: ArithVal,
) -> Result<ArithVal, VmError> {
    if let Some(idx_id) = index {
        let loc = eval_subscript_loc(ctx, unit, target, idx_id)?;
        let kind = match loc {
            SubscriptLoc::Assoc(_) => "association",
            SubscriptLoc::Index(_) => "array",
        };
        crate::vm::assign::special::maybe_warn_nested_var_kind(ctx.state, ctx.world, target, kind);
        return write_arith_target_at_loc(ctx, target, loc, val);
    }

    let policy = ctx.state.policy.clone();
    let mode = policy.scope_mode;
    let existing = ctx.state.scopes.try_get(target, mode)?;
    let existing_flags = existing.map_or(VarFlags::empty(), |s| s.flags);
    let existing_is_scalar = existing.is_some_and(|s| {
        !s.flags.intersects(VarFlags::INTEGER | VarFlags::FLOAT)
            && matches!(s.value, Some(Value::Scalar(_)))
    });
    let final_val = if existing_flags.contains(VarFlags::FLOAT) {
        ArithVal::Float(val.to_float())
    } else if existing_flags.contains(VarFlags::INTEGER) {
        ArithVal::Int(val.to_int())
    } else {
        val
    };
    let store_val = if existing_is_scalar
        || (existing_flags.is_empty()
            && ctx.state.hot_opt(osh_state::HotOptions::POSIX_IDENTIFIERS))
    {
        Value::Scalar(final_val.to_small_bytes())
    } else {
        final_val.to_value()
    };
    crate::vm::assign::special::maybe_warn_nested_var(ctx.state, ctx.world, target, &store_val);
    ctx.state
        .scopes
        .set_var(target, store_val, AssignScope::Default, &policy)?;
    Ok(final_val)
}

pub(crate) fn eval_assoc_key<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    index: ArithId,
) -> Result<SmallBytes, VmError> {
    let expr = unit
        .arith(index)
        .ok_or_else(|| VmError::Runtime(format!("invalid arith handle {index}")))?
        .0
        .clone();
    if let Some(source) = unit.arith_text(index) {
        return Ok(source.text.clone());
    }
    match expr {
        ArithExpr::Var(sym) => Ok(ctx
            .state
            .interner
            .try_resolve(sym)
            .map(SmallBytes::from_slice)
            .unwrap_or_default()),
        ArithExpr::Word(word_id) => expand_assoc_key_word(ctx, unit, word_id),
        _ => {
            let raw = eval_arith(ctx, unit, index)?.to_small_bytes();
            let stripped = strip_exact_subscript_flag_bytes(raw.as_bytes());
            Ok(if stripped.len() == raw.len() {
                raw
            } else {
                SmallBytes::from_slice(stripped)
            })
        }
    }
}

fn eval_dollar_plus_text<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    rest: &[u8],
) -> bool {
    if let Some((table, key)) = osh_core::split_subscript(rest) {
        let key = strip_exact_subscript_flag_bytes(key);
        return eval_lazy_exists(ctx, table, Some(key));
    }
    eval_lazy_exists(ctx, rest, None)
}

fn strip_underscores(s: &str) -> Cow<'_, str> {
    if s.contains('_') {
        Cow::Owned(s.bytes().filter(|&b| b != b'_').map(char::from).collect())
    } else {
        Cow::Borrowed(s)
    }
}

pub(super) fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last.is_ascii_whitespace() {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

pub(crate) fn is_valid_ident(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn split_math_call(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if !bytes.ends_with(b")") {
        return None;
    }
    let open = bytes.iter().position(|&b| b == b'(')?;
    let name = trim_ascii_whitespace(&bytes[..open]);
    if !is_valid_ident(name) {
        return None;
    }
    // Verify the opening '(' matches the final ')'.
    let mut depth = 0usize;
    for (idx, &b) in bytes[open..].iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if open + idx + 1 == bytes.len() {
                        return Some((name, &bytes[open + 1..bytes.len() - 1]));
                    }
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(bytes: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&bytes[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&bytes[start..]);
    parts
}
