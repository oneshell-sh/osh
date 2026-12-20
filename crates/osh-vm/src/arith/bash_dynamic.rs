//! Bash `(( ... ))` / `$(( ... ))` dynamic word expansion with associative-array subscript
//! preservation and `AV_NOEXPAND` protection.

use osh_core::{SmallBytes, is_valid_ident};
use osh_hir::{ArithExpr, HirUnit, WordId, WordPart};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::arith::bash_dynamic_str::{
    advance_past_ident_bracket, format_sq_part_literal, slice_sq_source_part,
};

use crate::arith::{ArithVal, str_eval};
use crate::error::VmError;
use crate::expand::{append_fragment_scalar, expand_part};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

#[derive(Clone)]
enum FlatPart<'a> {
    Lit(&'a [u8]),
    Other(&'a WordPart),
}

fn flatten_parts<'a>(parts: &'a [WordPart], out: &mut Vec<FlatPart<'a>>) {
    for part in parts {
        match part {
            WordPart::Literal { bytes, .. } => {
                out.push(FlatPart::Lit(bytes.as_bytes()));
            }
            WordPart::DoubleQuoted(inner) => flatten_parts(inner, out),
            other => out.push(FlatPart::Other(other)),
        }
    }
}

pub(super) fn is_assoc_var<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    name: &[u8],
) -> bool {
    let Some(sym) = ctx.state.interner.lookup(name) else {
        return false;
    };
    ctx.state
        .scopes
        .get(sym, ctx.state.policy.scope_mode)
        .is_some_and(|s| {
            matches!(s.value, Some(Value::AssocArray(_)))
                || s.flags.contains(osh_state::VarFlags::ASSOC)
        })
}

/// Expands `word_id` in Bash arithmetic context and returns `(display_text, eval_result)` in a
/// single pass without leaking temporary `bash_arith_keys` placeholders.
pub(super) fn expand_and_eval_bash_arith_word<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<(SmallBytes, Result<ArithVal, VmError>), VmError> {
    let Some((word, _)) = unit.word(word_id) else {
        return Err(VmError::Runtime(format!("invalid word handle {word_id}")));
    };
    let word = word.clone();
    let mut flat = Vec::new();
    flatten_parts(&word.parts, &mut flat);

    let raw_src = unit.written_text(word_id);
    let key_base = ctx.state.scopes.bash_arith_keys.len();
    let res = expand_and_eval_inner_with_display(ctx, unit, &flat, raw_src, key_base);
    ctx.state.scopes.bash_arith_keys.truncate(key_base);
    res
}

/// Evaluates `ArithExpr::Dynamic(word_id)` in Bash dialect, preserving associative-array
/// subscripts with arbitrary characters (`]`, `[`, `'`, `,`, `$(...)`) and guarding indexed
/// subscripts from command-substitution re-execution.
pub(super) fn eval_bash_arith_dynamic<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<ArithVal, VmError> {
    let (_, eval_res) = expand_and_eval_bash_arith_word(ctx, unit, word_id)?;
    eval_res
}

