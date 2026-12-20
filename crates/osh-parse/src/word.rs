//! The structured parser for words, which all dialects share.
//!
//! [`WordSyntax`] holds what a dialect adds. Everything that the dialects have in common is here
//! once: quotes, globs, braces, here-document bodies and the operators of `${...}`.

mod ansi_c;
mod builder;
mod dollar;
mod glob;
mod param;

use std::fmt;
use std::marker::PhantomData;

use osh_core::{DialectId, Interner, SmallBytes, Span};
use osh_hir::{
    ArithId, BraceExpr, GlobPart, HirUnit, ParamExpand, ProcSubstDir, Reworded, StmtId,
    TildePrefix, WordExpr, WordId, WordPart,
};
use smallvec::smallvec;

use crate::context::{Diagnostic, DiagnosticDetail, DiagnosticKind, HereDocQueue, SyntaxView};
use crate::cursor::SourceText;
use crate::scan::{MultibyteEncoding, Scanner, is_plain};
use crate::token::{Token, TokenKind};

pub use ansi_c::unquote_heredoc_delimiter;
use builder::WordBuilder;
pub use dollar::{parse_backtick_part, parse_dollar_part, special_param};
#[cfg(test)]
pub(crate) use glob::{expand_bash_brace_items, try_expand_cross_quote_brace};
pub use param::{
    alloc_pattern_subword, alloc_subword, bad_subst_param, is_param_start,
    parse_dquoted_param_subword, parse_param_name, parse_param_op,
};

/// The source context and the unit that receives what a word contains.
pub struct WordCtx<'view, 'b, S> {
    source: SourceText<'b>,
    /// The index in the source after the last code that was found there.
    searched: usize,
    in_heredoc: bool,
    mb: Option<MultibyteEncoding>,
    pub view: SyntaxView<'view>,
    pub interner: &'b mut Interner,
    pub unit: &'b mut HirUnit,
    heredocs: Option<&'b mut HereDocQueue>,
    syntax: PhantomData<S>,
}

impl<'view, 'b, S: WordSyntax> WordCtx<'view, 'b, S> {
    /// Creates a context that allocates nested nodes in `unit`.
    pub const fn new(
        source: SourceText<'b>,
        view: &SyntaxView<'view>,
        interner: &'b mut Interner,
        unit: &'b mut HirUnit,
    ) -> Self {
        Self {
            source,
            searched: 0,
            in_heredoc: false,
            mb: None,
            view: *view,
            interner,
            unit,
            heredocs: None,
            syntax: PhantomData,
        }
    }

    fn multibyte(&mut self) -> MultibyteEncoding {
        *self.mb.get_or_insert_with(MultibyteEncoding::from_env)
    }

    #[cfg(test)]
    pub(crate) const fn set_multibyte(&mut self, mb: MultibyteEncoding) {
        self.mb = Some(mb);
    }

    /// Creates a context that forwards undrained nested here-documents to `heredocs`.
    pub const fn with_heredocs(
        source: SourceText<'b>,
        view: &SyntaxView<'view>,
        interner: &'b mut Interner,
        unit: &'b mut HirUnit,
        heredocs: &'b mut HereDocQueue,
    ) -> Self {
        Self {
            heredocs: Some(heredocs),
            ..Self::new(source, view, interner, unit)
        }
    }

    /// Returns `false` for a POSIX shell, which has none of the extensions.
    fn has_extensions(&self) -> bool {
        S::ZSH || self.view.options.dialect != DialectId::Posix
    }

    /// Adds a word to the unit, with its text `raw` if the source at `span` says something else.
    pub fn add_word(&mut self, word: WordExpr, raw: &[u8], span: Span) -> WordId {
        let id = self.unit.alloc_word(word, span);
        if self.source.locate(span).is_none_or(|(_, text)| text != raw) {
            self.unit.record_text(id, raw);
        }
        id
    }

