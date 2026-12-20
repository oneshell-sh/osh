use std::collections::VecDeque;
use std::error::Error;
use std::fmt;

use osh_core::{Interner, SmallBytes, Span, SyntaxOptions};
use osh_hir::{HirUnit, RedirId};

use crate::cursor::SourceCursor;

/// Object-safe alias lookup interface queried by shell lexers during parsing.
///
/// Decouples dialect frontends from `osh-state` so parsers remain stateless
/// and cycle-free in the crate dependency graph.
pub trait AliasLookup {
    /// Looks up a command-position alias (`alias name=value`).
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]>;

    /// Looks up a global alias (`alias -g name=value`, Zsh).
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]>;

    /// Looks up a suffix alias (`alias -s ext=cmd`, Zsh).
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]>;

    /// Monotonic fingerprint invalidated whenever alias definitions change.
    fn fingerprint(&self) -> u64;

    /// Returns `true` when reserved word `name` has been disabled via `disable -r`.
    #[inline]
    fn is_resword_disabled(&self, _name: &[u8]) -> bool {
        false
    }
}

/// Empty [`AliasLookup`] implementation with zero aliases defined.
#[derive(Copy, Clone, Default, Eq, PartialEq, Hash, Debug)]
pub struct EmptyAliases;

impl AliasLookup for EmptyAliases {
    #[inline]
    fn lookup_normal(&self, _name: &[u8]) -> Option<&[u8]> {
        None
    }

    #[inline]
    fn lookup_global(&self, _name: &[u8]) -> Option<&[u8]> {
        None
    }

    #[inline]
    fn lookup_suffix(&self, _ext: &[u8]) -> Option<&[u8]> {
        None
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        0
    }
}

/// Immutable parse-time view of syntax options and live alias tables.
#[derive(Copy, Clone)]
pub struct SyntaxView<'a> {
    pub options: &'a SyntaxOptions,
    pub aliases: &'a dyn AliasLookup,
}

impl<'a> SyntaxView<'a> {
    /// Constructs a syntax view from `options` and `aliases`.
    #[inline]
    #[must_use]
    pub const fn new(options: &'a SyntaxOptions, aliases: &'a dyn AliasLookup) -> Self {
        Self { options, aliases }
    }

    /// Constructs a syntax view with `options` and no aliases defined.
    #[inline]
    #[must_use]
    pub const fn with_options(options: &'a SyntaxOptions) -> Self {
        static EMPTY: EmptyAliases = EmptyAliases;
        Self {
            options,
            aliases: &EMPTY,
        }
    }
}

impl fmt::Debug for SyntaxView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyntaxView")
            .field("options", self.options)
            .field("alias_fingerprint", &self.aliases.fingerprint())
            .finish()
    }
}

/// Metadata for a pending here-document body awaiting the next unquoted newline.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct PendingHereDoc {
    pub redir_id: RedirId,
    pub delimiter: SmallBytes,
    pub quoted: bool,
    pub strip_tabs: bool,
}

/// FIFO queue of pending here-documents to be drained at the next unquoted newline.
#[derive(Clone, Default, Eq, PartialEq, Debug)]
pub struct HereDocQueue {
    pending: VecDeque<PendingHereDoc>,
}

impl HereDocQueue {
    /// Creates an empty here-document queue.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: VecDeque::new(),
        }
    }

    /// Appends a pending here-document to the back of the FIFO queue.
    #[inline]
    pub fn push(&mut self, item: PendingHereDoc) {
        self.pending.push_back(item);
    }

    /// Removes and returns the earliest pending here-document, if any.
    #[inline]
    pub fn pop_front(&mut self) -> Option<PendingHereDoc> {
        self.pending.pop_front()
    }

    /// Drains all currently queued here-documents in FIFO order.
    #[inline]
    pub fn drain_all(&mut self) -> impl Iterator<Item = PendingHereDoc> + '_ {
        self.pending.drain(..)
    }

    /// Returns the number of pending here-documents waiting for a newline.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Returns `true` if no here-documents are pending.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Clears all pending entries from the queue.
    #[inline]
    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

