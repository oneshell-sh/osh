//! Arithmetic literal parsing, variable/subscript lookup, and target writes.

use osh_core::{DialectId, SmallBytes, Symbol, is_valid_ident};
use std::borrow::Cow;

use osh_hir::{ArithExpr, ArithId, ArithNumberFormat, HirUnit};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::element::SubscriptLoc;
use crate::arith::mathfunc::eval_math_func_with_raw;
use crate::arith::store::NumberStore;
use crate::arith::{ArithVal, eval_arith};
use crate::error::VmError;
use crate::expand::bash_params::resolve_bash_param;
use crate::expand::exists::eval_lazy_exists;
use crate::expand::param::ops::unset_error;
use crate::expand::subscript::{expand_assoc_key_word, strip_exact_subscript_flag_bytes};
use crate::expand::zsh_flags::ParamVal;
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
    if ctx.state.core.options.dialect != DialectId::Zsh {
        return crate::arith::str_eval::eval_sh_value(ctx, raw);
    }
    let trimmed = raw.trim_ascii();
    if trimmed.is_empty() {
        return Ok(ArithVal::Int(0));
    }
    if trimmed == b"?" {
        return Ok(ArithVal::Int(i64::from(ctx.state.core.last_status.0)));
    }
    let allow_inf_nan = !is_posix_sh_arith(ctx.state);
    if let Some(num) = parse_zsh_number_opts(trimmed, allow_inf_nan) {
        return Ok(if ctx.state.core.options.get(osh_core::OptId::ForceFloat) {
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
            if !ctx.state.session.modules.is_loaded(b"zsh/mathfunc") {
                return Err(VmError::Arith("unknown function: rand48".to_owned()));
            }
            return crate::arith::eval_rand48(ctx, arg_slice);
        }
        let mut evaluated_args = Vec::new();
        for arg_raw in split_top_level_commas(arg_slice) {
            let trimmed_arg = arg_raw.trim_ascii();
            if !trimmed_arg.is_empty() {
                evaluated_args.push(coerce_scalar_to_arith(ctx, trimmed_arg, depth + 1)?);
            }
        }
        return eval_math_func_with_raw(fn_name, &evaluated_args, Some(arg_slice));
    }
    if depth < MAX_ARITH_DEREF_DEPTH && is_valid_ident(trimmed) {
        if let Some(sym) = ctx.state.core.interner.lookup(trimmed) {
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
        state.core.options.dialect,
        osh_core::DialectId::Posix | osh_core::DialectId::Bash
    ) || (state.core.options.word_split_default()
        && state.get_zsh_option("shoptionletters") == Some(true)))
        && !state.core.options.get(osh_core::OptId::KshGlob)
}

/// Returns `true` when `sym` is a reserved Zsh `inf`/`nan` floating-point keyword in the active
/// arithmetic dialect.
#[must_use]
pub(super) fn is_zsh_inf_or_nan_ident(state: &osh_state::ShellState, sym: Symbol) -> bool {
    !is_posix_sh_arith(state)
        && state.core.interner.try_resolve(sym).is_some_and(|name| {
            name.eq_ignore_ascii_case(b"inf") || name.eq_ignore_ascii_case(b"nan")
        })
}

/// Parses a Zsh/POSIX integer or floating-point literal.
#[must_use]
pub(crate) fn parse_zsh_number(raw: &[u8]) -> Option<ArithVal> {
    parse_zsh_number_opts(raw, true)
}