    /// Finds where `code`, a part of the word at `span`, is in the source.
    fn locate_code<'c>(&mut self, code: &'c [u8], span: Span) -> SourceText<'c> {
        let (code, searched) = self.source.nested(code, span, self.searched);
        self.searched = searched;
        code
    }

    /// Parses shell code that is a part of the word at `span`.
    fn parse_code(&mut self, code: &[u8], span: Span) -> Result<StmtId, Diagnostic> {
        let code = self.locate_code(code, span);
        S::parse_code(code, &self.view, self.interner, self.unit)
    }

    /// Parses the code in the parentheses of a substitution, which Bash prints in its own style.
    fn parse_paren_code(&mut self, code: &[u8], span: Span) -> Result<StmtId, Diagnostic> {
        let code = self.locate_code(code, span);
        let disable_aliases = !S::ZSH
            && self.view.options.posix_aliases
            && self.view.options.alias_mode != osh_core::AliasMode::Disabled;
        let disabled_opts;
        let view = if disable_aliases {
            disabled_opts = osh_core::SyntaxOptions {
                alias_mode: osh_core::AliasMode::Disabled,
                ..*self.view.options
            };
            SyntaxView::new(&disabled_opts, self.view.aliases)
        } else {
            self.view
        };
        let body = S::parse_code_with_heredocs(
            code,
            &view,
            self.interner,
            self.unit,
            self.heredocs.as_deref_mut(),
        )
        .map_err(|mut diag| {
            if !S::ZSH {
                if let Some(code_span) = code.span_in_source()
                    && diag.span.start >= code_span.end
                    && !matches!(diag.kind, DiagnosticKind::Unclosed(_))
                {
                    diag.span = Span::new(code_span.source, code_span.end, code_span.end + 1);
                    diag.kind = DiagnosticKind::Invalid;
                } else if matches!(diag.detail, DiagnosticDetail::None) {
                    diag.detail = DiagnosticDetail::WhileLookingFor(b')');
                }
            }
            diag
        })?;
        self.reword(Reworded::Code(body), code);
        Ok(body)
    }

    /// Records that Bash prints `part` in place of `text`.
    fn reword(&mut self, part: Reworded, text: SourceText<'_>) {
        if !S::ZSH
            && let Some(span) = text.span_in_source()
        {
            self.unit.reworded.push((part, span));
        }
    }
}

impl<S> fmt::Debug for WordCtx<'_, '_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WordCtx")
            .field("source", &self.source)
            .field("view", &self.view)
            .finish_non_exhaustive()
    }
}

/// A part and the index after its source text.
pub type ParsedPart = Result<(WordPart, usize), Diagnostic>;

/// Returns the error for a token that cannot be here.
///
/// Zsh only names the token. Other dialects make their text of the span.
pub fn unexpected<S: WordSyntax>(token: &Token, message: impl Into<String>) -> Diagnostic {
    if S::ZSH && token.kind != TokenKind::Eof {
        let message = format!("parse error near `{}'", token.display());
        Diagnostic::new(token.span, message)
    } else {
        Diagnostic::new(token.span, message)
    }
}

/// What a dialect adds to the shared word syntax.
pub trait WordSyntax: Sized {
    /// Selects the rules of Zsh. The other dialects follow Bash.
    const ZSH: bool;
    const SCAN: Scanner = if Self::ZSH {
        Scanner::ZSH
    } else {
        Scanner::BASH
    };

    /// Parses shell code, such as the body of `$(...)`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the code is malformed.
    fn parse_code(
        source: SourceText<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
        unit: &mut HirUnit,
    ) -> Result<StmtId, Diagnostic>;

    /// Parses nested shell code, optionally forwarding undrained here-documents to an outer queue.
    fn parse_code_with_heredocs(
        source: SourceText<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
        unit: &mut HirUnit,
        _heredocs: Option<&mut HereDocQueue>,
    ) -> Result<StmtId, Diagnostic> {
        Self::parse_code(source, view, interner, unit)
    }

