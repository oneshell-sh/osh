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

use osh_core::{DialectId, Interner, SourceId};
use osh_frontend::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::HirUnit;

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
        let mut unit = HirUnit::new(DialectId::Zsh);
        let root = {
            let mut parser = ZshParser::new(cursor, *view, interner, &mut unit);
            parser.parse_top_unit()?
        };
        let Some(root_id) = root else {
            return Ok(None);
        };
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