fn parse_zsh_number_opts(raw: &[u8], allow_inf_nan: bool) -> Option<ArithVal> {
    let text = std::str::from_utf8(raw.trim_ascii()).ok()?;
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
    if let Some(name) = ctx.state.core.interner.try_resolve(sym) {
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

    let slot = ctx
        .state
        .core
        .scopes
        .try_get(sym)?
        .map(|s| (s.flags, s.value.as_ref().map(scalar_operand)));
    let Some((flags, value)) = slot else {
        if let Some(value) = read_special_param(ctx, sym, depth)? {
            return Ok(value);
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
            && ctx.state.core.interner.try_resolve(sym) == Some(b"SECONDS")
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

/// Reads a parameter that has no variable, if the shell makes its value.
fn read_special_param<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    depth: u8,
) -> Result<Option<ArithVal>, VmError> {
    if ctx.state.core.options.dialect != DialectId::Zsh {
        let name = ctx.state.core.interner.resolve_small(sym).clone();
        return match resolve_bash_param(ctx, name.as_bytes()) {
            ParamVal::Scalar(text) => coerce_scalar_to_arith(ctx, text.as_bytes(), depth).map(Some),
            ParamVal::Array(elements) => elements
                .first()
                .map(|text| coerce_scalar_to_arith(ctx, text.as_bytes(), depth))
                .transpose(),
            _ => Ok(None),
        };
    }
    let Some(name) = ctx.state.core.interner.try_resolve(sym) else {
        return Ok(None);
    };
    if ctx.state.core.options.dialect == DialectId::Bash && ctx.state.is_bash_dynamic_unset(name) {
        return Ok(None);
    }
    Ok(Some(ArithVal::Int(match name {
        b"OPTIND" => 1,
        b"SECONDS" => ctx.state.elapsed_seconds_f64() as i64,
        b"RANDOM" => i64::from(ctx.state.core.rng.next_zsh_random()),
        b"ZSH_SUBSHELL" => i64::from(ctx.state.core.subshell_depth),
        b"UID" => i64::from(ctx.world.uid()),
        b"EUID" => i64::from(ctx.world.euid()),
        b"GID" => i64::from(ctx.world.gid()),
        b"EGID" => i64::from(ctx.world.egid()),
        b"PPID" => i64::from(ctx.world.ppid().0),
        b"LINENO" => i64::from(ctx.state.core.current_lineno),
        b"EPOCHSECONDS" => ctx.world.realtime_now().0,
        b"BASH_MONOSECONDS" if ctx.state.core.options.dialect == DialectId::Bash => {
            ctx.world.monotonic_now().0
        }
        b"EPOCHREALTIME" => {
            let (sec, nsec) = ctx.world.realtime_now();
            return Ok(Some(ArithVal::Float(sec as f64 + f64::from(nsec) / 1e9)));
        }
        _ => return Ok(None),
    })))
}

/// Reports `sym` as unset under `set -u`. Zsh names the element that was read.
pub(super) fn check_nounset(
    state: &ShellState,
    sym: Symbol,
    element: Option<&SubscriptLoc>,
) -> Result<(), VmError> {
    if !state.core.options.nounset() {
        return Ok(());
    }
    let mut label = state
        .core
        .interner
        .try_resolve(sym)
        .map(|name| String::from_utf8_lossy(name).into_owned());
    if state.core.options.dialect == DialectId::Zsh
        && let Some(name) = &mut label
    {
        match element {
            Some(SubscriptLoc::Assoc(key)) => {
                name.push_str(&format!("[{}]", String::from_utf8_lossy(key.as_bytes())));
            }
            Some(SubscriptLoc::Index(i)) => name.push_str(&format!("[{i}]")),
            Some(SubscriptLoc::Range(i, j)) => name.push_str(&format!("[{i},{j}]")),
            None => {}
        }
    }
    Err(unset_error(state, label.as_deref()))
}

/// Reports a variable that was declared without a value, which only Zsh gives one.
pub(super) fn check_declared_only(state: &ShellState, sym: Symbol) -> Result<(), VmError> {
    if state.core.options.dialect == DialectId::Zsh {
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

pub(super) fn read_char_code_var<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> i64 {
    let Some(slot) = ctx.state.core.scopes.get(sym) else {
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
    if !ctx.state.core.options.get(osh_core::OptId::Multibyte) {
        if raw.len() == 1 {
            return Ok(i64::from(raw[0]));
        }
        return Err(VmError::Arith(
            "bad math expression: illegal character".to_owned(),
        ));
    }
    if ctx.state.is_utf8_locale()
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

/// Stores `val` in the variable `target`. `format` is what the expression says about showing it.
pub(super) fn write_arith_target<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    target: Symbol,
    val: ArithVal,
    format: Option<&ArithNumberFormat>,
) -> Result<ArithVal, VmError> {
    if ctx.state.core.options.dialect == osh_core::DialectId::Bash
        && let Some((_, _, None, None, nr_flags)) =
            ctx.state.core.scopes.lookup_nameref_cell(target)
    {
        if nr_flags.contains(osh_state::VarFlags::READONLY) {
            let vname = ctx
                .state
                .core
                .interner
                .try_resolve(target)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            return Err(VmError::Arith(format!("{vname}: readonly variable")));
        }
        let num_bytes = val.to_small_bytes();
        return Err(VmError::Arith(format!(
            "`{}': not a valid identifier",
            String::from_utf8_lossy(num_bytes.as_bytes())
        )));
    }
    let store = NumberStore::plan(ctx.state, target, val, format)?;
    crate::vm::assign::special::maybe_warn_nested_var(ctx.state, ctx.world, target, &store.value);
    store.commit(ctx.state, target, val)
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
    if let Some(key) = crate::arith::bash_dynamic::resolve_placeholder_key(ctx, &expr) {
        return Ok(key);
    }
    if let Some(source) = unit.arith_text(index) {
        return Ok(crate::expand::subscript::maybe_expand_bash_tilde_key(
            ctx,
            unit,
            None,
            Some(source.text.as_bytes()),
            source.text.clone(),
        ));
    }
    match expr {
        ArithExpr::Var(sym) => Ok(ctx
            .state
            .core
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

fn split_math_call(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if !bytes.ends_with(b")") {
        return None;
    }
    let open = bytes.iter().position(|&b| b == b'(')?;
    let name = &bytes[..open].trim_ascii();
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