    /// Parses the expression of `$((...))` or `$[...]`. A syntax error appears when it is evaluated.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in the expression is malformed.
    fn parse_arith(
        source: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<ArithId, Diagnostic>;

    /// Parses an arithmetic expression, whose syntax errors are errors here.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the expression is malformed.
    fn parse_strict_arith(
        source: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<ArithId, Diagnostic>;

    /// Parses the subscript of an element that is assigned to.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in the subscript is malformed.
    fn parse_assign_subscript(
        raw: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<WordExpr, Diagnostic> {
        parse_word_no_glob(raw, span, ctx)
    }

    /// Parses what is between `${` and `}`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the body is malformed.
    fn parse_braced_param(
        body: &[u8],
        in_double: bool,
        span: Span,
        ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<ParamExpand, Diagnostic>;

    /// Returns the index after the name that starts at `start`, or `start` if there is none.
    fn name_end(raw: &[u8], start: usize, ctx: &WordCtx<'_, '_, Self>) -> usize;

    /// Parses the subscripts and modifiers that follow `$name` without braces.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a subscript is malformed.
    fn parse_unbraced_suffix(
        param: ParamExpand,
        _raw: &[u8],
        end: usize,
        _in_double: bool,
        _span: Span,
        _ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Result<(ParamExpand, usize), Diagnostic> {
        Ok((param, end))
    }

    /// Parses an expansion without braces that has an operator before its name, such as `$+name`.
    ///
    /// Returns `None` if the text after the `$` at `dollar` is not one.
    fn parse_prefixed_param(
        _raw: &[u8],
        _dollar: usize,
        _in_double: bool,
        _span: Span,
        _ctx: &mut WordCtx<'_, '_, Self>,
    ) -> Option<ParsedPart> {
        None
    }

    /// Recognizes the text after `~`, where `name` has only name characters and `-` or `.`.
    fn tilde_name(name: &[u8], _ctx: &mut WordCtx<'_, '_, Self>) -> TildePrefix {
        TildePrefix::User(SmallBytes::from_slice(name))
    }

    /// Returns the length of a glob operator at the start of `raw` that stays source text.
    fn glob_text_len(_raw: &[u8], _ctx: &WordCtx<'_, '_, Self>) -> Option<usize> {
        None
    }

    /// Parses the text in the parentheses that end a glob as qualifiers.
    fn parse_glob_qualifiers(_body: &[u8], _ctx: &WordCtx<'_, '_, Self>) -> Option<GlobPart> {
        None
    }
}

/// Which expansions a word has, apart from those that start with `$` or `` ` ``.
#[derive(Copy, Clone, Eq, PartialEq)]
enum WordMode {
    /// Everything.
    Normal,
    /// A conditional word inside `[[ ... ]]`: globs and process substitutions, except inside `[...]`.
    Cond,
    /// The value of an assignment: no globs and no braces.
    AssignRhs,
    /// A pattern: no tildes and no process substitutions.
    Pattern,
    /// Only quotes.
    NoGlob,
    /// An arithmetic expression: only double quotes and backslashes.
    Arith,
}

/// Parses a command word.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if a quote or an expansion in the word is malformed.
pub fn parse_word_expr<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    parse_word(raw, span, ctx, WordMode::Normal)
}

/// Parses a word inside `[[ ... ]]`, treating `<(...)`/`>(...)` inside `[...]` as literal text.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if a quote or an expansion in the word is malformed.
pub fn parse_cond_word<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    parse_word(raw, span, ctx, WordMode::Cond)
}

/// Parses the value of an assignment, which has no globs and no braces.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if a quote or an expansion in the word is malformed.
pub fn parse_assign_rhs_word<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    parse_word(raw, span, ctx, WordMode::AssignRhs)
}

/// Parses a pattern, such as that of `${x#pattern}`.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if a quote or an expansion in the word is malformed.
pub fn parse_word_pattern<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    // Bash expands tildes and process substitutions in a pattern as well.
    let mode = if S::ZSH {
        WordMode::Pattern
    } else {
        WordMode::Normal
    };
    parse_word(raw, span, ctx, mode)
}

/// Parses a word that has only quotes and expansions, such as a subscript.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if a quote or an expansion in the word is malformed.
pub fn parse_word_no_glob<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    parse_word(raw, span, ctx, WordMode::NoGlob)
}

/// Parses the expansions in an arithmetic expression.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if a quote or an expansion in the expression is malformed.
pub fn parse_arith_dynamic_word<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    parse_word(raw, span, ctx, WordMode::Arith)
}

