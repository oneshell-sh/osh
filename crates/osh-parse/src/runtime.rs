//! Entry points that the frontends of all dialects share.

use osh_core::{Interner, SmallBytes, SourceId, Span, SyntaxOptions};
use osh_hir::{HirUnit, StmtId, WordId, WordPart};

use crate::context::{Diagnostic, DialectFrontend, SyntaxView};
use crate::cursor::{SourceCursor, SourceText};
use crate::word::{WordCtx, WordSyntax, parse_heredoc_word};

/// Completes `unit` with its root and the text that the cursor read since `start`.
pub fn finish_unit(unit: &mut HirUnit, root: StmtId, cursor: &mut SourceCursor<'_>, start: usize) {
    unit.source_byte_base = start as u32;
    unit.source_line_base = cursor.line_at_pos(start);
    let end = cursor.pos().max(start);
    unit.source = cursor.bytes().get(start..end).map(SmallBytes::from_slice);
    unit.set_root(root);
}

/// Parses all the commands of `source`.
///
/// # Errors
///
/// Returns the first syntax error.
pub fn parse_all<F: DialectFrontend + Default>(
    source: &[u8],
    source_id: SourceId,
    view: &SyntaxView<'_>,
    interner: &mut Interner,
) -> Result<Vec<HirUnit>, Diagnostic> {
    let frontend = F::default();
    let mut cursor = SourceCursor::new(source_id, source);
    std::iter::from_fn(|| {
        frontend
            .parse_next_unit(&mut cursor, view, interner)
            .transpose()
    })
    .collect()
}

/// Checks that `text` is a list of complete commands.
///
/// # Errors
///
/// Returns the message of the first syntax error.
pub fn check_commands<F: DialectFrontend + Default>(
    interner: &mut Interner,
    options: &SyntaxOptions,
    text: &[u8],
) -> Result<(), String> {
    let view = SyntaxView::with_options(options);
    parse_all::<F>(text, SourceId(0), &view, interner)
        .map(|_| ())
        .map_err(|diag| diag.message)
}

/// Parses `text` like a here-document, for values whose expansions have yet to be done.
///
/// # Errors
///
/// Returns the message of a syntax error in an expansion.
pub fn parse_text<S: WordSyntax>(
    interner: &mut Interner,
    options: &SyntaxOptions,
    text: &[u8],
    quoted: bool,
) -> Result<(HirUnit, WordId), String> {
    parse_standalone(
        interner,
        options,
        text,
        |span, ctx: &mut WordCtx<'_, '_, S>| {
            let mut word = parse_heredoc_word(text, span, ctx)?;
            if quoted {
                let parts = std::mem::take(&mut word.parts).into_vec();
                word.parts.push(WordPart::DoubleQuoted(parts));
            }
            Ok(ctx.unit.alloc_word(word, span))
        },
    )
}

/// Parses `text` with `parse` into a unit of its own.
///
/// # Errors
///
/// Returns the message of the syntax error that `parse` finds.
pub fn parse_standalone<S: WordSyntax, T>(
    interner: &mut Interner,
    options: &SyntaxOptions,
    text: &[u8],
    parse: impl FnOnce(Span, &mut WordCtx<'_, '_, S>) -> Result<T, Diagnostic>,
) -> Result<(HirUnit, T), String> {
    let view = SyntaxView::with_options(options);
    let mut unit = HirUnit::new(options.dialect);
    let span = Span::new(SourceId(0), 0, text.len() as u32);
    let mut ctx = WordCtx::new(
        SourceText::whole(SourceId(0), text),
        &view,
        interner,
        &mut unit,
    );
    let parsed = parse(span, &mut ctx).map_err(|diag| diag.message)?;
    Ok((unit, parsed))
}
