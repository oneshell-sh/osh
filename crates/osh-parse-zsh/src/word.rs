mod ansi_c;
pub(crate) mod case_paren;
mod glob;

pub(crate) use ansi_c::unquote_heredoc_delimiter;
use ansi_c::{ansi_c_result_to_part, parse_ansi_c_quoted};

use osh_core::{Interner, SmallBytes, SourceId, Span};
use osh_frontend::{Diagnostic, SyntaxView};
use osh_hir::{
    CmdSubstMode, ExtGlobKind, GlobPart, HirUnit, ParamExpand, ParamOp, ParamTarget, ProcSubstDir,
    SpecialParam, WordExpr, WordPart,
};
use smallvec::SmallVec;

pub(crate) use glob::{
    find_arith_end, find_bracket_arith_end, find_matching_brace, find_matching_param_brace,
    find_matching_paren, find_matching_paren_shell, skip_ansi_c_quoted, skip_backtick,
    skip_double_quoted, skip_single_quoted, try_skip_shell_atom,
};
use glob::{
    parse_extglob_alts, try_parse_brace, try_parse_char_class, try_parse_static_zsh_qualifiers,
    try_parse_tilde,
};

use crate::arith::parse_arith_expr_deferred;
use crate::param::{
    attach_unbraced_subscripts, has_unbraced_zsh_prefixed_param, parse_braced_param_with_quote,
    parse_unbraced_zsh_prefixed_param,
};
use crate::parser::parse_nested_stmt;

/// Shared mutable parsing context threaded through word, parameter, arithmetic,
/// and conditional parsers.
pub(crate) struct WordCtx<'view, 'b> {
    pub source_id: SourceId,
    pub view: &'b SyntaxView<'view>,
    pub interner: &'b mut Interner,
    pub unit: &'b mut HirUnit,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum WordMode {
    Normal,
    AssignRhs,
    Pattern,
    NoGlob,
}

/// Parses a raw Zsh shell word slice into a structured [`WordExpr`] with zero PUA bytes.
///
/// # Errors
///
/// Returns [`Diagnostic`] if any nested quoting, parameter expansion, arithmetic
/// expression, or command/process substitution is malformed.
pub(crate) fn parse_word_expr(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::Normal)
}

/// Parses a declaration assignment RHS (tilde and process substitution enabled,
/// globbing and brace expansion suppressed).
pub(crate) fn parse_assign_rhs_word(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::AssignRhs)
}

/// Parses a pattern word (globs and expansions active; tilde and process substitution
/// suppressed, e.g. `${var#pat}` and glob alternation branches).
pub(crate) fn parse_word_pattern(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::Pattern)
}

/// Parses a word with quotes and expansions active, but globbing, brace expansion,
/// tilde, and process substitution suppressed (e.g., `[[ -v arr[$k] ]]` operands).
pub(crate) fn parse_word_no_glob(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::NoGlob)
}

fn numeric_range_glob_len(s: &[u8]) -> Option<usize> {
    if s.first() != Some(&b'<') {
        return None;
    }
    let mut i = 1usize;
    while s.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if s.get(i) != Some(&b'-') {
        return None;
    }
    i += 1;
    while s.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if s.get(i) == Some(&b'>') {
        Some(i + 1)
    } else {
        None
    }
}

