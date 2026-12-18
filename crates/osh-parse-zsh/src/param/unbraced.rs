use osh_core::{Interner, SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{
    ArithExpr, ParamExpand, ParamOp, ParamTarget, SpecialParam, Subscript, WordPart, ZshParamFlag,
};
use smallvec::SmallVec;

use super::{find_matching_bracket, parse_subscript, parse_unbraced_modifiers};
use crate::arith::parse_arith_expr;
use crate::word::{WordCtx, parse_word_expr, skip_double_quoted, skip_single_quoted};

pub(crate) fn has_unbraced_zsh_prefixed_param(
    raw: &[u8],
    start: usize,
    is_posix: bool,
    posix_identifiers: bool,
) -> bool {
    let mut i = start;
    let mut saw_prefix = false;
    while let Some(&b) = raw.get(i) {
        match b {
            b'+' => {
                saw_prefix = true;
                i += 1;
            }
            b'=' | b'~' | b'^' => {
                saw_prefix = true;
                i += 1;
                if raw.get(i) == Some(&b) {
                    i += 1;
                }
            }
            b'#' => {
                saw_prefix = true;
                i += 1;
            }
            _ => break,
        }
    }
    if crate::lexer::scan_ident_end(raw, i, posix_identifiers) > i {
        return !is_posix || raw[start] != b'#';
    }
    match raw.get(i).copied() {
        Some(b) if b.is_ascii_digit() => !is_posix || raw[start] != b'#',
        Some(b'*' | b'@') if saw_prefix && !is_posix => true,
        _ => false,
    }
}

pub(crate) fn parse_unbraced_zsh_prefixed_param(
    raw: &[u8],
    start: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(WordPart, usize), Diagnostic> {
    let mut i = start;
    let mut exists_test = false;
    let mut split_override = None;
    let mut glob_override = None;
    let mut rc_expand_override = None;
    let mut prefix_len = false;

    while let Some(&b) = raw.get(i) {
        match b {
            b'+' => {
                exists_test = true;
                i += 1;
            }
            b'=' => {
                i += 1;
                if raw.get(i) == Some(&b'=') {
                    i += 1;
                    split_override = Some(false);
                } else {
                    split_override = Some(true);
                }
            }
            b'~' => {
                i += 1;
                if raw.get(i) == Some(&b'~') {
                    i += 1;
                    glob_override = Some(false);
                } else {
                    glob_override = Some(true);
                }
            }
            b'^' => {
                i += 1;
                if raw.get(i) == Some(&b'^') {
                    i += 1;
                    rc_expand_override = Some(false);
                } else {
                    rc_expand_override = Some(true);
                }
            }
            b'#' => {
                prefix_len = true;
                i += 1;
            }
            _ => break,
        }
    }

    let (target, end) = match raw[i] {
        b'*' => (ParamTarget::Special(SpecialParam::AllStar), i + 1),
        b'@' => (ParamTarget::Special(SpecialParam::AllAt), i + 1),
        b if b.is_ascii_digit() => {
            let num_start = i;
            while i < raw.len() && raw[i].is_ascii_digit() {
                i += 1;
            }
            let n = std::str::from_utf8(&raw[num_start..i])
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if n == 0 {
                (ParamTarget::Special(SpecialParam::Arg0), i)
            } else {
                (ParamTarget::Positional(n), i)
            }
        }
        _ => {
            let end_id = crate::lexer::scan_ident_end(raw, i, ctx.view.options.posix_identifiers);
            let sym = ctx.interner.intern(&raw[i..end_id]);
            (ParamTarget::Named(sym), end_id)
        }
    };

    let param = ParamExpand {
        target,
        subscript: None,
        op: if prefix_len {
            ParamOp::Length
        } else {
            ParamOp::None
        },
        zsh_flags: SmallVec::new(),
        modifiers: SmallVec::new(),
        split_override,
        glob_override,
        rc_expand_override,
        exists_test,
    };
    let (param, next) = attach_unbraced_subscripts(param, raw, end, in_double, span, ctx)?;
    Ok((WordPart::Param(Box::new(param)), next))
}

pub(crate) fn attach_unbraced_subscripts(
    mut param: ParamExpand,
    raw: &[u8],
    mut pos: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(ParamExpand, usize), Diagnostic> {
    while raw.get(pos) == Some(&b'[') {
        let Some(end) = find_matching_bracket(raw, pos) else {
            break;
        };
        let next_sub = parse_subscript(&raw[pos + 1..end], in_double, span, ctx)?;
        if param.subscript.is_some() {
            let prev = std::mem::replace(&mut param, empty_param());
            param.target = ParamTarget::Nested(Box::new(prev));
        }
        param.subscript = Some(next_sub);
        param
            .zsh_flags
            .push(ZshParamFlag::Raw(SmallBytes::from_slice(b":unbraced")));
        pos = end + 1;
    }
    pos = parse_unbraced_modifiers(raw, pos, in_double, span, ctx, &mut param)?;
    Ok((param, pos))
}

fn empty_param() -> ParamExpand {
    ParamExpand {
        target: ParamTarget::Special(SpecialParam::Status),
        subscript: None,
        op: ParamOp::None,
        zsh_flags: SmallVec::new(),
        modifiers: SmallVec::new(),
        split_override: None,
        glob_override: None,
        rc_expand_override: None,
        exists_test: false,
    }
}

pub(crate) fn bad_subst_param(msg: SmallBytes, interner: &mut Interner) -> ParamExpand {
    ParamExpand {
        target: ParamTarget::Named(interner.intern(b"")),
        subscript: None,
        op: ParamOp::BadSubst(msg),
        zsh_flags: SmallVec::new(),
        modifiers: SmallVec::new(),
        split_override: None,
        glob_override: None,
        rc_expand_override: None,
        exists_test: false,
    }
}

pub(crate) enum ColonSlice {
    NotSlice,
    Slice(Subscript),
    BadSubst(SmallBytes),
}

pub(crate) fn try_parse_colon_slice(
    rest: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ColonSlice, Diagnostic> {
    if rest.starts_with(b"::=") {
        return Ok(ColonSlice::NotSlice);
    }
    let Some(after) = rest.strip_prefix(b":") else {
        return Ok(ColonSlice::NotSlice);
    };
    let Some(&first) = after.first() else {
        return Ok(ColonSlice::NotSlice);
    };
    if !(first.is_ascii_digit() || matches!(first, b' ' | b'\t' | b'$' | b'(' | b':')) {
        return Ok(ColonSlice::NotSlice);
    }
    let (off_raw, len_raw) = split_top_level_colon(after);
    let start_res = if off_raw.iter().all(u8::is_ascii_whitespace) {
        Ok(ctx.unit.alloc_arith(ArithExpr::Int(0), span))
    } else {
        parse_arith_expr(off_raw, span, ctx)
    };
    if let Ok(start) = start_res {
        if let Some(len_bytes) = len_raw {
            if len_bytes.is_empty() {
                return Ok(ColonSlice::BadSubst(SmallBytes::from_slice(
                    b"unrecognized modifier",
                )));
            }
            if len_bytes.iter().all(u8::is_ascii_whitespace) {
                let zero = ctx.unit.alloc_arith(ArithExpr::Int(0), span);
                return Ok(ColonSlice::Slice(Subscript::Slice {
                    start,
                    end: Some(zero),
                    raw_key: None,
                }));
            }
            if let Ok(end) = parse_arith_expr(len_bytes, span, ctx) {
                return Ok(ColonSlice::Slice(Subscript::Slice {
                    start,
                    end: Some(end),
                    raw_key: None,
                }));
            }
            let ch = len_bytes[0] as char;
            return Ok(ColonSlice::BadSubst(SmallBytes::from(format!(
                "unrecognized modifier `{ch}'"
            ))));
        }
        return Ok(ColonSlice::Slice(Subscript::Slice {
            start,
            end: None,
            raw_key: None,
        }));
    }
    let word = parse_word_expr(after, span, ctx)?;
    let wid = ctx.unit.alloc_word(word, span);
    Ok(ColonSlice::Slice(Subscript::Key(wid)))
}

fn split_top_level_colon(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(bytes, i).unwrap_or(bytes.len()),
            b'"' => i = skip_double_quoted(bytes, i).unwrap_or(bytes.len()),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 => return (&bytes[..i], Some(&bytes[i + 1..])),
            _ => i += 1,
        }
    }
    (bytes, None)
}
