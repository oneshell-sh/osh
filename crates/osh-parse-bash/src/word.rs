//! Bash 5.x and POSIX structured [`WordExpr`] parser.

mod brace_glob;

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
use osh_frontend::{Diagnostic, SyntaxView};
use osh_hir::{
    CmdSubstMode, ExtGlobKind, GlobPart, HirUnit, ParamExpand, ParamOp, ParamTarget, ProcSubstDir,
    SpecialParam, WordExpr, WordPart,
};
use smallvec::SmallVec;

use crate::arith::parse_arith_deferred;
use crate::param::parse_braced_param;
use crate::parser::parse_nested_stmt;
use crate::scan::{
    find_arith_end, find_matching_param_brace, find_matching_paren, find_matching_paren_shell,
    is_ident_cont, is_ident_start, parse_ansi_c_quoted, skip_backtick, skip_single_quoted,
};
use brace_glob::{parse_extglob_alts, try_parse_brace, try_parse_char_class, try_parse_tilde};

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
    NoGlob,
    ArithDynamic,
}

/// Parses a raw Bash/POSIX word slice into a structured [`WordExpr`].
pub(crate) fn parse_word_expr(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::Normal)
}

/// Parses an assignment RHS (tilde and process substitution enabled, globbing and braces off).
pub(crate) fn parse_assign_rhs_word(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::AssignRhs)
}

/// Parses a word with quotes and expansions active, but globbing, braces, tilde, and
/// process substitution suppressed.
pub(crate) fn parse_word_no_glob(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::NoGlob)
}

/// Parses an arithmetic expression body containing `$` or `` ` `` for runtime expansion.
pub(crate) fn parse_arith_dynamic_word(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_word_expr_mode(raw, span, ctx, WordMode::ArithDynamic)
}

