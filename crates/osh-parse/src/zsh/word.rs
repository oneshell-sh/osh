//! What Zsh adds to the shared word syntax.

mod qualifiers;

use crate::scan::Scanner;
use crate::word::{self, ParsedPart, WordSyntax};
use crate::{Diagnostic, SourceText, SyntaxView};
use osh_core::{DialectId, Interner, SmallBytes, Span};
use osh_hir::{ArithId, GlobPart, HirUnit, ParamExpand, StmtId, TildePrefix, WordExpr};

pub(crate) use crate::word::{
    parse_backtick_part, parse_dollar_part, parse_word_expr, parse_word_no_glob,
};

use crate::zsh::lexer::scan_ident_end;
use crate::zsh::param::{
    attach_unbraced_subscripts, has_unbraced_zsh_prefixed_param, parse_braced_param_with_quote,
    parse_unbraced_zsh_prefixed_param,
};

pub(crate) const SCAN: Scanner = Zsh::SCAN;

pub(crate) type WordCtx<'view, 'b> = word::WordCtx<'view, 'b, Zsh>;

/// The word syntax of Zsh.
#[derive(Debug)]
pub(crate) enum Zsh {}

impl WordSyntax for Zsh {
    const ZSH: bool = true;

    fn parse_code(
        source: SourceText<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
        unit: &mut HirUnit,
    ) -> Result<StmtId, Diagnostic> {
        crate::zsh::parser::parse_nested_stmt(source, view, interner, unit)
    }

    fn parse_arith(
        source: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<ArithId, Diagnostic> {
        Ok(crate::zsh::arith::parse_arith_expr_deferred(
            source, span, ctx,
        ))
    }

    fn parse_strict_arith(
        source: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<ArithId, Diagnostic> {
        crate::zsh::arith::parse_arith_expr(source, span, ctx)
    }

    fn parse_assign_subscript(
        raw: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<WordExpr, Diagnostic> {
        crate::zsh::param::parse_subscript_word(raw, false, span, ctx)
    }

    fn parse_braced_param(
        body: &[u8],
        in_double: bool,
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<ParamExpand, Diagnostic> {
        parse_braced_param_with_quote(body, in_double, span, ctx)
    }

    fn name_end(raw: &[u8], start: usize, ctx: &WordCtx<'_, '_>) -> usize {
        scan_ident_end(raw, start, ctx.view.options.posix_identifiers)
    }

    fn parse_unbraced_suffix(
        param: ParamExpand,
        raw: &[u8],
        end: usize,
        in_double: bool,
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<(ParamExpand, usize), Diagnostic> {
        attach_unbraced_subscripts(param, raw, end, in_double, span, ctx)
    }

    fn parse_prefixed_param(
        raw: &[u8],
        dollar: usize,
        in_double: bool,
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Option<ParsedPart> {
        let options = ctx.view.options;
        has_unbraced_zsh_prefixed_param(
            raw,
            dollar + 1,
            options.dialect == DialectId::Posix,
            options.posix_identifiers,
        )
        .then(|| parse_unbraced_zsh_prefixed_param(raw, dollar + 1, in_double, span, ctx))
    }

    fn tilde_name(name: &[u8], ctx: &mut WordCtx<'_, '_>) -> TildePrefix {
        if name.contains(&b'-') {
            TildePrefix::NamedDir(ctx.interner.intern(name))
        } else {
            TildePrefix::User(SmallBytes::from_slice(name))
        }
    }

    /// Recognizes `<1-10>`, which can lack either number.
    fn glob_text_len(raw: &[u8], ctx: &WordCtx<'_, '_>) -> Option<usize> {
        if ctx.view.options.sh_glob {
            return None;
        }
        let digits = |bytes: &[u8]| bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        let after_low = raw.strip_prefix(b"<")?;
        let low = digits(after_low);
        let after_high = after_low[low..].strip_prefix(b"-")?;
        let high = digits(after_high);
        (after_high.get(high) == Some(&b'>')).then_some(low + high + 3)
    }

    fn parse_glob_qualifiers(body: &[u8], ctx: &WordCtx<'_, '_>) -> Option<GlobPart> {
        if ctx.view.options.sh_glob {
            return None;
        }
        qualifiers::parse(body).map(|q| GlobPart::ZshQualifiers(q.into_vec()))
    }
}
