//! Arithmetic literal parsing, variable/subscript lookup, and target writes.

use std::borrow::Cow;

use osh_core::{SmallBytes, Symbol};
use osh_hir::{ArithExpr, ArithId, AssignScope, HirUnit};
use osh_state::{Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::{ArithVal, eval_arith, eval_math_func};
use crate::error::VmError;
use crate::expand::param::eval_lazy_exists;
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
    let trimmed = trim_ascii_whitespace(raw);
    if trimmed.is_empty() {
        return Ok(ArithVal::Int(0));
    }
    if let Some(num) = parse_zsh_number(trimmed) {
        return Ok(num);
    }
    if let Some(rest) = trimmed.strip_prefix(b"$+") {
        return Ok(ArithVal::Int(i64::from(eval_dollar_plus_text(ctx, rest))));
    }
    if depth < MAX_ARITH_DEREF_DEPTH
        && let Some((fn_name, arg_slice)) = split_math_call(trimmed)
    {
        let mut evaluated_args = Vec::new();
        for arg_raw in split_top_level_commas(arg_slice) {
            let trimmed_arg = trim_ascii_whitespace(arg_raw);
            if !trimmed_arg.is_empty() {
                evaluated_args.push(coerce_scalar_to_arith(ctx, trimmed_arg, depth + 1)?);
            }
        }
        return eval_math_func(fn_name, &evaluated_args);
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
    Ok(ArithVal::Int(0))
}

/// Parses a Zsh/POSIX integer or floating-point literal.
#[must_use]
pub(crate) fn parse_zsh_number(raw: &[u8]) -> Option<ArithVal> {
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
        let radix: u32 = radix_str.parse().ok()?;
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
        let f = text.parse::<f64>().ok()?;
        return f.is_finite().then_some(ArithVal::Float(f));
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
    if let Some(name) = ctx.state.interner.try_resolve(sym)
        && let Some(rest) = name.strip_prefix(b"$+")
    {
        let rest_owned = rest.to_vec();
        return Ok(ArithVal::Int(i64::from(eval_dollar_plus_text(
            ctx,
            &rest_owned,
        ))));
    }

    let mode = ctx.state.policy.scope_mode;
    let slot = ctx.state.scopes.try_get(sym, mode)?.cloned();
    let Some(slot) = slot else {
        if let Some(name) = ctx.state.interner.try_resolve(sym) {
            match name {
                b"OPTIND" => return Ok(ArithVal::Int(1)),
                b"SECONDS" => return Ok(ArithVal::Int(ctx.vm.elapsed_seconds() as i64)),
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
        if ctx.state.policy.nounset {
            let label = ctx
                .state
                .interner
                .try_resolve(sym)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_else(|| format!("symbol#{}", sym.as_u32()));
            return Err(VmError::Runtime(format!("{label}: parameter not set")));
        }
        return Ok(ArithVal::Int(0));
    };

    let Some(val) = slot.value else {
        return Ok(if slot.flags.contains(VarFlags::FLOAT) {
            ArithVal::Float(0.0)
        } else {
            ArithVal::Int(0)
        });
    };

    if slot.flags.contains(VarFlags::FLOAT) {
        return Ok(ArithVal::Float(val.to_float()));
    }
    match val {
        Value::Integer(n) => Ok(ArithVal::Int(n)),
        Value::Float(f) => Ok(ArithVal::Float(f)),
        Value::Scalar(s) => coerce_scalar_to_arith(ctx, s.as_bytes(), depth),
        Value::DenseArray(ref elems) => match elems.first() {
            Some(first) => coerce_scalar_to_arith(ctx, first.as_bytes(), depth),
            None => Ok(ArithVal::Int(0)),
        },
        Value::SparseArray(ref map) => match map.values().next() {
            Some(first) => coerce_scalar_to_arith(ctx, first.as_bytes(), depth),
            None => Ok(ArithVal::Int(0)),
        },
        Value::AssocArray(_) => Ok(ArithVal::Int(0)),
    }
}

pub(super) fn read_subscript_arith<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: ArithId,
) -> Result<ArithVal, VmError> {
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

    let mode = ctx.state.policy.scope_mode;
    let slot = ctx.state.scopes.try_get(var, mode)?.cloned();
    let Some(slot) = slot else {
        return Ok(ArithVal::Int(0));
    };
    let Some(val) = slot.value else {
        return Ok(ArithVal::Int(0));
    };

    let elem = match &val {
        Value::AssocArray(_) => {
            let key = eval_assoc_key(ctx, unit, index)?;
            val.get_assoc(key.as_bytes())
        }
        _ => {
            let idx = eval_arith(ctx, unit, index)?.to_int();
            val.get_indexed(idx, ctx.state.policy.array_base)
        }
    };
    let Some(bytes) = elem else {
        return Ok(if slot.flags.contains(VarFlags::FLOAT) {
            ArithVal::Float(0.0)
        } else {
            ArithVal::Int(0)
        });
    };
    if slot.flags.contains(VarFlags::FLOAT) {
        let v = coerce_scalar_to_arith(ctx, bytes.as_bytes(), 0)?;
        Ok(ArithVal::Float(v.to_float()))
    } else {
        coerce_scalar_to_arith(ctx, bytes.as_bytes(), 0)
    }
}

pub(super) fn write_arith_target<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: Symbol,
    index: Option<ArithId>,
    val: ArithVal,
) -> Result<ArithVal, VmError> {
    let policy = ctx.state.policy.clone();
    let mode = policy.scope_mode;

    if let Some(idx_id) = index {
        let existing = ctx.state.scopes.try_get(target, mode)?.cloned();
        let mut container = existing
            .as_ref()
            .and_then(|s| s.value.clone())
            .unwrap_or_else(|| Value::DenseArray(Vec::new()));
        let coerced = if existing
            .as_ref()
            .is_some_and(|s| s.flags.contains(VarFlags::FLOAT))
        {
            ArithVal::Float(val.to_float())
        } else {
            val
        };
        match &mut container {
            Value::AssocArray(_) => {
                let key = eval_assoc_key(ctx, unit, idx_id)?;
                container.set_assoc(key, coerced.to_small_bytes());
            }
            _ => {
                let idx = eval_arith(ctx, unit, idx_id)?.to_int();
                container.set_indexed(idx, policy.array_base, coerced.to_small_bytes());
            }
        }
        ctx.state
            .scopes
            .set_var(target, container, AssignScope::Default, &policy)?;
        return Ok(coerced);
    }

    let existing_flags = ctx
        .state
        .scopes
        .try_get(target, mode)?
        .map_or(VarFlags::empty(), |s| s.flags);
    let final_val = if existing_flags.contains(VarFlags::FLOAT) {
        ArithVal::Float(val.to_float())
    } else if existing_flags.contains(VarFlags::INTEGER) {
        ArithVal::Int(val.to_int())
    } else {
        val
    };
    ctx.state
        .scopes
        .set_var(target, final_val.to_value(), AssignScope::Default, &policy)?;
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
    if let Some(open) = rest.iter().position(|&b| b == b'[')
        && rest.ends_with(b"]")
    {
        let table = &rest[..open];
        let key = strip_exact_subscript_flag_bytes(&rest[open + 1..rest.len() - 1]);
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

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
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

fn is_valid_ident(bytes: &[u8]) -> bool {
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