fn expand_and_eval_inner_with_display<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    flat: &[FlatPart<'_>],
    raw_src: &[u8],
    key_base: usize,
) -> Result<(SmallBytes, Result<ArithVal, VmError>), VmError> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    let mut byte_off = 0usize;
    let mut src_pos = 0usize;
    let mut quals = Vec::new();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut expanded_had_bracket = false;

    while idx < flat.len() {
        match flat[idx] {
            FlatPart::Lit(bytes) => {
                if byte_off >= bytes.len() {
                    idx += 1;
                    byte_off = 0;
                    continue;
                }
                let b = bytes[byte_off];
                if !in_sq && b == b'\\' && byte_off + 1 < bytes.len() {
                    out.push(b);
                    out.push(bytes[byte_off + 1]);
                    byte_off += 2;
                    continue;
                }
                if b == b'\'' && !in_dq {
                    in_sq = !in_sq;
                    out.push(b);
                    byte_off += 1;
                    continue;
                }
                if b == b'"' && !in_sq {
                    in_dq = !in_dq;
                    out.push(b);
                    byte_off += 1;
                    continue;
                }
                if in_sq
                    && !in_dq
                    && b == b'['
                    && let Some(ident) = trailing_ident(&out)
                    && is_assoc_var(ctx, ident)
                    && let Some((escaped_sub, next_idx, next_off)) =
                        extract_sq_assoc_display(ctx, unit, flat, idx, byte_off + 1)?
                {
                    out.push(b'[');
                    out.extend_from_slice(&escaped_sub);
                    out.push(b']');
                    idx = next_idx;
                    byte_off = next_off;
                    continue;
                }
                // Check for `ident[` when `ident` was just emitted into `out`.
                if !in_sq
                    && !in_dq
                    && b == b'['
                    && let Some(ident) = trailing_ident(&out)
                    && is_assoc_var(ctx, ident)
                {
                    let is_escaped_bracket =
                        out.len() > ident.len() && out[out.len() - ident.len() - 1] == b'\\';
                    if !is_escaped_bracket {
                        advance_past_ident_bracket(raw_src, &mut src_pos, ident);
                        if let Some((key, next_idx, next_off)) = extract_assoc_subscript(
                            ctx,
                            unit,
                            flat,
                            raw_src,
                            &mut src_pos,
                            idx,
                            byte_off + 1,
                        )? {
                            let key_idx = ctx.state.scopes.bash_arith_keys.len();
                            ctx.state.scopes.bash_arith_keys.push(key);
                            out.extend_from_slice(format!("[__oshk_{key_idx}]").as_bytes());
                            idx = next_idx;
                            byte_off = next_off;
                            continue;
                        }
                    }
                }
                // Check for indexed `ident[...]` containing an expansion with `$(...)` / `` `...` ``.
                if !in_sq
                    && !in_dq
                    && b == b'['
                    && let Some(ident) = trailing_ident(&out)
                    && !is_assoc_var(ctx, ident)
                {
                    advance_past_ident_bracket(raw_src, &mut src_pos, ident);
                    if let Some(extracted) = extract_indexed_subscript(
                        ctx,
                        unit,
                        flat,
                        raw_src,
                        &mut src_pos,
                        idx,
                        byte_off + 1,
                    )? {
                        if extracted.cmdsub {
                            let tok = String::from_utf8_lossy(
                                extracted.bytes.as_bytes().trim_ascii_start(),
                            );
                            return Err(VmError::Arith(format!(
                                "{tok}: arithmetic syntax error: operand expected (error token is \"{tok}\")"
                            )));
                        }
                        if extracted.bracket
                            && let Err(VmError::Arith(msg)) =
                                str_eval::eval_arith_str_strict_preprocessed(
                                    ctx,
                                    extracted.bytes.as_bytes(),
                                    0,
                                )
                        {
                            let escaped = msg.replace('[', "\\[").replace(']', "\\]");
                            return Err(VmError::Arith(escaped));
                        }
                        out.push(b'[');
                        out.extend_from_slice(extracted.bytes.as_bytes());
                        out.push(b']');
                        idx = extracted.next_idx;
                        byte_off = extracted.next_off;
                        continue;
                    }
                }
                out.push(b);
                byte_off += 1;
            }
            FlatPart::Other(part) => {
                if !raw_src.is_empty() {
                    let _ = slice_sq_source_part(part, raw_src, &mut src_pos);
                }
                let before = out.len();
                let frag = expand_part(ctx, unit, part, true, &mut quals)?;
                append_fragment_scalar(&frag, b" ", &mut out);
                if out[before..].contains(&b'[') {
                    expanded_had_bracket = true;
                }
                idx += 1;
                byte_off = 0;
            }
        }
    }

    let display = if ctx.state.scopes.bash_arith_keys.len() > key_base {
        let mut s = String::from_utf8_lossy(&out).into_owned();
        for (offset, key) in ctx.state.scopes.bash_arith_keys[key_base..]
            .iter()
            .enumerate()
        {
            let pat = format!("__oshk_{}", key_base + offset);
            if s.contains(&pat) {
                s = s.replace(&pat, &String::from_utf8_lossy(key.as_bytes()));
            }
        }
        SmallBytes::from(s.into_bytes())
    } else {
        SmallBytes::from(out.as_slice())
    };

    // Check for empty subscript `ident[]` (from `(( a[]=24 ))` vs `(( y[$none] ))`).
    if let Some((empty_ref, is_assign)) = find_empty_subscript_ref(&out) {
        let msg = if is_assign {
            format!("`{empty_ref}': not a valid identifier")
        } else {
            let m = format!("{empty_ref}: bad array subscript");
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, m.as_bytes());
            m
        };
        return Ok((display, Err(VmError::Arith(msg))));
    }
    let eval_res = if expanded_had_bracket {
        str_eval::eval_arith_str_strict(ctx, &out, 0)
    } else {
        str_eval::eval_arith_str_strict_preprocessed(ctx, &out, 0)
    };
    Ok((display, eval_res))
}

