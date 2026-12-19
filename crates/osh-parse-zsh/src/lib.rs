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
pub mod lexer;
pub mod param;
pub mod parser;
pub mod word;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_w5a;

use osh_core::{DialectId, Interner, SourceId, SyntaxOptions};
use osh_frontend::grammar::Grammar;
use osh_frontend::runtime::{self, finish_unit};
use osh_frontend::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::{ArithId, HirUnit, RuntimeParser, VarRef};

use crate::parser::ZshParser;
use crate::word::Zsh;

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
        let start = cursor.pos();
        let mut unit = HirUnit::new(DialectId::Zsh);
        let root = ZshParser::new(cursor, *view, interner, &mut unit)
            .parse_top_unit()
            .map_err(|diag| diag.located_in(cursor.bytes()))?;
        let Some(root) = root else {
            return Ok(None);
        };
        finish_unit(&mut unit, root, cursor, start);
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
    runtime::parse_all::<ZshFrontend>(source, source_id, view, interner)
}

/// Parses an arithmetic expression whose expansions have been done.
///
/// # Errors
///
/// Returns an error message when `input` is not a valid arithmetic expression.
pub fn parse_arith_str(
    interner: &mut Interner,
    options: &SyntaxOptions,
    input: &[u8],
) -> Result<(HirUnit, ArithId), String> {
    runtime::parse_standalone(interner, options, input, |span, ctx| {
        arith::parse_arith_expr_mode(input, span, ctx, false)
    })
}

/// Runtime parsing in the Zsh dialect.
pub const RUNTIME_PARSER: RuntimeParser = RuntimeParser {
    arith: parse_arith_str,
    var_ref: parse_var_ref,
    text: runtime::parse_text::<Zsh>,
    commands: runtime::check_commands::<ZshFrontend>,
};

/// Parses the parameter reference at the start of `text`, ignoring whatever follows it.
///
/// # Errors
///
/// Returns an error message if a subscript is not closed or is malformed.
pub fn parse_var_ref(
    interner: &mut Interner,
    options: &SyntaxOptions,
    text: &[u8],
) -> Result<Option<VarRef>, String> {
    let (unit, parsed) = runtime::parse_standalone(interner, options, text, |span, ctx| {
        param::parse_var_ref(text, span, ctx)
    })?;
    Ok(parsed.map(|(param, len)| VarRef { unit, param, len }))
}
