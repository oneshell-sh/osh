//! What Bash and POSIX shells add to the shared word syntax.

use crate::scan::{Scanner, is_ident_cont, is_ident_start};
use crate::word::{self, WordSyntax};
use crate::{Diagnostic, HereDocQueue, SourceText, SyntaxView};
use osh_core::{Interner, Span};
use osh_hir::{ArithId, HirUnit, ParamExpand, StmtId};

pub(crate) use crate::word::{parse_arith_dynamic_word, parse_word_no_glob};

pub(crate) const SCAN: Scanner = Bash::SCAN;

pub(crate) type WordCtx<'view, 'b> = word::WordCtx<'view, 'b, Bash>;

/// The word syntax of Bash, and of POSIX shells if the options select them.
#[derive(Debug)]
pub(crate) enum Bash {}

impl WordSyntax for Bash {
    const ZSH: bool = false;

    fn parse_code(
        source: SourceText<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
        unit: &mut HirUnit,
    ) -> Result<StmtId, Diagnostic> {
        crate::bash::parser::parse_nested_stmt(source, view, interner, unit, None)
    }

    fn parse_code_with_heredocs(
        source: SourceText<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
        unit: &mut HirUnit,
        heredocs: Option<&mut HereDocQueue>,
    ) -> Result<StmtId, Diagnostic> {
        crate::bash::parser::parse_nested_stmt(source, view, interner, unit, heredocs)
    }

    fn parse_arith(
        source: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<ArithId, Diagnostic> {
        crate::bash::arith::parse_arith_deferred(source, span, ctx)
    }

    fn parse_strict_arith(
        source: &[u8],
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<ArithId, Diagnostic> {
        crate::bash::arith::parse_arith_expr(source, span, ctx)
    }

    fn parse_braced_param(
        body: &[u8],
        in_double: bool,
        span: Span,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<ParamExpand, Diagnostic> {
        crate::bash::param::parse_braced_param(body, in_double, span, ctx)
    }

    fn name_end(raw: &[u8], start: usize, _ctx: &WordCtx<'_, '_>) -> usize {
        if !raw.get(start).copied().is_some_and(is_ident_start) {
            return start;
        }
        let name = raw[start..].iter().take_while(|&&b| is_ident_cont(b));
        start + name.count()
    }
}
