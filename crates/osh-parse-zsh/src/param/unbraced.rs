use osh_core::Span;
use osh_frontend::Diagnostic;
use osh_hir::{ParamExpand, ParamOp, ParamTarget, SpecialParam, WordPart};
use smallvec::SmallVec;

use super::{find_matching_bracket, parse_subscript, parse_unbraced_modifiers};
use crate::word::WordCtx;

pub(crate) fn has_unbraced_zsh_prefixed_param(raw: &[u8], start: usize) -> bool {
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
    match raw.get(i).copied() {
        Some(b) if b.is_ascii_alphabetic() || b == b'_' || b.is_ascii_digit() => true,
        Some(b'*' | b'@') if saw_prefix => true,
        _ => false,
    }
}

pub(crate) fn parse_unbraced_zsh_prefixed_param(
    raw: &[u8],
    start: usize,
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
                split_override = Some(true);
                i += 1;
                if raw.get(i) == Some(&b'=') {
                    i += 1;
                }
            }
            b'~' => {
                glob_override = Some(true);
                i += 1;
                if raw.get(i) == Some(&b'~') {
                    i += 1;
                }
            }
            b'^' => {
                rc_expand_override = Some(true);
                i += 1;
                if raw.get(i) == Some(&b'^') {
                    i += 1;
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
            let name_start = i;
            while i < raw.len() && (raw[i].is_ascii_alphanumeric() || raw[i] == b'_') {
                i += 1;
            }
            (
                ParamTarget::Named(ctx.interner.intern(&raw[name_start..i])),
                i,
            )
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
    let (param, next) = attach_unbraced_subscripts(param, raw, end, span, ctx)?;
    Ok((WordPart::Param(Box::new(param)), next))
}

pub(crate) fn attach_unbraced_subscripts(
    mut param: ParamExpand,
    raw: &[u8],
    mut pos: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(ParamExpand, usize), Diagnostic> {
    while raw.get(pos) == Some(&b'[') {
        let Some(end) = find_matching_bracket(raw, pos) else {
            break;
        };
        let next_sub = parse_subscript(&raw[pos + 1..end], span, ctx)?;
        if param.subscript.is_some() {
            let prev = std::mem::replace(&mut param, empty_param());
            param.target = ParamTarget::Nested(Box::new(prev));
        }
        param.subscript = Some(next_sub);
        pos = end + 1;
    }
    pos = parse_unbraced_modifiers(raw, pos, span, ctx, &mut param.modifiers)?;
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
