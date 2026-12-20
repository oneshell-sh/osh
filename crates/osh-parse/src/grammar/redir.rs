//! Parses redirections.

use osh_core::{Fd, SmallBytes, Span};
use osh_hir::{HereDocBody, OpenMode, Redir, RedirFd, RedirId, RedirKind, WordId};
use smallvec::SmallVec;

use super::Grammar;
use crate::context::{Diagnostic, DiagnosticDetail, PendingHereDoc};
use crate::token::{RedirOp, RedirPrefix, TokenKind};
use crate::word::{WordSyntax, unexpected, unquote_heredoc_delimiter};

/// Parsing of redirections, for every [`Grammar`].
pub trait RedirGrammar<'src: 'c, 'view, 'c>: Grammar<'src, 'view, 'c> {
    /// Parses a redirection if one is next.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if its target is missing or malformed.
    fn parse_redir(&mut self, cmd_pos: bool) -> Result<Option<RedirId>, Diagnostic> {
        if !matches!(self.peek(cmd_pos)?.kind, TokenKind::Redir { .. }) {
            return Ok(None);
        }
        let token = self.next_tok(cmd_pos)?;
        let TokenKind::Redir { prefix, op } = token.kind else {
            return Ok(None);
        };
        let target = self.next_tok(false)?;
        let TokenKind::Word(raw) = &target.kind else {
            let message = "expected target word after redirection operator";
            return Err(unexpected::<Self::Syntax>(&target, message));
        };
        let raw = raw.as_bytes();
        let start = token.span.start.min(target.span.end);
        let span = Span::new(token.span.source, start, target.span.end);
        let fd = match prefix {
            RedirPrefix::Fd(fd) => RedirFd::Explicit(fd),
            RedirPrefix::Var(name) => {
                RedirFd::VarAlloc(self.word_ctx().interner.intern(name.as_bytes()))
            }
            RedirPrefix::None => match op {
                RedirOp::LessAmp => RedirFd::Explicit(Fd::STDIN),
                RedirOp::GreatAmp if !Self::Syntax::ZSH => RedirFd::Explicit(Fd::STDOUT),
                _ => RedirFd::Default,
            },
        };
        if matches!(op, RedirOp::DLess | RedirOp::DLessDash) {
            return Ok(Some(self.queue_heredoc(
                fd,
                raw,
                op == RedirOp::DLessDash,
                span,
            )?));
        }
        let is_close = raw == b"-" && !target.quoted;
        let is_dup = matches!(op, RedirOp::LessAmp | RedirOp::GreatAmp);
        let moved = (is_dup && !target.quoted)
            .then(|| raw.strip_suffix(b"-"))
            .flatten()
            .filter(|fd| !Self::Syntax::ZSH || fd.iter().all(u8::is_ascii_digit));
        if is_dup && is_close {
            let kind = RedirKind::Close;
            return Ok(Some(self.unit().alloc_redir(Redir { fd, kind }, span)));
        }
        let word = self.alloc_word(moved.unwrap_or(raw), target.span)?;
        let names_both = Self::Syntax::ZSH
            && op == RedirOp::GreatAmp
            && fd == RedirFd::Default
            && moved.is_none()
            && names_file(raw);
        let kind = if names_both {
            both_out(word, false, false)
        } else {
            redir_kind(op, word, moved.is_some())
        };
        Ok(Some(self.unit().alloc_redir(Redir { fd, kind }, span)))
    }

    /// Allocates a here-document, whose body starts on the next line.
    fn queue_heredoc(
        &mut self,
        fd: RedirFd,
        raw: &[u8],
        strip_tabs: bool,
        span: Span,
    ) -> Result<RedirId, Diagnostic> {
        if !Self::Syntax::ZSH && self.heredocs().len() >= 16 {
            return Err(
                Diagnostic::new(span, "maximum here-document count exceeded")
                    .with_detail(DiagnosticDetail::HereDocLimit),
            );
        }
        let rc_quotes = self.input().view.options.rc_quotes;
        let (mut delimiter, quoted) = unquote_heredoc_delimiter::<Self::Syntax>(raw, rc_quotes);
        let tabs = delimiter.as_bytes().iter().take_while(|&&b| b == b'\t');
        let tabs = tabs.count();
        if strip_tabs && tabs > 0 {
            delimiter = SmallBytes::from_slice(&delimiter.as_bytes()[tabs..]);
        }
        let kind = RedirKind::HereDoc {
            strip_tabs,
            delimiter: delimiter.clone(),
            body: HereDocBody::Literal(SmallBytes::empty()),
        };
        let redir_id = self.unit().alloc_redir(Redir { fd, kind }, span);
        self.heredocs().push(PendingHereDoc {
            redir_id,
            delimiter,
            quoted,
            strip_tabs,
        });
        Ok(redir_id)
    }

    /// Parses the redirections after a compound command.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a target is missing or malformed.
    fn parse_trailing_redirs(&mut self) -> Result<SmallVec<[RedirId; 2]>, Diagnostic> {
        let mut redirs = SmallVec::new();
        while self.has_peeked() || self.input().is_redir_ahead() {
            let Some(redir) = self.parse_redir(true)? else {
                break;
            };
            redirs.push(redir);
        }
        Ok(redirs)
    }
}

impl<'src: 'c, 'view, 'c, G: Grammar<'src, 'view, 'c>> RedirGrammar<'src, 'view, 'c> for G {}

/// Returns `true` if the target of `>&` cannot be a file descriptor or a coprocess.
fn names_file(raw: &[u8]) -> bool {
    raw != b"p"
        && !raw.iter().all(u8::is_ascii_digit)
        && !raw.iter().any(|b| matches!(b, b'$' | b'`'))
}

const fn both_out(target: WordId, append: bool, clobber: bool) -> RedirKind {
    RedirKind::BothOut {
        append,
        clobber,
        target,
    }
}

const fn redir_kind(op: RedirOp, target: WordId, move_fd: bool) -> RedirKind {
    let mode = match op {
        RedirOp::LessAmp | RedirOp::GreatAmp => return RedirKind::Dup { target, move_fd },
        RedirOp::AmpGreat => return both_out(target, false, false),
        RedirOp::AmpGreatClobber => return both_out(target, false, true),
        RedirOp::AmpDGreat => return both_out(target, true, false),
        RedirOp::AmpDGreatClobber => return both_out(target, true, true),
        RedirOp::TLess | RedirOp::DLess | RedirOp::DLessDash => {
            return RedirKind::HereString(target);
        }
        RedirOp::Less => OpenMode::Read,
        RedirOp::Greater => OpenMode::Write,
        RedirOp::DGreater => OpenMode::Append,
        RedirOp::LessGreat => OpenMode::ReadWrite,
        RedirOp::Clobber => OpenMode::WriteClobber,
        RedirOp::AppendClobber => OpenMode::AppendClobber,
    };
    RedirKind::File { mode, target }
}