fn parse_word_expr_mode(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    mode: WordMode,
) -> Result<WordExpr, Diagnostic> {
    let is_bash = ctx.view.options.dialect != DialectId::Posix;
    let allow_glob = mode == WordMode::Normal;
    let allow_tilde_proc = matches!(mode, WordMode::Normal | WordMode::AssignRhs);
    let default_quoted = mode != WordMode::Normal;
    let mut parts: SmallVec<[WordPart; 4]> = SmallVec::new();
    let mut pos = 0usize;

    if allow_tilde_proc && raw.starts_with(b"~") {
        if let Some((tilde, consumed)) = try_parse_tilde(raw, mode == WordMode::AssignRhs) {
            parts.push(WordPart::Tilde(tilde));
            pos = consumed;
        }
    } else if allow_tilde_proc
        && is_bash
        && ctx.view.options.process_subst
        && matches!(raw.first(), Some(b'<' | b'>'))
        && raw.get(1) == Some(&b'(')
    {
        let dir = if raw[0] == b'<' {
            ProcSubstDir::ReadFrom
        } else {
            ProcSubstDir::WriteTo
        };
        let end = find_matching_paren_shell(raw, 1)
            .ok_or_else(|| Diagnostic::new(span, "unterminated process substitution"))?;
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
            b'<' | b'>'
                if allow_tilde_proc
                    && is_bash
                    && ctx.view.options.process_subst
                    && raw.get(pos + 1) == Some(&b'(') =>
            {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                let dir = if b == b'<' {
                    ProcSubstDir::ReadFrom
                } else {
                    ProcSubstDir::WriteTo
                };
                let end = find_matching_paren_shell(raw, pos + 1)
                    .ok_or_else(|| Diagnostic::new(span, "unterminated process substitution"))?;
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
            b':' if mode == WordMode::AssignRhs => {
                lit_buf.push(b':');
                pos += 1;
                if raw.get(pos) == Some(&b'~')
                    && let Some((tilde, consumed)) = try_parse_tilde(&raw[pos..], true)
                {
                    flush_lit(&mut lit_buf, default_quoted, &mut parts);
                    parts.push(WordPart::Tilde(tilde));
                    pos += consumed;
                }
            }
            b'\'' if mode != WordMode::ArithDynamic => {
                flush_lit(&mut lit_buf, default_quoted, &mut parts);
                let (bytes, next) = parse_single_quoted(raw, pos, span)?;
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
            b'{' if allow_glob && is_bash && !ctx.view.options.ignore_braces => {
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
                if allow_glob
                    && is_bash
                    && ctx.view.options.ksh_glob
                    && raw.get(pos + 1) == Some(&b'(') =>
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
                    pos = end + 1;
                    continue;
                }
                lit_buf.push(b);
                pos += 1;
            }
            b'*' if allow_glob => {
                flush_lit(&mut lit_buf, false, &mut parts);
                if is_bash && raw[pos..].starts_with(b"**") {
                    parts.push(WordPart::Glob(GlobPart::GlobStar));
                    pos += 2;
                } else {
                    parts.push(WordPart::Glob(GlobPart::Star));
                    pos += 1;
                }
            }
            b'?' if allow_glob => {
                flush_lit(&mut lit_buf, false, &mut parts);
                parts.push(WordPart::Glob(GlobPart::Question));
                pos += 1;
            }
            b'[' if allow_glob => {
                if let Some((cc, next)) = try_parse_char_class(raw, pos) {
                    flush_lit(&mut lit_buf, false, &mut parts);
                    parts.push(WordPart::Glob(cc));
                    pos = next;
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
pub(crate) fn parse_dquoted_param_subword(
    raw: &[u8],
    is_pattern: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_dquoted_param_subword_inner(raw, is_pattern, false, span, ctx)
}

/// Parses a replacement subword inside `"${var/pat/rep}"`, keeping unescaped `&` unquoted
/// while marking `\\` and `\&` so Bash 5.2+ `patsub_replacement` can distinguish them.
pub(crate) fn parse_dquoted_replace_subword(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    parse_dquoted_param_subword_inner(raw, false, true, span, ctx)
}

fn parse_dquoted_param_subword_inner(
    raw: &[u8],
    is_pattern: bool,
    is_replace: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordExpr, Diagnostic> {
    let lit_quoted = !is_pattern && !is_replace;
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
                let (bytes, next) = parse_single_quoted(raw, pos, span)?;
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
                if is_replace && raw.get(pos + 1) == Some(&b'\\') {
                    flush_lit(&mut lit_buf, false, &mut parts);
                    parts.push(WordPart::Literal {
                        bytes: SmallBytes::from_slice(b"\\"),
                        quoted: true,
                    });
                    pos += 2;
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
                let (part, next) = parse_dollar_part(raw, pos, true, span, ctx)?;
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

/// Parses an unquoted here-document body (expands `$`, `` ` ``, and `\$`/`\``/`\\`).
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
    span: Span,
) -> Result<(SmallBytes, usize), Diagnostic> {
    let Some(end) = skip_single_quoted(raw, start) else {
        return Err(Diagnostic::new(span, "unterminated single-quoted string"));
    };
    Ok((SmallBytes::from_slice(&raw[start + 1..end - 1]), end))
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

fn parse_dollar_part(
    raw: &[u8],
    pos: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(WordPart, usize), Diagnostic> {
    let is_bash = ctx.view.options.dialect != DialectId::Posix;
    match raw.get(pos + 1).copied() {
        Some(b'\'') if !in_double => {
            let (bytes, next) = parse_ansi_c_quoted(raw, pos, span)?;
            Ok((
                WordPart::Literal {
                    bytes,
                    quoted: true,
                },
                next,
            ))
        }
        Some(b'"') if !in_double && is_bash => {
            // Bash `$"..."` locale translation string behaves as double-quoted string.
            let (dq, next) = parse_double_quoted(raw, pos + 1, span, ctx)?;
            Ok((WordPart::DoubleQuoted(dq), next))
        }
        Some(b'{') => {
            let end = find_matching_param_brace(raw, pos + 1, in_double)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '${...}'"))?;
            let inner = &raw[pos + 2..end];
            // Bash 5.3 no-fork command substitution: `${ cmd; }`, `${\ncmd\n}`, `${| cmd; }`
            if is_bash && matches!(inner.first(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                let body =
                    parse_nested_stmt(inner, ctx.source_id, ctx.view, ctx.interner, ctx.unit)?;
                return Ok((
                    WordPart::CmdSubst {
                        body,
                        mode: CmdSubstMode::NoFork,
                    },
                    end + 1,
                ));
            }
            let param = parse_braced_param(inner, in_double, span, ctx)?;
            Ok((WordPart::Param(Box::new(param)), end + 1))
        }
        Some(b'(') if raw.get(pos + 2) == Some(&b'(') => {
            if let Some(end) = find_arith_end(raw, pos + 3) {
                let arith_id = parse_arith_deferred(&raw[pos + 3..end], span, ctx)?;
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
        Some(b) if is_ident_start(b) => {
            let mut end = pos + 1;
            while end < raw.len() && is_ident_cont(raw[end]) {
                end += 1;
            }
            // Bash/POSIX: unbraced `$var` NEVER attaches `[sub]` or `:mod`.
            let sym = ctx.interner.intern(&raw[pos + 1..end]);
            Ok((WordPart::Param(Box::new(ParamExpand::named(sym))), end))
        }
        Some(b'1'..=b'9') => {
            let n = u32::from(raw[pos + 1] - b'0');
            Ok((
                WordPart::Param(Box::new(ParamExpand {
                    target: ParamTarget::Positional(n),
                    subscript: None,
                    op: ParamOp::None,
                    zsh_flags: SmallVec::new(),
                    modifiers: SmallVec::new(),
                    split_override: None,
                    glob_override: None,
                    rc_expand_override: None,
                    exists_test: false,
                })),
                pos + 2,
            ))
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
            Ok((
                WordPart::Param(Box::new(ParamExpand {
                    target: ParamTarget::Special(sp),
                    subscript: None,
                    op: ParamOp::None,
                    zsh_flags: SmallVec::new(),
                    modifiers: SmallVec::new(),
                    split_override: None,
                    glob_override: None,
                    rc_expand_override: None,
                    exists_test: false,
                })),
                pos + 2,
            ))
        }
        _ => Ok((
            WordPart::Literal {
                bytes: SmallBytes::from_slice(b"$"),
                quoted: in_double,
            },
            pos + 1,
        )),
    }
}

fn parse_backtick_part(
    raw: &[u8],
    pos: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(WordPart, usize), Diagnostic> {
    let end = skip_backtick(raw, pos)
        .ok_or_else(|| Diagnostic::new(span, "unterminated backtick command substitution"))?;
    let inner_raw = &raw[pos + 1..end - 1];
    let mut unescaped = Vec::with_capacity(inner_raw.len());
    let mut i = 0usize;
    while i < inner_raw.len() {
        if inner_raw[i] == b'\\'
            && let Some(&next) = inner_raw.get(i + 1)
            && (matches!(next, b'$' | b'`' | b'\\') || (in_double && next == b'"'))
        {
            unescaped.push(next);
            i += 2;
            continue;
        }
        unescaped.push(inner_raw[i]);
        i += 1;
    }
    let body = parse_nested_stmt(&unescaped, ctx.source_id, ctx.view, ctx.interner, ctx.unit)?;
    Ok((
        WordPart::CmdSubst {
            body,
            mode: CmdSubstMode::Backtick,
        },
        end,
    ))
}
