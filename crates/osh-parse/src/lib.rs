#![forbid(unsafe_code)]

//! Unified shell parser crate (`osh-parse`) combining shared cursor, scanner, word,
//! diagnostic, and alias-snapshot infrastructure with the Zsh 5.9+ ([`zsh`]) and
//! Bash 5.x / POSIX `sh` ([`bash`]) frontends.
//!
//! # Examples
//!
//! ```
//! use osh_core::{SourceId, SyntaxOptions};
//! use osh_parse::{SourceCursor, SyntaxView};
//!
//! let mut cursor = SourceCursor::new(SourceId(0), b"echo hi\n");
//! assert!(cursor.starts_with(b"echo"));
//! assert_eq!(cursor.bump(), Some(b'e'));
//!
//! let opts = SyntaxOptions::default();
//! let view = SyntaxView::with_options(&opts);
//! assert_eq!(view.aliases.fingerprint(), 0);
//! ```

pub mod alias;
pub mod arith;
pub mod bash;
pub mod cond;
pub mod context;
pub mod cursor;
pub mod diag;
pub mod grammar;
pub mod input;
pub mod runtime;
pub mod scan;
pub mod token;
pub mod word;
pub mod zsh;

pub use context::{
    AliasLookup, Diagnostic, DiagnosticDetail, DiagnosticKind, DialectFrontend, EmptyAliases,
    HereDocQueue, PendingHereDoc, SyntaxView,
};
pub use cursor::{OpenHereDoc, SourceCursor, SourceText};
pub use input::{Mark, ShellInput};

#[cfg(test)]
mod repair_tests;

#[cfg(test)]
mod tests {
    use std::error::Error;

    use osh_core::{SmallBytes, SourceId, Span, SyntaxOptions};
    use osh_hir::RedirId;

    use super::*;

    #[test]
    fn source_cursor_navigation_slicing_and_spans() {
        let mut cursor = SourceCursor::new(SourceId(7), b"abc\ndef");
        assert_eq!(cursor.source_id(), SourceId(7));
        assert_eq!(cursor.bytes(), b"abc\ndef");
        assert_eq!(cursor.pos(), 0);
        assert!(!cursor.is_eof());
        assert!(cursor.starts_with(b"abc"));
        assert!(!cursor.starts_with(b"abd"));
        assert_eq!(cursor.peek(), Some(b'a'));
        assert_eq!(cursor.peek_n(2), Some(b'c'));
        assert_eq!(cursor.peek_n(99), None);

        assert_eq!(cursor.bump(), Some(b'a'));
        assert_eq!(cursor.pos(), 1);
        assert_eq!(cursor.span_from(0), Span::new(SourceId(7), 0, 1));
        assert_eq!(cursor.slice(0..3), b"abc");

        assert_eq!(cursor.read_line(), Some(b"bc".as_slice()));
        assert_eq!(cursor.remaining(), b"def");
        assert_eq!(cursor.read_line(), Some(b"def".as_slice()));
        assert!(cursor.is_eof());
        assert_eq!(cursor.bump(), None);
        assert_eq!(cursor.read_line(), None);

        cursor.set_pos(2);
        assert_eq!(cursor.peek(), Some(b'c'));
        cursor.advance(100);
        assert!(cursor.is_eof());
    }

    #[test]
    fn empty_aliases_syntax_view_and_object_safety() {
        let opts = SyntaxOptions::default();
        let empty = EmptyAliases;
        let dyn_aliases: &dyn AliasLookup = &empty;
        assert_eq!(dyn_aliases.lookup_normal(b"ll"), None);
        assert_eq!(dyn_aliases.lookup_global(b"G"), None);
        assert_eq!(dyn_aliases.lookup_suffix(b"md"), None);
        assert_eq!(dyn_aliases.fingerprint(), 0);

        let view = SyntaxView::new(&opts, dyn_aliases);
        assert_eq!(view.options, &opts);
        assert!(format!("{view:?}").contains("SyntaxView"));

        let default_view = SyntaxView::with_options(&opts);
        assert_eq!(default_view.aliases.fingerprint(), 0);

        fn _assert_frontend_object_safe(_: &dyn DialectFrontend) {}
    }

    #[test]
    fn heredoc_queue_preserves_fifo_order() {
        let mut queue = HereDocQueue::new();
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);

        let first = PendingHereDoc {
            redir_id: RedirId(0),
            delimiter: SmallBytes::from("EOF1"),
            quoted: false,
            strip_tabs: false,
        };
        let second = PendingHereDoc {
            redir_id: RedirId(1),
            delimiter: SmallBytes::from("EOF2"),
            quoted: true,
            strip_tabs: true,
        };
        queue.push(first.clone());
        queue.push(second.clone());
        assert_eq!(queue.len(), 2);
        assert!(!queue.is_empty());

        assert_eq!(queue.pop_front(), Some(first));
        assert_eq!(queue.pop_front(), Some(second));
        assert_eq!(queue.pop_front(), None);
        assert!(queue.is_empty());

        queue.push(PendingHereDoc {
            redir_id: RedirId(2),
            delimiter: SmallBytes::from("END"),
            quoted: false,
            strip_tabs: false,
        });
        let drained: Vec<_> = queue.drain_all().collect();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].redir_id, RedirId(2));
        assert!(queue.is_empty());
    }

    #[test]
    fn diagnostic_formats_and_implements_error() {
        let diag = Diagnostic::new(Span::new(SourceId(0), 4, 9), "unexpected token");
        assert_eq!(diag.to_string(), "syntax error at 4..9: unexpected token");
        let err: &dyn Error = &diag;
        assert!(err.source().is_none());
    }
}