/// Why the parser gave up.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum DiagnosticKind {
    /// The text cannot be right, whatever follows it.
    Invalid,
    /// The text ended before the command did.
    AtEnd,
    /// The text ended before this closing delimiter was found.
    Unclosed(u8),
}

/// Extra Bash diagnostic formatting context populated by frontends.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub enum DiagnosticDetail {
    /// Standard `syntax error near unexpected token` / `unexpected EOF` formatting.
    #[default]
    None,
    /// Unclosed compound construct (``from `<keyword>' command on line N``).
    OpenCommand {
        keyword: &'static str,
        open_offset: u32,
    },
    /// Syntax error inside `$(...)` (`while looking for matching `)'`).
    WhileLookingFor(u8),
    /// `for (( ... ))` with fewer than 3 clauses.
    ArithForRequired,
    /// `for (( ... ))` with more than 3 clauses.
    ArithForSemiUnexpected,
    /// More than 16 pending here-documents on one command.
    HereDocLimit,
    /// Bash `[[ ... ]]` conditional syntax error.
    Cond {
        message: String,
        near: Option<SmallBytes>,
        open_offset: Option<u32>,
    },
}

/// Syntax diagnostic produced by a shell frontend parser.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Diagnostic {
    pub span: Span,
    pub message: String,
    pub kind: DiagnosticKind,
    /// Bash only gives up the line with this error and goes on after it.
    pub discards_line: bool,
    /// Extra Bash-specific diagnostic context.
    pub detail: DiagnosticDetail,
}

impl Diagnostic {
    /// Creates a new syntax diagnostic anchored at `span`.
    #[inline]
    #[must_use]
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
            kind: DiagnosticKind::Invalid,
            discards_line: false,
            detail: DiagnosticDetail::None,
        }
    }

    /// Creates a diagnostic for text that ended before the delimiter `close` was found.
    #[must_use]
    pub fn unclosed(span: Span, close: u8, message: impl Into<String>) -> Self {
        Self {
            kind: DiagnosticKind::Unclosed(close),
            ..Self::new(span, message)
        }
    }

    /// Creates a diagnostic for text that ended before the command did.
    #[must_use]
    pub fn at_end(span: Span, message: impl Into<String>) -> Self {
        Self {
            kind: DiagnosticKind::AtEnd,
            ..Self::new(span, message)
        }
    }

    /// Attaches Bash-specific formatting detail to this diagnostic.
    #[must_use]
    pub fn with_detail(mut self, detail: DiagnosticDetail) -> Self {
        self.detail = detail;
        self
    }

    /// Tells an error at the end of `source` from one that more text cannot mend.
    #[must_use]
    pub fn located_in(mut self, source: &[u8]) -> Self {
        if self.kind == DiagnosticKind::Invalid && self.span.start as usize >= source.len() {
            self.kind = DiagnosticKind::AtEnd;
        }
        self
    }

    /// Returns `true` if the command may go on in text that has yet to be read.
    #[must_use]
    pub fn needs_more_input(&self) -> bool {
        self.kind != DiagnosticKind::Invalid
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "syntax error at {}..{}: {}",
            self.span.start, self.span.end, self.message
        )
    }
}

impl Error for Diagnostic {}

/// Incremental command-unit parser trait implemented by each shell dialect frontend.
pub trait DialectFrontend {
    /// Parses the next complete top-level command unit from `cursor`.
    ///
    /// Returns `Ok(None)` when only whitespace, comments, or empty lines remain
    /// before EOF.
    ///
    /// # Errors
    ///
    /// Returns [`Diagnostic`] if the input contains a lexical or grammatical error.
    fn parse_next_unit(
        &self,
        cursor: &mut SourceCursor<'_>,
        view: &SyntaxView<'_>,
        interner: &mut Interner,
    ) -> Result<Option<HirUnit>, Diagnostic>;
}
