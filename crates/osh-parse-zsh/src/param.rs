mod flags;
mod unbraced;

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{
    CaseMode, ParamExpand, ParamOp, ParamTarget, ReplaceMode, SpecialParam, Subscript, TrimSide,
    WordId, ZshModifier, ZshParamFlag,
};
use smallvec::SmallVec;

pub(crate) use flags::{
    find_matching_bracket, parse_subscript, parse_subscript_word, parse_unbraced_modifiers,
};
pub(crate) use unbraced::{
    ColonSlice, attach_unbraced_subscripts, bad_subst_param, has_unbraced_zsh_prefixed_param,
    parse_unbraced_zsh_prefixed_param, try_parse_colon_slice,
};

use crate::word::{
    WordCtx, find_arith_end, find_bracket_arith_end, find_matching_param_brace,
    find_matching_paren, find_matching_paren_shell, parse_dquoted_param_subword, parse_word_expr,
    parse_word_pattern, skip_ansi_c_quoted, skip_backtick, skip_double_quoted, skip_single_quoted,
};
use flags::{find_zsh_flag_end, is_history_modifier_start, parse_modifiers, parse_zsh_flags};

/// Parses the body inside `${ ... }` (without the outer `${` and `}`) into [`ParamExpand`].
///
/// # Errors
///
/// Returns [`Diagnostic`] if the parameter expansion syntax is invalid.
pub(crate) fn parse_braced_param(
    body: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamExpand, Diagnostic> {
    parse_braced_param_with_quote(body, false, span, ctx)
}

pub(crate) fn parse_braced_param_with_quote(
    body: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamExpand, Diagnostic> {
    if body.is_empty() {
        return Ok(bad_subst_param(
            SmallBytes::from_slice(b"bad substitution"),
            ctx.interner,
        ));
    }

    let mut pos = 0usize;
    let mut zsh_flags: SmallVec<[ZshParamFlag; 2]> = SmallVec::new();
    while pos < body.len() && body[pos] == b'(' {
        let end = find_zsh_flag_end(body, pos)
            .or_else(|| find_matching_paren(body, pos))
            .ok_or_else(|| {
                Diagnostic::new(span, "unterminated Zsh parameter flags '(...)' in '${...}'")
            })?;
        if let Err(msg) = parse_zsh_flags(&body[pos + 1..end], body, pos + 1, &mut zsh_flags) {
            return Ok(bad_subst_param(msg, ctx.interner));
        }
        pos = end + 1;
    }

    let mut exists_test = false;
    let mut split_override = None;
    let mut glob_override = None;
    let mut rc_expand_override = None;
    let mut prefix_len = false;
    let mut prefix_bang = false;

    while pos < body.len() {
        match body[pos] {
            b'+' if pos + 1 < body.len() => {
                exists_test = true;
                pos += 1;
            }
            b'=' if pos + 1 < body.len() => {
                pos += 1;
                if body.get(pos) == Some(&b'=') {
                    pos += 1;
                    split_override = Some(false);
                } else {
                    split_override = Some(true);
                }
            }
            b'~' if pos + 1 < body.len() => {
                pos += 1;
                if body.get(pos) == Some(&b'~') {
                    pos += 1;
                    glob_override = Some(false);
                } else {
                    glob_override = Some(true);
                }
            }
            b'^' if pos + 1 < body.len() => {
                pos += 1;
                if body.get(pos) == Some(&b'^') {
                    pos += 1;
                    rc_expand_override = Some(false);
                } else {
                    rc_expand_override = Some(true);
                }
            }
            b'#' if pos + 1 < body.len()
                && is_len_param_start(body[pos + 1])
                && !(body[pos + 1] == b'#' && pos + 2 < body.len()) =>
            {
                prefix_len = true;
                pos += 1;
            }
            b'!' if pos + 1 < body.len() && is_param_start(body[pos + 1]) => {
                prefix_bang = true;
                pos += 1;
            }
            _ => break,
        }
    }

    let (mut target, mut embedded_value) =
        parse_param_target(body, &mut pos, !zsh_flags.is_empty(), in_double, span, ctx)?;

    let mut subscript = None;
    while pos < body.len() && body[pos] == b'[' {
        let end = find_matching_bracket(body, pos).ok_or_else(|| {
            Diagnostic::new(
                span,
                "unterminated subscript '[...]' in parameter expansion",
            )
        })?;
        let next_sub = parse_subscript(&body[pos + 1..end], in_double, span, ctx)?;
        if let Some(prev_sub) = subscript.take() {
            let inner = ParamExpand {
                target,
                subscript: Some(prev_sub),
                op: ParamOp::None,
                zsh_flags: SmallVec::new(),
                modifiers: SmallVec::new(),
                split_override: None,
                glob_override: None,
                rc_expand_override: None,
                exists_test: false,
            };
            target = ParamTarget::Nested(Box::new(inner));
        }
        subscript = Some(next_sub);
        pos = end + 1;
    }

    let mut modifiers: SmallVec<[ZshModifier; 2]> = SmallVec::new();
    let mut op = if prefix_len {
        ParamOp::Length
    } else if prefix_bang {
        match subscript {
            Some(Subscript::At) => ParamOp::Keys { splice: false },
            Some(Subscript::Star) => ParamOp::Keys { splice: true },
            _ => ParamOp::Indirect,
        }
    } else {
        ParamOp::None
    };

    if pos < body.len() {
        let rest = &body[pos..];
        if prefix_len {
            if rest.starts_with(b":#") {
                zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from("#")));
                op = parse_param_op(rest, in_double, span, ctx, &mut zsh_flags)?;
            }
        } else if is_history_modifier_start(rest) {
            if let Err(diag) = parse_modifiers(rest, span, ctx, &mut modifiers) {
                op = ParamOp::BadSubst(SmallBytes::from(diag.message));
            }
        } else {
            match try_parse_colon_slice(rest, span, ctx)? {
                ColonSlice::Slice(slice_sub) => {
                    if let Some(prev_sub) = subscript.take() {
                        let inner = ParamExpand {
                            target,
                            subscript: Some(prev_sub),
                            op: ParamOp::None,
                            zsh_flags: SmallVec::new(),
                            modifiers: SmallVec::new(),
                            split_override: None,
                            glob_override: None,
                            rc_expand_override: None,
                            exists_test: false,
                        };
                        target = ParamTarget::Nested(Box::new(inner));
                    }
                    subscript = Some(slice_sub);
                    zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":slice")));
                }
                ColonSlice::BadSubst(msg) => {
                    op = ParamOp::BadSubst(msg);
                }
                ColonSlice::NotSlice => {
                    op = parse_param_op(rest, in_double, span, ctx, &mut zsh_flags)?;
                }
            }
        }
    }

    let (final_target, final_op) = if let Some(word_id) = embedded_value.take() {
        if matches!(op, ParamOp::None) {
            (
                target,
                ParamOp::Default {
                    colon_null: true,
                    word: word_id,
                },
            )
        } else {
            let inner = ParamExpand {
                target,
                subscript: None,
                op: ParamOp::Default {
                    colon_null: true,
                    word: word_id,
                },
                zsh_flags: SmallVec::new(),
                modifiers: SmallVec::new(),
                split_override: None,
                glob_override: None,
                rc_expand_override: None,
                exists_test: false,
            };
            (ParamTarget::Nested(Box::new(inner)), op)
        }
    } else {
        (target, op)
    };

    Ok(ParamExpand {
        target: final_target,
        subscript,
        op: final_op,
        zsh_flags,
        modifiers,
        split_override,
        glob_override,
        rc_expand_override,
        exists_test,
    })
}