fn parse_word<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
    mode: WordMode,
) -> Result<WordExpr, Diagnostic> {
    let options = ctx.view.options;
    let globs = matches!(mode, WordMode::Normal | WordMode::Cond | WordMode::Pattern);
    if !raw.is_empty() && raw.iter().all(|&b| is_plain(b)) {
        return Ok(WordExpr::literal(raw, !globs));
    }
    if mode == WordMode::Normal
        && !S::ZSH
        && !options.ignore_braces
        && ctx.has_extensions()
        && raw.contains(&b'"')
        && raw.contains(&b'{')
        && raw.contains(&b'}')
        && raw.windows(2).any(|w| w == b"${")
        && let Some(branches) = glob::try_expand_cross_quote_brace(raw)
    {
        let mut word_ids: smallvec::SmallVec<[WordId; 4]> =
            smallvec::SmallVec::with_capacity(branches.len());
        for branch in branches {
            let w = parse_word_expr(&branch, span, ctx)?;
            word_ids.push(ctx.unit.alloc_word(w, span));
        }
        return Ok(WordExpr {
            parts: smallvec![WordPart::Brace(Box::new(BraceExpr::Alternation(word_ids)))],
            concat_override: None,
        });
    }
    let has_files = matches!(
        mode,
        WordMode::Normal | WordMode::Cond | WordMode::AssignRhs
    );
    let mut out = WordBuilder::new(!globs);
    // `name=` gives the rest of a word the tildes of an assignment.
    let assigns = mode == WordMode::AssignRhs;
    let mut tilde_allowed = has_files;
    let mut saw_glob = false;
    // Glob operators before this index are members of a bracket expression.
    let mut bracket_end = 0usize;
    let mut pos = 0usize;

    let mb = ctx.multibyte();
    while pos < raw.len() {
        let b = raw[pos];
        if mb != MultibyteEncoding::None && b >= 0x80 {
            let n = mb.char_len(raw, pos);
            if n > 1 {
                out.bytes(&raw[pos..pos + n]);
                pos += n;
                continue;
            }
        }
        let next = raw.get(pos + 1).copied();
        let globs_here = globs && pos >= bracket_end;
        if std::mem::take(&mut tilde_allowed)
            && b == b'~'
            && let Some((tilde, len)) = glob::parse_tilde(&raw[pos..], assigns, ctx)
        {
            out.push(WordPart::Tilde(tilde));
            pos += len;
            continue;
        }
        match b {
            b'<' | b'>' | b'='
                if has_files
                    && !(mode == WordMode::Cond && pos < bracket_end)
                    && next == Some(b'(')
                    && (b != b'=' || (S::ZSH && pos == 0))
                    && ctx.has_extensions()
                    && options.process_subst =>
            {
                let end = S::SCAN
                    .find_matching_paren_shell(raw, pos + 1)
                    .ok_or_else(|| {
                        let text = format!("unterminated `{}(...)'", char::from(b));
                        Diagnostic::unclosed(span, b')', text)
                    })?;
                let body = ctx.parse_paren_code(&raw[pos + 2..end], span)?;
                let dir = match b {
                    b'<' => ProcSubstDir::ReadFrom,
                    b'>' => ProcSubstDir::WriteTo,
                    _ => ProcSubstDir::TempFile,
                };
                out.push(WordPart::ProcSubst { dir, body });
                pos = end + 1;
            }
            b'\'' if mode != WordMode::Arith => {
                let (bytes, end) = parse_single_quoted(raw, pos, options.rc_quotes, span)?;
                out.push_quoted(bytes);
                pos = end;
            }
            b'"' => {
                let (parts, end) = parse_double_quoted(raw, pos, span, ctx)?;
                out.push(WordPart::DoubleQuoted(parts));
                pos = end;
            }
            b'\\' => {
                if let Some(escaped) = next {
                    let n = if mb != MultibyteEncoding::None && escaped >= 0x80 {
                        mb.char_len(raw, pos + 1)
                    } else {
                        1
                    };
                    out.push_quoted(SmallBytes::from_slice(&raw[pos + 1..pos + 1 + n]));
                    pos += 1 + n;
                } else {
                    if !S::ZSH {
                        out.push_quoted(SmallBytes::from_slice(b"\\"));
                    }
                    pos += 2;
                }
            }
            b'$' => {
                let (part, end) = parse_dollar_part(raw, pos, false, span, ctx)?;
                out.push(part);
                pos = end;
            }
            b'`' => {
                let (part, end) = parse_backtick_part(raw, pos, false, span, ctx)?;
                out.push(part);
                pos = end;
            }
            b'{' if globs && ctx.has_extensions() && !options.ignore_braces => {
                if let Some((brace, end)) = glob::parse_brace(raw, pos, span, ctx)? {
                    out.push(WordPart::Brace(Box::new(brace)));
                    pos = end;
                } else {
                    out.byte(b);
                    pos += 1;
                }
            }
            b'?' | b'*' | b'+' | b'@' | b'!'
                if globs_here
                    && next == Some(b'(')
                    && options.ksh_glob
                    && ctx.has_extensions()
                    && let Some(end) = S::SCAN.find_matching_paren(raw, pos + 1) =>
            {
                out.push(glob::parse_extglob(b, &raw[pos + 2..end], span, ctx)?);
                saw_glob = true;
                pos = end + 1;
            }
            b'*' if globs_here => {
                let stars = raw[pos..].iter().take_while(|&&b| b == b'*').count();
                let (part, len) = match stars {
                    3.. if S::ZSH => (GlobPart::GlobStarFollow, 3),
                    2.. if ctx.has_extensions() => (GlobPart::GlobStar, 2),
                    _ => (GlobPart::Star, 1),
                };
                out.push(WordPart::Glob(part));
                saw_glob = true;
                pos += len;
            }
            b'?' if globs_here => {
                out.push(WordPart::Glob(GlobPart::Question));
                saw_glob = true;
                pos += 1;
            }
            b'[' if globs_here => {
                if let Some(end) = S::SCAN.find_bracket_expr_end(raw, pos) {
                    bracket_end = end;
                    saw_glob = true;
                }
                out.byte(b);
                pos += 1;
            }
            b'(' if globs_here
                && saw_glob
                && S::SCAN.find_matching_paren(raw, pos) == Some(raw.len() - 1)
                && let Some(part) = S::parse_glob_qualifiers(&raw[pos + 1..raw.len() - 1], ctx) =>
            {
                out.push(WordPart::Glob(part));
                pos = raw.len();
            }
            b'<' if globs_here && let Some(len) = S::glob_text_len(&raw[pos..], ctx) => {
                out.bytes(&raw[pos..pos + len]);
                saw_glob = true;
                pos += len;
            }
            _ => {
                tilde_allowed |= b == b':' && assigns;
                out.byte(b);
                pos += 1;
            }
        }
    }
    Ok(out.into_word())
}

