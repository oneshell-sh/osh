//! Multi-dialect frontend dispatcher selecting [`ZshFrontend`] or [`BashFrontend`].

use osh_core::{DialectId, Interner};
use osh_hir::{HirUnit, RuntimeParser};
use osh_parse::bash::BashFrontend;
use osh_parse::zsh::ZshFrontend;
use osh_parse::{Diagnostic, DialectFrontend, SourceCursor, SyntaxView};

/// Unified shell frontend dispatching between [`ZshFrontend`] and [`BashFrontend`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum AnyFrontend {
    /// Zsh 5.9+ grammar frontend.
    Zsh(ZshFrontend),
    /// Bash 5.x and POSIX `sh` grammar frontend.
    Bash(BashFrontend),
}

impl Default for AnyFrontend {
    fn default() -> Self {
        Self::Zsh(ZshFrontend::new())
    }
}

impl AnyFrontend {
    /// Selects the frontend matching `dialect`.
    #[inline]
    #[must_use]
    pub const fn for_dialect(dialect: DialectId) -> Self {
        match dialect {
            DialectId::Bash | DialectId::Posix => Self::Bash(BashFrontend::new()),
            DialectId::Zsh => Self::Zsh(ZshFrontend::new()),
        }
    }

    /// The matching parser for text found at run time.
    #[must_use]
    pub const fn runtime_parser(dialect: DialectId) -> RuntimeParser {
        match Self::for_dialect(dialect) {
            Self::Zsh(_) => osh_parse::zsh::RUNTIME_PARSER,
            Self::Bash(_) => osh_parse::bash::RUNTIME_PARSER,
        }
    }
}

impl DialectFrontend for AnyFrontend {
    fn parse_next_unit(
        &self,
        cursor: &mut SourceCursor<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
    ) -> Result<Option<HirUnit>, Diagnostic> {
        match self {
            Self::Zsh(f) => f.parse_next_unit(cursor, view, interner),
            Self::Bash(f) => f.parse_next_unit(cursor, view, interner),
        }
    }
}