fn parse_word_expr_mode(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    mode: WordMode,
) -> Result<WordExpr, Diagnostic> {
    let allow_glob = matches!(mode, WordMode::Normal | WordMode::Pattern);
    let allow_tilde_proc = matches!(mode, WordMode::Normal | WordMode::AssignRhs);
    let default_quoted = matches!(mode, WordMode::AssignRhs | WordMode::NoGlob);
    let mut parts: SmallVec<[WordPart; 4]> = SmallVec::new();
    let mut pos = 0usize;
    let mut saw_glob = false;

    if allow_tilde_proc && raw.starts_with(b"~") {
        if let Some((tilde, consumed)) = try_parse_tilde(raw, ctx.interner) {
            parts.push(WordPart::Tilde(tilde));
            pos = consumed;
        }
    } else if allow_tilde_proc
        && ctx.view.options.process_subst
        && matches!(raw.first(), Some(b'<' | b'>' | b'='))
        && raw.get(1) == Some(&b'(')
    {
        let (dir, unterminated_msg) = match raw[0] {
            b'<' => (ProcSubstDir::ReadFrom, "unterminated `<(...)'"),
            b'>' => (ProcSubstDir::WriteTo, "unterminated `>(...)'"),
            _ => (ProcSubstDir::TempFile, "unterminated `=(...)'"),
        };
        let end = find_matching_paren_shell(raw, 1)
            .ok_or_else(|| Diagnostic::new(span, unterminated_msg))?;
        let body = parse_nested_stmt(
            &raw[2..end],
            ctx.source_id,
            ctx.view,
            ctx.interner,
            ctx.unit,
        )?;
        parts.push(WordPart::ProcSubst { dir, body });
        pos = end + 1;
    }

    let mut lit_buf: Vec<u8> = Vec::new();
    while pos < raw.len() {
        let b = raw[pos];
        match b {
            b'<' if allow_glob
                && !ctx.view.options.sh_glob
                && numeric_range_glob_len(&raw[pos..]).is_some() =>
            {
                let len = numeric_range_glob_len(&raw[pos..]).expect("checked");
                lit_buf.extend_from_slice(&raw[pos..pos + len]);
                saw_glob = true;
                pos += len;
            }
            b'<' | b'>'
                if allow_tilde_proc
                    && ctx.view.options.process_subst
                    && raw.get(pos + 1) == Some(&b'(') =>
            {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                let (dir, unterminated_msg) = if b == b'<' {
                    (ProcSubstDir::ReadFrom, "unterminated `<(...)'")
                } else {
                    (ProcSubstDir::WriteTo, "unterminated `>(...)'")
                };
                let end = find_matching_paren_shell(raw, pos + 1)
                    .ok_or_else(|| Diagnostic::new(span, unterminated_msg))?;
                let body = parse_nested_stmt(
                    &raw[pos + 2..end],
                    ctx.source_id,
                    ctx.view,
                    ctx.interner,
                    ctx.unit,
                )?;
                parts.push(WordPart::ProcSubst { dir, body });
                pos = end + 1;
            }
            b'\'' => {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                let (bytes, next) =
                    parse_single_quoted(raw, pos, ctx.view.options.rc_quotes, span)?;
                parts.push(WordPart::Literal {
                    bytes,
                    quoted: true,
                });
                pos = next;
            }
            b'"' => {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                let (dq, next) = parse_double_quoted(raw, pos, span, ctx)?;
                parts.push(WordPart::DoubleQuoted(dq));
                pos = next;
            }
            b'\\' => {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                pos += 1;
                if let Some(&esc) = raw.get(pos) {
                    parts.push(WordPart::Literal {
                        bytes: SmallBytes::from_slice(&[esc]),
                        quoted: true,
                    });
                    pos += 1;
                }
            }
            b'$' => {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                let (part, next) = parse_dollar_part(raw, pos, false, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            b'`' => {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                let (part, next) = parse_backtick_part(raw, pos, false, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            b'{' if allow_glob && !ctx.view.options.ignore_braces => {
                if let Some((brace, next)) = try_parse_brace(raw, pos, span, ctx)? {
                    flush_lit(&mut lit_buf, false, &mut parts);
                    parts.push(WordPart::Brace(brace));
                    pos = next;
                } else {
                    lit_buf.push(b);
                    pos += 1;
                }
            }
            b'?' | b'*' | b'+' | b'@' | b'!'
                if allow_glob && ctx.view.options.ksh_glob && raw.get(pos + 1) == Some(&b'(') =>
            {
                if let Some(end) = find_matching_paren(raw, pos + 1) {
                    flush_lit(&mut lit_buf, false, &mut parts);
                    let kind = match b {
                        b'?' => ExtGlobKind::ZeroOrOne,
                        b'*' => ExtGlobKind::ZeroOrMore,
                        b'+' => ExtGlobKind::OneOrMore,
                        b'@' => ExtGlobKind::ExactlyOne,
                        _ => ExtGlobKind::Not,
                    };
                    let patterns = parse_extglob_alts(&raw[pos + 2..end], span, ctx)?;
                    parts.push(WordPart::Glob(GlobPart::ExtGlob { kind, patterns }));
                    saw_glob = true;
                    pos = end + 1;
                    continue;
                }
                lit_buf.push(b);
                pos += 1;
            }
            b'*' if allow_glob => {
                flush_lit(&mut lit_buf, false, &mut parts);
                saw_glob = true;
                if raw[pos..].starts_with(b"***") {
                    parts.push(WordPart::Glob(GlobPart::GlobStarFollow));
                    pos += 3;
                } else if raw[pos..].starts_with(b"**") {
                    parts.push(WordPart::Glob(GlobPart::GlobStar));
                    pos += 2;
                } else {
                    parts.push(WordPart::Glob(GlobPart::Star));
                    pos += 1;
                }
            }
            b'?' if allow_glob => {
                flush_lit(&mut lit_buf, false, &mut parts);
                saw_glob = true;
                parts.push(WordPart::Glob(GlobPart::Question));
                pos += 1;
            }
            b'[' if allow_glob => {
                if let Some((cc, next)) = try_parse_char_class(raw, pos) {
                    flush_lit(&mut lit_buf, false, &mut parts);
                    saw_glob = true;
                    parts.push(WordPart::Glob(cc));
                    pos = next;
                } else {
                    lit_buf.push(b);
                    pos += 1;
                }
            }
            b'(' if allow_glob
                && !ctx.view.options.sh_glob
                && saw_glob
                && find_matching_paren(raw, pos) == Some(raw.len() - 1) =>
            {
                if let Some(quals) = try_parse_static_zsh_qualifiers(&raw[pos + 1..raw.len() - 1]) {
                    flush_lit(&mut lit_buf, false, &mut parts);
                    parts.push(WordPart::Glob(GlobPart::ZshQualifiers(quals)));
                    pos = raw.len();
                } else {
                    lit_buf.push(b);
                    pos += 1;
                }
            }
            _ => {
                lit_buf.push(b);
                pos += 1;
            }
        }
    }
    flush_lit(&mut lit_buf, default_quoted, &mut parts);

    Ok(WordExpr {
        parts,
        concat_override: None,
    })
}

/// Parses a subword inside a double-quoted parameter expansion.
///
/// When `is_pattern` is `false` (e.g., `"${1:-it's}"`), single quotes are literal and
/// literals are marked quoted. When `is_pattern` is `true` (e.g., `"${x##*: }"`), unescaped
/// glob metacharacters remain unquoted while `"..."`, matched `'...'`, and `\` escapes quote.
pub(crate) fn parse_dquoted_param_subword(
    raw: &[u8],
    is_pattern: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    let lit_quoted = !is_pattern;
    let mut parts: SmallVec<[WordPart; 4]> = SmallVec::new();
    let mut lit_buf = Vec::new();
    let mut pos = 0usize;

    while pos < raw.len() {
        match raw[pos] {
            b'"' => {
                flush_lit(&mut lit_buf, lit_quoted, &mut parts);
                let (dq, next) = parse_double_quoted(raw, pos, span, ctx)?;
                parts.push(WordPart::DoubleQuoted(dq));
                pos = next;
            }
            b'\'' if is_pattern && skip_single_quoted(raw, pos).is_some() => {
                flush_lit(&mut lit_buf, false, &mut parts);
                let (bytes, next) =
                    parse_single_quoted(raw, pos, ctx.view.options.rc_quotes, span)?;
                parts.push(WordPart::Literal {
                    bytes,
                    quoted: true,
                });
                pos = next;
            }
            b'\\' => {
                if is_pattern {
                    flush_lit(&mut lit_buf, false, &mut parts);
                    pos += 1;
                    if let Some(&esc) = raw.get(pos) {
                        parts.push(WordPart::Literal {
                            bytes: SmallBytes::from_slice(&[esc]),
                            quoted: true,
                        });
                        pos += 1;
                    } else {
                        lit_buf.push(b'\\');
                    }
                    continue;
                }
                if let Some(&next) = raw.get(pos + 1)
                    && matches!(next, b'"' | b'\\' | b'$' | b'`' | b'}')
                {
                    lit_buf.push(next);
                    pos += 2;
                    continue;
                }
                lit_buf.push(b'\\');
                pos += 1;
            }
            b'$' => {
                flush_lit(&mut lit_buf, lit_quoted, &mut parts);
                let dollar_in_double = !(is_pattern && raw.get(pos + 1) == Some(&b'\''));
                let (part, next) = parse_dollar_part(raw, pos, dollar_in_double, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            b'`' => {
                flush_lit(&mut lit_buf, lit_quoted, &mut parts);
                let (part, next) = parse_backtick_part(raw, pos, true, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            other => {
                lit_buf.push(other);
                pos += 1;
            }
        }
    }
    flush_lit(&mut lit_buf, lit_quoted, &mut parts);
    Ok(WordExpr {
        parts,
        concat_override: None,
    })
}

/// Parses an unquoted here-document body (expands `$`, `` ` ``, and `\$`, `` \` ``, `\\`,
/// keeping `'` and `"` literal).
///
/// # Errors
///
/// Returns [`Diagnostic`] if an embedded parameter, arithmetic, or command substitution fails.
pub(crate) fn parse_heredoc_word(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    let mut parts: SmallVec<[WordPart; 4]> = SmallVec::new();
    let mut lit_buf = Vec::new();
    let mut pos = 0usize;

    while pos < raw.len() {
        match raw[pos] {
            b'\\' => {
                if let Some(&next) = raw.get(pos + 1) {
                    if next == b'\n' {
                        pos += 2;
                        continue;
                    }
                    if matches!(next, b'$' | b'`' | b'\\') {
                        lit_buf.push(next);
                        pos += 2;
                        continue;
                    }
                }
                lit_buf.push(b'\\');
                pos += 1;
            }
            b'$' => {
                flush_lit(&mut lit_buf, true, &mut parts);
                let (part, next) = parse_dollar_part(raw, pos, false, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            b'`' => {
                flush_lit(&mut lit_buf, true, &mut parts);
                let (part, next) = parse_backtick_part(raw, pos, true, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            other => {
                lit_buf.push(other);
                pos += 1;
            }
        }
    }
    flush_lit(&mut lit_buf, true, &mut parts);

    Ok(WordExpr {
        parts,
        concat_override: None,
    })
}

fn flush_lit(buf: &mut Vec<u8>, quoted: bool, out: &mut SmallVec<[WordPart; 4]>) {
    if !buf.is_empty() {
        out.push(WordPart::Literal {
            bytes: SmallBytes::from(std::mem::take(buf)),
            quoted,
        });
    }
}

fn flush_lit_vec(buf: &mut Vec<u8>, quoted: bool, out: &mut Vec<WordPart>) {
    if !buf.is_empty() {
        out.push(WordPart::Literal {
            bytes: SmallBytes::from(std::mem::take(buf)),
            quoted,
        });
    }
}

fn parse_single_quoted(
    raw: &[u8],
    start: usize,
    rc_quotes: bool,
    span: Span,
) -> Result<(SmallBytes, usize), Diagnostic> {
    let mut out = Vec::new();
    let mut i = start + 1;
    while i < raw.len() {
        if raw[i] == b'\'' {
            if rc_quotes && raw.get(i + 1) == Some(&b'\'') {
                out.push(b'\'');
                i += 2;
                continue;
            }
            return Ok((SmallBytes::from(out), i + 1));
        }
        out.push(raw[i]);
        i += 1;
    }
    Err(Diagnostic::new(span, "unterminated single-quoted string"))
}

fn parse_double_quoted(
    raw: &[u8],
    start: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(Vec<WordPart>, usize), Diagnostic> {
    let mut parts = Vec::new();
    let mut lit = Vec::new();
    let mut i = start + 1;
    while i < raw.len() {
        match raw[i] {
            b'"' => {
                flush_lit_vec(&mut lit, true, &mut parts);
                return Ok((parts, i + 1));
            }
            b'\\' => {
                if let Some(&next) = raw.get(i + 1)
                    && matches!(next, b'"' | b'\\' | b'$' | b'`')
                {
                    lit.push(next);
                    i += 2;
                    continue;
                }
                lit.push(b'\\');
                i += 1;
            }
            b'$' => {
                if matches!(raw.get(i + 1), Some(b'"' | b' ' | b'\t' | b'\n') | None) {
                    lit.push(b'$');
                    i += 1;
                    continue;
                }
                flush_lit_vec(&mut lit, true, &mut parts);
                let (part, next) = parse_dollar_part(raw, i, true, span, ctx)?;
                parts.push(part);
                i = next;
            }
            b'`' => {
                flush_lit_vec(&mut lit, true, &mut parts);
                let (part, next) = parse_backtick_part(raw, i, true, span, ctx)?;
                parts.push(part);
                i = next;
            }
            other => {
                lit.push(other);
                i += 1;
            }
        }
    }
    Err(Diagnostic::new(span, "unterminated double-quoted string"))
}

pub(crate) fn parse_dollar_part(
    raw: &[u8],
    pos: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(WordPart, usize), Diagnostic> {
    match raw.get(pos + 1).copied() {
        Some(b'\'') if !in_double => {
            let (res, next) = parse_ansi_c_quoted(raw, pos, ctx.view.options.posix_strings, span)?;
            Ok((ansi_c_result_to_part(res, span, ctx), next))
        }
        Some(b'{') => {
            let end = find_matching_param_brace(raw, pos + 1, in_double)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '${...}'"))?;
            let param = parse_braced_param_with_quote(&raw[pos + 2..end], in_double, span, ctx)?;
            Ok((WordPart::Param(Box::new(param)), end + 1))
        }
        Some(b'[') => {
            let end = find_bracket_arith_end(raw, pos + 2).ok_or_else(|| {
                Diagnostic::new(span, "unterminated '$[...]' arithmetic expansion")
            })?;
            let arith_id = parse_arith_expr_deferred(&raw[pos + 2..end], span, ctx)?;
            Ok((WordPart::Arith(arith_id), end + 1))
        }
        Some(b'(') if raw.get(pos + 2) == Some(&b'(') => {
            if let Some(end) = find_arith_end(raw, pos + 3) {
                let arith_id = parse_arith_expr_deferred(&raw[pos + 3..end], span, ctx)?;
                return Ok((WordPart::Arith(arith_id), end + 2));
            }
            let end = find_matching_paren_shell(raw, pos + 1)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '$(...)'"))?;
            let body = parse_nested_stmt(
                &raw[pos + 2..end],
                ctx.source_id,
                ctx.view,
                ctx.interner,
                ctx.unit,
            )?;
            Ok((
                WordPart::CmdSubst {
                    body,
                    mode: CmdSubstMode::DollarParen,
                },
                end + 1,
            ))
        }
        Some(b'(') => {
            let end = find_matching_paren_shell(raw, pos + 1)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '$(...)'"))?;
            let body = parse_nested_stmt(
                &raw[pos + 2..end],
                ctx.source_id,
                ctx.view,
                ctx.interner,
                ctx.unit,
            )?;
            Ok((
                WordPart::CmdSubst {
                    body,
                    mode: CmdSubstMode::DollarParen,
                },
                end + 1,
            ))
        }
        Some(_)
            if crate::lexer::scan_ident_end(raw, pos + 1, ctx.view.options.posix_identifiers)
                > pos + 1 =>
        {
            let end =
                crate::lexer::scan_ident_end(raw, pos + 1, ctx.view.options.posix_identifiers);
            let sym = ctx.interner.intern(&raw[pos + 1..end]);
            let param = ParamExpand::named(sym);
            let (param, next) = attach_unbraced_subscripts(param, raw, end, in_double, span, ctx)?;
            Ok((WordPart::Param(Box::new(param)), next))
        }
        Some(b'+' | b'=' | b'~' | b'^' | b'#')
            if has_unbraced_zsh_prefixed_param(
                raw,
                pos + 1,
                ctx.view.options.dialect == osh_core::DialectId::Posix,
                ctx.view.options.posix_identifiers,
            ) =>
        {
            parse_unbraced_zsh_prefixed_param(raw, pos + 1, in_double, span, ctx)
        }
        Some(b'1'..=b'9') => {
            let n = u32::from(raw[pos + 1] - b'0');
            let param = ParamExpand {
                target: ParamTarget::Positional(n),
                ..empty_param()
            };
            let (param, next) =
                attach_unbraced_subscripts(param, raw, pos + 2, in_double, span, ctx)?;
            Ok((WordPart::Param(Box::new(param)), next))
        }
        Some(b @ (b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!' | b'0')) => {
            let sp = match b {
                b'@' => SpecialParam::AllAt,
                b'*' => SpecialParam::AllStar,
                b'#' => SpecialParam::ArgCount,
                b'?' => SpecialParam::Status,
                b'-' => SpecialParam::Flags,
                b'$' => SpecialParam::Pid,
                b'!' => SpecialParam::LastBgPid,
                _ => SpecialParam::Arg0,
            };
            let param = ParamExpand {
                target: ParamTarget::Special(sp),
                ..empty_param()
            };
            let (param, next) = if matches!(b, b'@' | b'*' | b'0') {
                attach_unbraced_subscripts(param, raw, pos + 2, in_double, span, ctx)?
            } else {
                (param, pos + 2)
            };
            Ok((WordPart::Param(Box::new(param)), next))
        }
        _ => Ok((
            WordPart::Literal {
                bytes: SmallBytes::from("$"),
                quoted: false,
            },
            pos + 1,
        )),
    }
}

pub(crate) fn parse_backtick_part(
    raw: &[u8],
    pos: usize,
    in_double_quotes: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(WordPart, usize), Diagnostic> {
    let mut inner = Vec::new();
    let mut i = pos + 1;
    while i < raw.len() {
        if raw[i] == b'\\' {
            if let Some(&next) = raw.get(i + 1)
                && (matches!(next, b'$' | b'`' | b'\\') || (in_double_quotes && next == b'"'))
            {
                inner.push(next);
                i += 2;
                continue;
            }
            inner.push(b'\\');
            i += 1;
        } else if raw[i] == b'`' {
            let body = parse_nested_stmt(&inner, ctx.source_id, ctx.view, ctx.interner, ctx.unit)?;
            return Ok((
                WordPart::CmdSubst {
                    body,
                    mode: CmdSubstMode::Backtick,
                },
                i + 1,
            ));
        } else {
            inner.push(raw[i]);
            i += 1;
        }
    }
    Err(Diagnostic::new(
        span,
        "unterminated backtick command substitution",
    ))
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