fn extract_sq_assoc_display<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    flat: &[FlatPart<'_>],
    start_idx: usize,
    start_off: usize,
) -> Result<Option<(Vec<u8>, usize, usize)>, VmError> {
    let mut buf = Vec::new();
    let mut idx = start_idx;
    let mut off = start_off;
    let mut quals = Vec::new();
    while idx < flat.len() {
        match flat[idx] {
            FlatPart::Lit(bytes) => {
                if off >= bytes.len() {
                    idx += 1;
                    off = 0;
                    continue;
                }
                if bytes[off] == b']' {
                    return Ok(Some((buf, idx, off + 1)));
                }
                buf.push(bytes[off]);
                off += 1;
            }
            FlatPart::Other(part) => {
                let mut part_buf = Vec::new();
                let frag = expand_part(ctx, unit, part, true, &mut quals)?;
                append_fragment_scalar(&frag, b" ", &mut part_buf);
                for ch in part_buf {
                    if matches!(ch, b'"' | b'\\' | b'[' | b']' | b'$' | b'`') {
                        buf.push(b'\\');
                    }
                    buf.push(ch);
                }
                idx += 1;
                off = 0;
            }
        }
    }
    Ok(None)
}

pub(super) fn trailing_ident(buf: &[u8]) -> Option<&[u8]> {
    let mut start = buf.len();
    while start > 0 && (buf[start - 1].is_ascii_alphanumeric() || buf[start - 1] == b'_') {
        start -= 1;
    }
    let cand = &buf[start..];
    is_valid_ident(cand).then_some(cand)
}

fn extract_assoc_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    flat: &[FlatPart<'_>],
    raw_src: &[u8],
    src_pos: &mut usize,
    start_idx: usize,
    start_off: usize,
) -> Result<Option<(SmallBytes, usize, usize)>, VmError> {
    let mut buf = Vec::new();
    let mut idx = start_idx;
    let mut off = start_off;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut quals = Vec::new();
    let mut had_outer_quote = false;
    let mut starts_with_quote = None;

    while idx < flat.len() {
        match flat[idx] {
            FlatPart::Lit(bytes) => {
                if off >= bytes.len() {
                    idx += 1;
                    off = 0;
                    continue;
                }
                let b = bytes[off];
                if starts_with_quote.is_none() && buf.is_empty() && matches!(b, b'\'' | b'"') {
                    starts_with_quote = Some(b);
                }
                if !in_sq && b == b'\\' && off + 1 < bytes.len() {
                    let nb = bytes[off + 1];
                    if matches!(nb, b']' | b'[' | b'\\' | b'$' | b'"' | b'\'') {
                        buf.push(nb);
                    } else {
                        buf.push(b);
                        buf.push(nb);
                    }
                    off += 2;
                    continue;
                }
                if b == b'\'' && !in_dq {
                    in_sq = !in_sq;
                    if !in_sq
                        && starts_with_quote == Some(b'\'')
                        && is_closing_bracket(flat, idx, off + 1)
                    {
                        had_outer_quote = true;
                        off += 1;
                        continue;
                    }
                    buf.push(b);
                    off += 1;
                    continue;
                }
                if b == b'"' && !in_sq {
                    in_dq = !in_dq;
                    if !in_dq
                        && starts_with_quote == Some(b'"')
                        && is_closing_bracket(flat, idx, off + 1)
                    {
                        had_outer_quote = true;
                        off += 1;
                        continue;
                    }
                    buf.push(b);
                    off += 1;
                    continue;
                }
                if b == b']' && !in_sq && !in_dq {
                    if had_outer_quote && !buf.is_empty() {
                        buf.remove(0);
                    }
                    return Ok(Some((SmallBytes::from(buf), idx, off + 1)));
                }
                buf.push(b);
                off += 1;
            }
            FlatPart::Other(part) => {
                if in_sq {
                    buf.extend_from_slice(&format_sq_part_literal(
                        ctx, unit, part, raw_src, src_pos,
                    ));
                } else {
                    if !raw_src.is_empty() {
                        let _ = slice_sq_source_part(part, raw_src, src_pos);
                    }
                    let frag = expand_part(ctx, unit, part, true, &mut quals)?;
                    append_fragment_scalar(&frag, b" ", &mut buf);
                }
                idx += 1;
                off = 0;
            }
        }
    }
    Ok(None)
}