/// Parses text that has expansions but no quotes, such as the body of a here-document.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if an expansion in the text is malformed.
pub fn parse_heredoc_word<S: WordSyntax>(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    let mut out = WordBuilder::new(true);
    let prev = std::mem::replace(&mut ctx.in_heredoc, true);
    let res = parse_quoted_text(raw, 0, None, &mut out, span, ctx);
    ctx.in_heredoc = prev;
    res?;
    Ok(out.into_word())
}

pub(super) fn parse_double_quoted<S: WordSyntax>(
    raw: &[u8],
    open: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<(Vec<WordPart>, usize), Diagnostic> {
    let mut out = WordBuilder::new(true);
    let end = parse_quoted_text(raw, open + 1, Some(b'"'), &mut out, span, ctx)?;
    Ok((out.into_parts().into_vec(), end))
}

/// Parses text in which only `$`, `` ` `` and `\` are special, up to `close` or the end.
fn parse_quoted_text<S: WordSyntax>(
    raw: &[u8],
    mut pos: usize,
    close: Option<u8>,
    out: &mut WordBuilder,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<usize, Diagnostic> {
    let mb = ctx.multibyte();
    while pos < raw.len() {
        if mb != MultibyteEncoding::None && raw[pos] >= 0x80 {
            let n = mb.char_len(raw, pos);
            if n > 1 {
                out.bytes(&raw[pos..pos + n]);
                pos += n;
                continue;
            }
        }
        match raw[pos] {
            b'\\' => match raw.get(pos + 1) {
                Some(b'\n') => pos += 2,
                Some(&b) if matches!(b, b'$' | b'`' | b'\\') || Some(b) == close => {
                    out.byte(b);
                    pos += 2;
                }
                _ => {
                    out.byte(b'\\');
                    pos += 1;
                }
            },
            b'$' => match parse_dollar_part(raw, pos, true, span, ctx) {
                Ok((part, end)) => {
                    out.push(part);
                    pos = end;
                }
                Err(diag)
                    if !S::ZSH
                        && ctx.in_heredoc
                        && matches!(diag.kind, DiagnosticKind::Unclosed(_)) =>
                {
                    let bad = bad_subst_param(SmallBytes::from(diag.message), ctx.interner);
                    out.push(WordPart::Param(Box::new(bad)));
                    pos = raw.len();
                }
                Err(diag) => return Err(diag),
            },
            b'`' => {
                let (part, end) = parse_backtick_part(raw, pos, close.is_some(), span, ctx)?;
                out.push(part);
                pos = end;
            }
            b if Some(b) == close => return Ok(pos + 1),
            b => {
                out.byte(b);
                pos += 1;
            }
        }
    }
    if close.is_some() {
        return Err(Diagnostic::unclosed(
            span,
            b'"',
            "unterminated double-quoted string",
        ));
    }
    Ok(pos)
}

pub(super) fn parse_single_quoted(
    raw: &[u8],
    open: usize,
    rc_quotes: bool,
    span: Span,
) -> Result<(SmallBytes, usize), Diagnostic> {
    let mut text = Vec::new();
    let mut start = open;
    while let Some(end) = crate::scan::skip_single_quoted(raw, start) {
        text.extend_from_slice(&raw[start + 1..end - 1]);
        if !rc_quotes || raw.get(end) != Some(&b'\'') {
            return Ok((SmallBytes::from(text), end));
        }
        // `''` is a quote.
        text.push(b'\'');
        start = end;
    }
    Err(Diagnostic::unclosed(
        span,
        b'\'',
        "unterminated single-quoted string",
    ))
}
