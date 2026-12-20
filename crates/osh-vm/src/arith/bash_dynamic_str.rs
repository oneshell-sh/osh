//! Preprocessing of already-expanded Bash arithmetic strings for associative-array
//! subscripts, `assoc_expand_once` quote handling, and indexed-array `$var` subscripts.

use osh_core::{SmallBytes, is_valid_ident};
use osh_sys::OsWorld;

use crate::arith::bash_dynamic::{is_assoc_var, trailing_ident};
use crate::arith::str_eval;
use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Preprocesses an already-expanded Bash arithmetic string (e.g. `let` or dynamic scalar arith)
/// to handle associative-array subscripts, `assoc_expand_once` quote preservation, and `$var`
/// expansion inside indexed-array subscripts (`b[$d]`, `a[$key]`).
pub(super) fn preprocess_bash_arith_str<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> Result<Vec<u8>, VmError> {
    let assoc_once = ctx.state.get_bash_shopt("assoc_expand_once") == Some(true);
    let array_once = ctx.state.get_bash_shopt("array_expand_once") == Some(true);
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;

    while i < raw.len() {
        let b = raw[i];
        if !in_sq && b == b'\\' && i + 1 < raw.len() {
            out.push(b);
            out.push(raw[i + 1]);
            i += 2;
            continue;
        }
        if b == b'\'' && !in_dq {
            in_sq = !in_sq;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'"' && !in_sq {
            in_dq = !in_dq;
            out.push(b);
            i += 1;
            continue;
        }
        if !in_sq
            && !in_dq
            && b == b'['
            && let Some(ident) = trailing_ident(&out)
            && !ident.starts_with(b"__oshk_")
        {
            if is_assoc_var(ctx, ident) {
                if let Some((key, next_i)) = extract_str_assoc_sub(raw, i + 1, assoc_once) {
                    let key_idx = ctx.state.scopes.bash_arith_keys.len();
                    ctx.state.scopes.bash_arith_keys.push(key);
                    out.extend_from_slice(format!("[__oshk_{key_idx}]").as_bytes());
                    i = next_i;
                    continue;
                }
            } else if let Some((sub_end, has_nested_close)) = find_matching_bracket(raw, i + 1)
                && has_nested_close
            {
                let sub = &raw[i + 1..sub_end];
                if assoc_once && (sub.contains(&b'"') || sub.contains(&b'\'')) {
                    let tok = String::from_utf8_lossy(sub);
                    return Err(VmError::Arith(format!(
                        "{tok}: arithmetic syntax error: operand expected (error token is \"{tok}\")"
                    )));
                }
                if array_once && (sub.windows(2).any(|w| w == b"$(") || sub.contains(&b'`')) {
                    let tok = String::from_utf8_lossy(sub);
                    return Err(VmError::Arith(format!(
                        "{tok}: arithmetic syntax error: operand expected (error token is \"{tok}\")"
                    )));
                }
                let unquoted = if !assoc_once && (sub.contains(&b'"') || sub.contains(&b'\'')) {
                    let stripped: Vec<u8> = sub
                        .iter()
                        .copied()
                        .filter(|&c| !matches!(c, b'"' | b'\''))
                        .collect();
                    if stripped.is_empty() {
                        vec![b' ']
                    } else {
                        stripped
                    }
                } else {
                    sub.to_vec()
                };
                let expanded = if !array_once && unquoted.contains(&b'$') {
                    let sub_expanded = expand_simple_dollar_vars(ctx, &unquoted);
                    let idx_val =
                        str_eval::eval_arith_str_strict_preprocessed(ctx, &sub_expanded, 0)?
                            .to_int();
                    idx_val.to_string().into_bytes()
                } else {
                    unquoted
                };
                out.push(b'[');
                out.extend_from_slice(&expanded);
                out.push(b']');
                i = sub_end + 1;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }
    Ok(out)
}

fn find_matching_bracket(raw: &[u8], start: usize) -> Option<(usize, bool)> {
    let mut depth = 1usize;
    let mut i = start;
    while i < raw.len() {
        match raw[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, true));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_str_assoc_sub(
    raw: &[u8],
    start: usize,
    assoc_once: bool,
) -> Option<(SmallBytes, usize)> {
    let mut i = start;
    if assoc_once {
        while i < raw.len() {
            if raw[i] == b']' {
                return Some((SmallBytes::from_slice(&raw[start..i]), i + 1));
            }
            i += 1;
        }
        return None;
    }
    let mut depth = 1usize;
    while i < raw.len() {
        match raw[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    let sub = &raw[start..i];
                    let stripped = if sub.len() >= 2
                        && ((sub[0] == b'"' && sub[sub.len() - 1] == b'"')
                            || (sub[0] == b'\'' && sub[sub.len() - 1] == b'\''))
                    {
                        &sub[1..sub.len() - 1]
                    } else {
                        sub
                    };
                    return Some((SmallBytes::from_slice(stripped), i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn expand_simple_dollar_vars<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    raw: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'$' && i + 1 < raw.len() {
            let (name, next_i) = if raw[i + 1] == b'{' {
                if let Some(rel) = raw[i + 2..].iter().position(|&b| b == b'}') {
                    (&raw[i + 2..i + 2 + rel], i + 3 + rel)
                } else {
                    out.push(b'$');
                    i += 1;
                    continue;
                }
            } else {
                let mut end = i + 1;
                while end < raw.len() && (raw[end].is_ascii_alphanumeric() || raw[end] == b'_') {
                    end += 1;
                }
                (&raw[i + 1..end], end)
            };
            if is_valid_ident(name) {
                if let Some(sym) = ctx.state.interner.lookup(name)
                    && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
                    && let Some(val) = &slot.value
                {
                    out.extend_from_slice(val.to_scalar_bytes(b' ').as_bytes());
                }
                i = next_i;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}
