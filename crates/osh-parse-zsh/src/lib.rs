#![forbid(unsafe_code)]

//! Zsh 5.9+ lexer and recursive-descent parser lowering directly into verified [`osh_hir::HirUnit`].
//!
//! # Examples
//!
//! ```
//! use osh_core::{Interner, SourceId, SyntaxOptions};
//! use osh_frontend::SyntaxView;
//! use osh_hir::verify_hir;
//! use osh_parse_zsh::parse_zsh_all;
//!
//! let mut interner = Interner::new();
//! let opts = SyntaxOptions::default();
//! let view = SyntaxView::with_options(&opts);
//! let units = parse_zsh_all(b"(( i += 1 ))\nprint ${s#foo}\n", SourceId(0), &view, &mut interner)?;
//! assert_eq!(units.len(), 2);
//! for u in &units {
//!     assert_eq!(verify_hir(u), Ok(()));
//! }
//! # Ok::<(), osh_frontend::Diagnostic>(())
//! ```

pub mod arith;
pub mod compound;
pub mod cond;
pub mod lexer;
pub mod param;
pub mod parser;
pub mod redir;
pub mod word;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_w5a;

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span, SyntaxOptions};
use osh_frontend::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{ArithId, HirUnit, RuntimeParser, VarRef, WordId, WordPart};

use crate::parser::ZshParser;

/// Stateless Zsh dialect frontend implementing [`DialectFrontend`].
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct ZshFrontend;

impl ZshFrontend {
    /// Creates a new [`ZshFrontend`] instance.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl DialectFrontend for ZshFrontend {
    fn parse_next_unit(
        &self,
        cursor: &mut SourceCursor<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
    ) -> Result<Option<HirUnit>, Diagnostic> {
        let start_pos = cursor.pos();
        let mut unit = HirUnit::new(DialectId::Zsh);
        let root = {
            let mut parser = ZshParser::new(cursor, *view, interner, &mut unit);
            parser.parse_top_unit()
        };
        let root = root.map_err(|diag| diag.located_in(cursor.bytes()))?;
        let Some(root_id) = root else {
            return Ok(None);
        };
        let end_pos = cursor.pos().max(start_pos);
        let line_base = cursor.line_at_pos(start_pos);
        let full_bytes = cursor.bytes();
        unit.source_byte_base = start_pos as u32;
        unit.source_line_base = line_base;
        let slice_end = end_pos.min(full_bytes.len());
        let slice_start = start_pos.min(slice_end);
        let slice = &full_bytes[slice_start..slice_end];
        unit.source = Some(SmallBytes::from_slice(slice));
        unit.set_root(root_id);
        Ok(Some(unit))
    }
}

/// Parses all top-level command units from `source` using [`ZshFrontend`].
///
/// # Errors
///
/// Returns [`Diagnostic`] on the first lexical or grammatical error encountered.
pub fn parse_zsh_all(
    source: &[u8],
    source_id: SourceId,
    view: &SyntaxView<'_>,
    interner: &mut Interner,
) -> Result<Vec<HirUnit>, Diagnostic> {
    let frontend = ZshFrontend::new();
    let mut cursor = SourceCursor::new(source_id, source);
    let mut units = Vec::new();
    while let Some(unit) = frontend.parse_next_unit(&mut cursor, view, interner)? {
        units.push(unit);
    }
    Ok(units)
}

/// Parses an already-expanded Zsh arithmetic expression string into a standalone [`HirUnit`].
///
/// # Errors
///
/// Returns an error message when `input` is not a valid arithmetic expression.
pub fn parse_arith_str(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    input: &[u8],
) -> Result<(HirUnit, ArithId), String> {
    let view = SyntaxView::with_options(opts);
    let mut unit = HirUnit::new(opts.dialect);
    let span = Span::new(SourceId(0), 0, input.len() as u32);
    let mut wctx = word::WordCtx {
        source_id: SourceId(0),
        view: &view,
        interner,
        unit: &mut unit,
    };
    let aid = arith::parse_arith_expr_mode(input, span, &mut wctx, false).map_err(|d| d.message)?;
    Ok((unit, aid))
}

/// Runtime parsing in the Zsh dialect.
pub const RUNTIME_PARSER: RuntimeParser = RuntimeParser {
    arith: parse_arith_str,
    var_ref: parse_var_ref,
    text: parse_text,
    commands: check_commands,
};

/// Checks that `text` is a list of complete commands.
///
/// # Errors
///
/// Returns the first syntax error.
pub fn check_commands(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    text: &[u8],
) -> Result<(), String> {
    let view = SyntaxView::with_options(opts);
    let mut cursor = SourceCursor::new(SourceId(0), text);
    loop {
        match ZshFrontend::new().parse_next_unit(&mut cursor, &view, interner) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(diag) => return Err(diag.message),
        }
    }
}

/// Parses the parameter reference at the start of `text`, ignoring whatever follows it.
///
/// # Errors
///
/// Returns an error message if a subscript is not closed or is malformed.
pub fn parse_var_ref(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    text: &[u8],
) -> Result<Option<VarRef>, String> {
    let view = SyntaxView::with_options(opts);
    let mut unit = HirUnit::new(opts.dialect);
    let mut wctx = word::WordCtx {
        source_id: SourceId(0),
        view: &view,
        interner,
        unit: &mut unit,
    };
    let span = Span::new(SourceId(0), 0, text.len() as u32);
    let parsed = param::parse_var_ref(text, span, &mut wctx).map_err(|d| d.message)?;
    Ok(parsed.map(|(param, len)| VarRef { unit, param, len }))
}

/// Parses `text` like a here-document, for values whose expansions have yet to be done.
///
/// # Errors
///
/// Returns an error message if an expansion in `text` is malformed.
pub fn parse_text(
    interner: &mut Interner,
    opts: &SyntaxOptions,
    text: &[u8],
    quoted: bool,
) -> Result<(HirUnit, WordId), String> {
    let view = SyntaxView::with_options(opts);
    let mut unit = HirUnit::new(opts.dialect);
    let mut wctx = word::WordCtx {
        source_id: SourceId(0),
        view: &view,
        interner,
        unit: &mut unit,
    };
    let span = Span::new(SourceId(0), 0, text.len() as u32);
    let mut word = word::parse_heredoc_word(text, span, &mut wctx).map_err(|d| d.message)?;
    if quoted {
        let parts = std::mem::take(&mut word.parts).into_vec();
        word.parts.push(WordPart::DoubleQuoted(parts));
    }
    let id = unit.alloc_word(word, span);
    Ok((unit, id))
}
