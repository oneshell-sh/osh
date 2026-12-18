//! Bash 5.x and POSIX `${...}` parameter expansion parser.

use osh_core::{DialectId, SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{
    ArithExpr, CaseMode, ParamExpand, ParamOp, ParamTarget, ReplaceMode, SpecialParam, Subscript,
    TrimSide, WordId, ZshParamFlag,
};
use smallvec::SmallVec;

use crate::arith::parse_arith_expr;
use crate::scan::{
    find_matching_bracket, find_matching_param_brace, find_matching_paren_shell, is_ident_cont,
    is_ident_start, is_valid_ident, skip_double_quoted, skip_single_quoted,
};
use crate::word::{
    WordCtx, parse_dquoted_param_subword, parse_dquoted_replace_subword, parse_word_expr,
    parse_word_no_glob,
};

/// Constructs a deferred runtime bad-substitution [`ParamExpand`].
pub(crate) fn bad_subst_param(msg: SmallBytes, interner: &mut osh_core::Interner) -> ParamExpand {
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

/// Parses the body inside `${...}` (excluding outer `${` and `}`) using Bash/POSIX rules.
pub(crate) fn parse_braced_param(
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
    let is_bash = ctx.view.options.dialect != DialectId::Posix;

    // 1. Bash `${!prefix*}` and `${!prefix@}` variable-name prefix expansion.
    if is_bash && body.starts_with(b"!") && body.len() >= 3 {
        let last = body[body.len() - 1];
        let prefix = &body[1..body.len() - 1];
        if matches!(last, b'*' | b'@') && is_valid_ident(prefix) {
            let sym = ctx.interner.intern(prefix);
            let mut flags = SmallVec::new();
            let tag = if last == b'@' {
                b"bash:!prefix@".as_slice()
            } else {
                b"bash:!prefix*".as_slice()
            };
            flags.push(ZshParamFlag::Raw(SmallBytes::from_slice(tag)));
            return Ok(ParamExpand {
                target: ParamTarget::Named(sym),
                subscript: Some(if last == b'@' {
                    Subscript::At
                } else {
                    Subscript::Star
                }),
                op: ParamOp::None,
                zsh_flags: flags,
                modifiers: SmallVec::new(),
                split_override: None,
                glob_override: None,
                rc_expand_override: None,
                exists_test: false,
            });
        }
    }

    let mut pos = 0usize;
    let mut prefix_len = false;
    let mut prefix_bang = false;

    if body[0] == b'#' && body.len() > 1 && is_param_start(body[1]) {
        // Distinguish `${#}` (argc) and `${##pat}` (trim `#` from `$#`) from `${#var}`.
        let is_argc_op = matches!(
            body[1],
            b'-' | b'+' | b'=' | b'?' | b':' | b'#' | b'%' | b'/'
        ) && (body.len() > 2 || body[1] != b'#');
        if !is_argc_op {
            prefix_len = true;
            pos = 1;
        }
    } else if is_bash && body[0] == b'!' && body.len() > 1 && is_param_start(body[1]) {
        let is_lastbg_op = matches!(
            body[1],
            b'-' | b'+' | b'=' | b'?' | b':' | b'#' | b'%' | b'/'
        );
        if !is_lastbg_op {
            prefix_bang = true;
            pos = 1;
        }
    }

    let mut target = parse_param_target(body, &mut pos, span, ctx)?;
    let mut subscript: Option<Subscript> = None;

    if pos < body.len() && body[pos] == b'[' && matches!(target, ParamTarget::Named(_)) {
        let Some(end) = find_matching_bracket(body, pos) else {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        };
        subscript = Some(parse_subscript(&body[pos + 1..end], span, ctx)?);
        pos = end + 1;
    }

    if prefix_len {
        if pos < body.len() {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        }
        return Ok(ParamExpand {
            target,
            subscript,
            op: ParamOp::Length,
            zsh_flags: SmallVec::new(),
            modifiers: SmallVec::new(),
            split_override: None,
            glob_override: None,
            rc_expand_override: None,
            exists_test: false,
        });
    }

    if prefix_bang {
        if matches!(subscript, Some(Subscript::At | Subscript::Star)) && pos == body.len() {
            let splice = matches!(subscript, Some(Subscript::Star));
            return Ok(ParamExpand {
                target,
                subscript,
                op: ParamOp::Keys { splice },
                zsh_flags: SmallVec::new(),
                modifiers: SmallVec::new(),
                split_override: None,
                glob_override: None,
                rc_expand_override: None,
                exists_test: false,
            });
        }
        if pos == body.len() {
            return Ok(ParamExpand {
                target,
                subscript,
                op: ParamOp::Indirect,
                zsh_flags: SmallVec::new(),
                modifiers: SmallVec::new(),
                split_override: None,
                glob_override: None,
                rc_expand_override: None,
                exists_test: false,
            });
        }
        // Indirect expansion followed by another operator (e.g. `${!ref:-fallback}`):
        let inner = ParamExpand {
            target,
            subscript: subscript.take(),
            op: ParamOp::Indirect,
            zsh_flags: SmallVec::new(),
            modifiers: SmallVec::new(),
            split_override: None,
            glob_override: None,
            rc_expand_override: None,
            exists_test: false,
        };
        target = ParamTarget::Nested(Box::new(inner));
    }

    let mut zsh_flags: SmallVec<[ZshParamFlag; 2]> = SmallVec::new();
    let mut op = ParamOp::None;

    if pos < body.len() {
        let rest = &body[pos..];
        if is_bash && let Some(slice_sub) = try_parse_bash_colon_slice(rest, span, ctx)? {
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
            zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from_slice(b":slice")));
        } else if is_bash && let Some(transform_tag) = parse_bash_at_transform(rest) {
            zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from_slice(transform_tag)));
        } else {
            op = parse_param_op(rest, is_bash, in_double, span, ctx)?;
        }
    }

    Ok(ParamExpand {
        target,
        subscript,
        op,
        zsh_flags,
        modifiers: SmallVec::new(),
        split_override: None,
        glob_override: None,
        rc_expand_override: None,
        exists_test: false,
    })
}