fn parse_param_target(
    body: &[u8],
    pos: &mut usize,
    has_flags: bool,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(ParamTarget, Option<WordId>), Diagnostic> {
    if *pos >= body.len() {
        if has_flags {
            let empty = ctx.interner.intern(b"");
            return Ok((ParamTarget::Named(empty), None));
        }
        return Err(Diagnostic::new(
            span,
            "missing parameter name in '${...}' expansion",
        ));
    }
    let rest = &body[*pos..];
    if rest.starts_with(b"${") {
        let end = find_matching_param_brace(body, *pos + 1, in_double).ok_or_else(|| {
            Diagnostic::new(span, "unterminated nested '${...}' parameter expansion")
        })?;
        let inner = parse_braced_param_with_quote(&body[*pos + 2..end], in_double, span, ctx)?;
        *pos = end + 1;
        return Ok((ParamTarget::Nested(Box::new(inner)), None));
    }
    if rest.starts_with(b"$[") {
        let end = find_bracket_arith_end(body, *pos + 2)
            .ok_or_else(|| Diagnostic::new(span, "unterminated '$[...]' inside '${...}'"))?;
        let slice = &body[*pos..=end];
        let word = parse_word_expr(slice, span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        *pos = end + 1;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word_id)));
    }
    if rest.starts_with(b"$(") {
        let end = if rest.starts_with(b"$((") {
            find_arith_end(body, *pos + 3)
                .map(|i| i + 1)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '$((...))' inside '${...}'"))?
        } else {
            find_matching_paren_shell(body, *pos + 1)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '$(...)' inside '${...}'"))?
        };
        let slice = &body[*pos..=end];
        let word = parse_word_expr(slice, span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        *pos = end + 1;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word_id)));
    }
    if rest.starts_with(b"$'") {
        let next = skip_ansi_c_quoted(body, *pos)
            .ok_or_else(|| Diagnostic::new(span, "unterminated ANSI-C string inside '${...}'"))?;
        let word = parse_word_expr(&body[*pos..next], span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        *pos = next;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word_id)));
    }
    if rest.starts_with(b"\"") {
        let next = skip_double_quoted(body, *pos).ok_or_else(|| {
            Diagnostic::new(span, "unterminated double-quoted string in '${...}'")
        })?;
        let word = parse_word_expr(&body[*pos..next], span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        *pos = next;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word_id)));
    }
    if rest.starts_with(b"'") {
        let next = skip_single_quoted(body, *pos).ok_or_else(|| {
            Diagnostic::new(span, "unterminated single-quoted string in '${...}'")
        })?;
        let word = parse_word_expr(&body[*pos..next], span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        *pos = next;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word_id)));
    }
    if rest.starts_with(b"`") {
        let next = skip_backtick(body, *pos)
            .ok_or_else(|| Diagnostic::new(span, "unterminated backtick inside '${...}'"))?;
        let word = parse_word_expr(&body[*pos..next], span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        *pos = next;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word_id)));
    }
    if rest.starts_with(b":") || (rest.starts_with(b"-") && rest.len() > 1) {
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), None));
    }
    let end_id = crate::lexer::scan_ident_end(body, *pos, ctx.view.options.posix_identifiers);
    if end_id > *pos {
        let sym = ctx.interner.intern(&body[*pos..end_id]);
        *pos = end_id;
        return Ok((ParamTarget::Named(sym), None));
    }
    let b = body[*pos];
    if b.is_ascii_digit() {
        let start = *pos;
        while *pos < body.len() && body[*pos].is_ascii_digit() {
            *pos += 1;
        }
        let s = std::str::from_utf8(&body[start..*pos]).expect("ascii digits");
        let n: u32 = s
            .parse()
            .map_err(|_| Diagnostic::new(span, "invalid positional parameter index"))?;
        if n == 0 {
            return Ok((ParamTarget::Special(SpecialParam::Arg0), None));
        }
        return Ok((ParamTarget::Positional(n), None));
    }
    let special = match b {
        b'@' => SpecialParam::AllAt,
        b'*' => SpecialParam::AllStar,
        b'#' => SpecialParam::ArgCount,
        b'?' => SpecialParam::Status,
        b'-' => SpecialParam::Flags,
        b'$' => SpecialParam::Pid,
        b'!' => SpecialParam::LastBgPid,
        b'_' => SpecialParam::LastArg,
        _ => {
            return Err(Diagnostic::new(
                span,
                format!("invalid parameter name starting with '{}'", b as char),
            ));
        }
    };
    *pos += 1;
    Ok((ParamTarget::Special(special), None))
}