fn is_closing_bracket(flat: &[FlatPart<'_>], idx: usize, off: usize) -> bool {
    let mut i = idx;
    let mut o = off;
    while i < flat.len() {
        match flat[i] {
            FlatPart::Lit(bytes) => {
                if o < bytes.len() {
                    return bytes[o] == b']';
                }
                i += 1;
                o = 0;
            }
            FlatPart::Other(_) => return false,
        }
    }
    false
}

struct IndexedSubExtract {
    bytes: SmallBytes,
    cmdsub: bool,
    bracket: bool,
    next_idx: usize,
    next_off: usize,
}

fn extract_indexed_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    flat: &[FlatPart<'_>],
    raw_src: &[u8],
    src_pos: &mut usize,
    start_idx: usize,
    start_off: usize,
) -> Result<Option<IndexedSubExtract>, VmError> {
    let mut buf = Vec::new();
    let mut idx = start_idx;
    let mut off = start_off;
    let mut depth = 1usize;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut quals = Vec::new();
    let mut cmdsub = false;
    let mut bracket = false;
    let mut stripped_lit_quote = false;

    while idx < flat.len() {
        match flat[idx] {
            FlatPart::Lit(bytes) => {
                if off >= bytes.len() {
                    idx += 1;
                    off = 0;
                    continue;
                }
                let b = bytes[off];
                if !in_sq && b == b'\\' && off + 1 < bytes.len() {
                    buf.push(b);
                    buf.push(bytes[off + 1]);
                    off += 2;
                    continue;
                }
                if b == b'\'' && !in_dq {
                    in_sq = !in_sq;
                    stripped_lit_quote = true;
                    off += 1;
                    continue;
                } else if b == b'"' && !in_sq {
                    in_dq = !in_dq;
                    stripped_lit_quote = true;
                    off += 1;
                    continue;
                } else if !in_sq && !in_dq {
                    if b == b'[' {
                        depth += 1;
                    } else if b == b']' {
                        depth -= 1;
                        if depth == 0 {
                            if buf.is_empty() && stripped_lit_quote {
                                buf.push(b' ');
                            }
                            return Ok(Some(IndexedSubExtract {
                                bytes: SmallBytes::from(buf),
                                cmdsub,
                                bracket,
                                next_idx: idx,
                                next_off: off + 1,
                            }));
                        }
                    }
                }
                buf.push(b);
                off += 1;
            }
            FlatPart::Other(part) => {
                if in_sq {
                    buf.extend_from_slice(&format_sq_part_literal(
                        ctx, unit, part, raw_src, src_pos,
                    ));
                } else {
                    if !raw_src.is_empty() {
                        let _ = slice_sq_source_part(part, raw_src, src_pos);
                    }
                    let mut part_buf = Vec::new();
                    let frag = expand_part(ctx, unit, part, true, &mut quals)?;
                    append_fragment_scalar(&frag, b" ", &mut part_buf);
                    if matches!(part, WordPart::Param(_)) {
                        if part_buf.windows(2).any(|w| w == b"$(") || part_buf.contains(&b'`') {
                            cmdsub = true;
                        }
                        if part_buf.contains(&b'[') || part_buf.contains(&b']') {
                            bracket = true;
                        }
                    }
                    buf.extend_from_slice(&part_buf);
                }
                idx += 1;
                off = 0;
            }
        }
    }
    Ok(None)
}

fn find_empty_subscript_ref(buf: &[u8]) -> Option<(String, bool)> {
    let mut i = 0usize;
    while i + 2 <= buf.len() {
        if buf[i] == b'[' && buf[i + 1] == b']' {
            let mut s = i;
            while s > 0 && (buf[s - 1].is_ascii_alphanumeric() || buf[s - 1] == b'_') {
                s -= 1;
            }
            if is_valid_ident(&buf[s..i]) {
                let mut after = i + 2;
                while after < buf.len() && buf[after].is_ascii_whitespace() {
                    after += 1;
                }
                let is_assign = buf.get(after) == Some(&b'=') && buf.get(after + 1) != Some(&b'=');
                return Some((
                    format!("{}[]", String::from_utf8_lossy(&buf[s..i])),
                    is_assign,
                ));
            }
        }
        i += 1;
    }
    None
}

/// Decodes a `__oshk_<idx>` placeholder back to its original associative-array key if active.
pub(super) fn resolve_placeholder_key<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    expr: &ArithExpr,
) -> Option<SmallBytes> {
    if ctx.state.scopes.bash_arith_keys.is_empty() {
        return None;
    }
    let ArithExpr::Var(sym) = expr else {
        return None;
    };
    let name = ctx.state.interner.try_resolve(*sym)?;
    let idx_bytes = name.strip_prefix(b"__oshk_")?;
    let idx = std::str::from_utf8(idx_bytes).ok()?.parse::<usize>().ok()?;
    ctx.state.scopes.bash_arith_keys.get(idx).cloned()
}

pub(super) use crate::arith::bash_dynamic_str::preprocess_bash_arith_str;