fn parse_param_target(
    body: &[u8],
    pos: &mut usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamTarget, Diagnostic> {
    if *pos >= body.len() {
        return Err(Diagnostic::new(span, "missing parameter name in '${...}'"));
    }
    let b = body[*pos];
    if is_ident_start(b) {
        let start = *pos;
        while *pos < body.len() && is_ident_cont(body[*pos]) {
            *pos += 1;
        }
        return Ok(ParamTarget::Named(ctx.interner.intern(&body[start..*pos])));
    }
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
            return Ok(ParamTarget::Special(SpecialParam::Arg0));
        }
        return Ok(ParamTarget::Positional(n));
    }
    let special = match b {
        b'@' => SpecialParam::AllAt,
        b'*' => SpecialParam::AllStar,
        b'#' => SpecialParam::ArgCount,
        b'?' => SpecialParam::Status,
        b'-' => SpecialParam::Flags,
        b'$' => SpecialParam::Pid,
        b'!' => SpecialParam::LastBgPid,
        _ => {
            return Err(Diagnostic::new(
                span,
                format!("bad substitution: unexpected '{}'", b as char),
            ));
        }
    };
    *pos += 1;
    Ok(ParamTarget::Special(special))
}

/// Parses a Bash array subscript `[...]` inside `${arr[...]}`.
pub(crate) fn parse_subscript(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Subscript, Diagnostic> {
    if raw == b"@" {
        return Ok(Subscript::At);
    }
    if raw == b"*" {
        return Ok(Subscript::Star);
    }
    let key_word = parse_word_no_glob(raw, span, ctx)?;
    let key = ctx.unit.alloc_word(key_word, span);
    if let Ok(arith) = parse_arith_expr(raw, span, ctx) {
        Ok(Subscript::IndexOrKey { arith, key })
    } else {
        Ok(Subscript::Key(key))
    }
}

/// Parses Bash `${var:offset}` / `${var:offset:length}` substring/subarray expansion.
///
/// Any `:` NOT immediately followed by `-`, `=`, `?`, `+` starts a Bash slice expression
/// (unlike Zsh, Bash has no `:h`/`:t` history modifiers inside `${...}`).
fn try_parse_bash_colon_slice(
    rest: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<Subscript>, Diagnostic> {
    let Some(after) = rest.strip_prefix(b":") else {
        return Ok(None);
    };
    let Some(&first) = after.first() else {
        return Ok(None);
    };
    if matches!(first, b'-' | b'=' | b'?' | b'+') {
        return Ok(None);
    }
    let (off_raw, len_raw) = split_top_level_colon(after);
    let start = if off_raw.iter().all(u8::is_ascii_whitespace) {
        ctx.unit.alloc_arith(ArithExpr::Int(0), span)
    } else {
        parse_arith_expr(off_raw, span, ctx)?
    };
    let end = match len_raw {
        None => None,
        Some(lb) if lb.iter().all(u8::is_ascii_whitespace) => {
            Some(ctx.unit.alloc_arith(ArithExpr::Int(0), span))
        }
        Some(lb) => Some(parse_arith_expr(lb, span, ctx)?),
    };
    Ok(Some(Subscript::Slice {
        start,
        end,
        raw_key: None,
    }))
}

fn parse_bash_at_transform(rest: &[u8]) -> Option<&'static [u8]> {
    match rest {
        b"@Q" => Some(b"bash:@Q"),
        b"@E" => Some(b"bash:@E"),
        b"@P" => Some(b"bash:@P"),
        b"@U" => Some(b"bash:@U"),
        b"@u" => Some(b"bash:@u"),
        b"@L" => Some(b"bash:@L"),
        b"@a" => Some(b"bash:@a"),
        b"@A" => Some(b"bash:@A"),
        b"@K" => Some(b"bash:@K"),
        b"@k" => Some(b"bash:@k"),
        _ => None,
    }
}

fn parse_param_op(
    rest: &[u8],
    is_bash: bool,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamOp, Diagnostic> {
    if let Some(after) = rest.strip_prefix(b":-") {
        return Ok(ParamOp::Default {
            colon_null: true,
            word: alloc_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b"-") {
        return Ok(ParamOp::Default {
            colon_null: false,
            word: alloc_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b":=") {
        return Ok(ParamOp::AssignDefault {
            colon_null: true,
            word: alloc_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b"=") {
        return Ok(ParamOp::AssignDefault {
            colon_null: false,
            word: alloc_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b":?") {
        let msg = (!after.is_empty())
            .then(|| alloc_subword(after, in_double, span, ctx))
            .transpose()?;
        return Ok(ParamOp::ErrorIfUnset {
            colon_null: true,
            msg,
        });
    }
    if let Some(after) = rest.strip_prefix(b"?") {
        let msg = (!after.is_empty())
            .then(|| alloc_subword(after, in_double, span, ctx))
            .transpose()?;
        return Ok(ParamOp::ErrorIfUnset {
            colon_null: false,
            msg,
        });
    }
    if let Some(after) = rest.strip_prefix(b":+") {
        return Ok(ParamOp::Alternate {
            colon_null: true,
            word: alloc_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b"+") {
        return Ok(ParamOp::Alternate {
            colon_null: false,
            word: alloc_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b"##") {
        return Ok(ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: true,
            pattern: alloc_pattern_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b"#") {
        return Ok(ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: false,
            pattern: alloc_pattern_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b"%%") {
        return Ok(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: true,
            pattern: alloc_pattern_subword(after, in_double, span, ctx)?,
        });
    }
    if let Some(after) = rest.strip_prefix(b"%") {
        return Ok(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: false,
            pattern: alloc_pattern_subword(after, in_double, span, ctx)?,
        });
    }
    if is_bash {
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
        if let Some(after) = rest.strip_prefix(b"~~") {
            return parse_case_op(CaseMode::ToggleAll, after, in_double, span, ctx);
        }
        if let Some(after) = rest.strip_prefix(b"~") {
            return parse_case_op(CaseMode::ToggleFirst, after, in_double, span, ctx);
        }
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
    let rep_word = if in_double {
        parse_dquoted_replace_subword(rep_raw, span, ctx)?
    } else {
        parse_word_expr(rep_raw, span, ctx)?
    };
    let replacement = ctx.unit.alloc_word(rep_word, span);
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
    let pattern = (!after.is_empty())
        .then(|| alloc_pattern_subword(after, in_double, span, ctx))
        .transpose()?;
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
        parse_word_expr(raw, span, ctx)?
    };
    Ok(ctx.unit.alloc_word(word, span))
}

fn is_param_start(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'@' | b'*' | b'#' | b'?' | b'-' | b'!')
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