fn parse_param_op(
    rest: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    zsh_flags: &mut SmallVec<[ZshParamFlag; 2]>,
) -> Result<ParamOp, Diagnostic> {
    if let Some(after) = rest.strip_prefix(b"::=") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from("::=")));
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::AssignDefault {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":-") {
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Default {
            colon_null: true,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"-") {
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Default {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":=") {
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::AssignDefault {
            colon_null: true,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"=") {
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::AssignDefault {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":?") {
        let msg = if after.is_empty() {
            None
        } else {
            Some(alloc_subword(after, in_double, span, ctx)?)
        };
        return Ok(ParamOp::ErrorIfUnset {
            colon_null: true,
            msg,
        });
    }
    if let Some(after) = rest.strip_prefix(b"?") {
        let msg = if after.is_empty() {
            None
        } else {
            Some(alloc_subword(after, in_double, span, ctx)?)
        };
        return Ok(ParamOp::ErrorIfUnset {
            colon_null: false,
            msg,
        });
    }
    if let Some(after) = rest.strip_prefix(b":+") {
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: true,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"+") {
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":#") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":#")));
        let p = alloc_pattern_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: false,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b":%") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":%")));
        let p = alloc_pattern_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: false,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"://") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from("://")));
        return parse_replace_op(ReplaceMode::Whole, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b":/") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":/")));
        return parse_replace_op(ReplaceMode::Whole, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b":|") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":|")));
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":*") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":*")));
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":^^") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":^^")));
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":^") {
        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from(":^")));
        let w = alloc_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"##") {
        let p = alloc_pattern_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: true,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"#") {
        let p = alloc_pattern_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: false,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"%%") {
        let p = alloc_pattern_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: true,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"%") {
        let p = alloc_pattern_subword(after, in_double, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: false,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"//") {
        return parse_replace_op(ReplaceMode::All, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"/#") {
        return parse_replace_op(ReplaceMode::Prefix, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"/%") {
        return parse_replace_op(ReplaceMode::Suffix, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"/") {
        return parse_replace_op(ReplaceMode::First, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"^^") {
        return parse_case_op(CaseMode::UpperAll, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"^") {
        return parse_case_op(CaseMode::UpperFirst, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b",,") {
        return parse_case_op(CaseMode::LowerAll, after, in_double, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b",") {
        return parse_case_op(CaseMode::LowerFirst, after, in_double, span, ctx);
    }
    Ok(ParamOp::BadSubst(SmallBytes::from_slice(
        b"bad substitution",
    )))
}

fn parse_replace_op(
    mode: ReplaceMode,
    after: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamOp, Diagnostic> {
    let (pat_raw, rep_raw) = split_unescaped_slash(after, in_double);
    let pattern = alloc_pattern_subword(pat_raw, in_double, span, ctx)?;
    let replacement = alloc_subword(rep_raw, in_double, span, ctx)?;
    Ok(ParamOp::Replace {
        mode,
        pattern,
        replacement,
    })
}

fn parse_case_op(
    mode: CaseMode,
    after: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamOp, Diagnostic> {
    let pattern = if after.is_empty() {
        None
    } else {
        Some(alloc_pattern_subword(after, in_double, span, ctx)?)
    };
    Ok(ParamOp::CaseMod { mode, pattern })
}

fn alloc_subword(
    raw: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordId, Diagnostic> {
    let word = if in_double {
        parse_dquoted_param_subword(raw, false, span, ctx)?
    } else {
        parse_word_expr(raw, span, ctx)?
    };
    Ok(ctx.unit.alloc_word(word, span))
}

fn alloc_pattern_subword(
    raw: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordId, Diagnostic> {
    let word = if in_double {
        parse_dquoted_param_subword(raw, true, span, ctx)?
    } else {
        parse_word_pattern(raw, span, ctx)?
    };
    Ok(ctx.unit.alloc_word(word, span))
}

fn is_param_start(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'@' | b'*' | b'#' | b'?' | b'-' | b'!')
}

fn is_len_param_start(b: u8) -> bool {
    is_param_start(b) || matches!(b, b'"' | b'\'' | b'`')
}

fn split_unescaped_slash(bytes: &[u8], in_double: bool) -> (&[u8], &[u8]) {
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' if !in_double => i = skip_single_quoted(bytes, i).unwrap_or(bytes.len()),
            b'"' => i = skip_double_quoted(bytes, i).unwrap_or(bytes.len()),
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                i = find_matching_param_brace(bytes, i + 1, in_double)
                    .map_or(bytes.len(), |e| e + 1);
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                i = find_matching_paren_shell(bytes, i + 1).map_or(bytes.len(), |e| e + 1);
            }
            b'/' => return (&bytes[..i], &bytes[i + 1..]),
            _ => i += 1,
        }
    }
    (bytes, b"")
}
