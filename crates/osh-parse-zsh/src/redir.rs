use osh_core::SmallBytes;
use osh_frontend::{Diagnostic, PendingHereDoc};
use osh_hir::{HereDocBody, OpenMode, Redir, RedirFd, RedirId, RedirKind};
use smallvec::SmallVec;

use crate::lexer::TokenKind;
use crate::parser::ZshParser;
use crate::word::unquote_heredoc_delimiter;

impl ZshParser<'_, '_, '_, '_> {
    pub(crate) fn try_parse_redir(&mut self) -> Result<Option<RedirId>, Diagnostic> {
        self.try_parse_redir_with_pos(true)
    }

    pub(crate) fn try_parse_redir_with_pos(
        &mut self,
        cmd_pos: bool,
    ) -> Result<Option<RedirId>, Diagnostic> {
        let redir_start = self.peek(cmd_pos)?.span.start;
        let mut fd = match self.peek(cmd_pos)?.kind {
            TokenKind::IoNumber(n) => {
                let _t = self.next_tok(cmd_pos)?;
                RedirFd::Explicit(n)
            }
            TokenKind::IoVar(_) => {
                let tok = self.next_tok(cmd_pos)?;
                let TokenKind::IoVar(name) = tok.kind else {
                    unreachable!();
                };
                RedirFd::VarAlloc(self.interner.intern(name.as_bytes()))
            }
            ref k if is_redir_op(k) => RedirFd::Default,
            _ => return Ok(None),
        };

        let op_tok = self.next_tok(false)?;
        if op_tok.kind == TokenKind::LessAmp && fd == RedirFd::Default {
            fd = RedirFd::Explicit(osh_core::Fd::STDIN);
        }
        let target_tok = self.next_tok(false)?;
        let TokenKind::Word(target_raw) = target_tok.kind else {
            return Err(Diagnostic::new(
                target_tok.span,
                "expected target word after redirection operator",
            ));
        };

        let full_span = if redir_start <= target_tok.span.end {
            osh_core::Span::new(op_tok.span.source, redir_start, target_tok.span.end)
        } else {
            op_tok.span
        };

        let kind = match op_tok.kind {
            TokenKind::Less => RedirKind::File {
                mode: OpenMode::Read,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::Greater => RedirKind::File {
                mode: OpenMode::Write,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::Clobber => RedirKind::File {
                mode: OpenMode::WriteClobber,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::DGreater => RedirKind::File {
                mode: OpenMode::Append,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::AppendClobber => RedirKind::File {
                mode: OpenMode::AppendClobber,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::LessGreat => RedirKind::File {
                mode: OpenMode::ReadWrite,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::LessAmp | TokenKind::GreatAmp => {
                if !target_tok.quoted && target_raw.as_bytes() == b"-" {
                    RedirKind::Close
                } else if !target_tok.quoted
                    && target_raw.len() > 1
                    && target_raw.as_bytes().ends_with(b"-")
                    && target_raw.as_bytes()[..target_raw.len() - 1]
                        .iter()
                        .all(u8::is_ascii_digit)
                {
                    let trimmed = &target_raw.as_bytes()[..target_raw.len() - 1];
                    RedirKind::Dup {
                        target: self.alloc_word(trimmed, target_tok.span)?,
                        move_fd: true,
                    }
                } else if op_tok.kind == TokenKind::GreatAmp
                    && matches!(fd, RedirFd::Default)
                    && !target_raw.as_bytes().iter().all(u8::is_ascii_digit)
                    && !target_raw.as_bytes().contains(&b'$')
                    && !target_raw.as_bytes().contains(&b'`')
                    && target_raw.as_bytes() != b"p"
                {
                    RedirKind::BothOut {
                        append: false,
                        clobber: false,
                        target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
                    }
                } else {
                    RedirKind::Dup {
                        target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
                        move_fd: false,
                    }
                }
            }
            TokenKind::AmpGreat => RedirKind::BothOut {
                append: false,
                clobber: false,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::AmpGreatClobber => RedirKind::BothOut {
                append: false,
                clobber: true,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::AmpDGreat => RedirKind::BothOut {
                append: true,
                clobber: false,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::AmpDGreatClobber => RedirKind::BothOut {
                append: true,
                clobber: true,
                target: self.alloc_word(target_raw.as_bytes(), target_tok.span)?,
            },
            TokenKind::TLess => {
                RedirKind::HereString(self.alloc_word(target_raw.as_bytes(), target_tok.span)?)
            }
            TokenKind::DLess | TokenKind::DLessDash => {
                let strip_tabs = op_tok.kind == TokenKind::DLessDash;
                let (delimiter, quoted) = unquote_heredoc_delimiter(
                    target_raw.as_bytes(),
                    self.lexer.view().options.rc_quotes,
                );
                let redir_id = self.unit.alloc_redir(
                    Redir {
                        fd,
                        kind: RedirKind::HereDoc {
                            strip_tabs,
                            delimiter: delimiter.clone(),
                            body: HereDocBody::Literal(SmallBytes::empty()),
                        },
                    },
                    full_span,
                );
                self.heredocs.push(PendingHereDoc {
                    redir_id,
                    delimiter,
                    quoted,
                    strip_tabs,
                });
                return Ok(Some(redir_id));
            }
            _ => {
                return Err(Diagnostic::new(
                    op_tok.span,
                    "expected redirection operator",
                ));
            }
        };
        Ok(Some(self.unit.alloc_redir(Redir { fd, kind }, full_span)))
    }

    pub(crate) fn parse_trailing_redirs(&mut self) -> Result<SmallVec<[RedirId; 2]>, Diagnostic> {
        let mut redirs = SmallVec::new();
        while self.has_peeked() || self.lexer.starts_redir_ahead() {
            let Some(r) = self.try_parse_redir()? else {
                break;
            };
            redirs.push(r);
        }
        Ok(redirs)
    }
}

pub(crate) fn is_redir_op(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Less
            | TokenKind::Greater
            | TokenKind::DGreater
            | TokenKind::Clobber
            | TokenKind::AppendClobber
            | TokenKind::LessGreat
            | TokenKind::LessAmp
            | TokenKind::GreatAmp
            | TokenKind::AmpGreat
            | TokenKind::AmpGreatClobber
            | TokenKind::AmpDGreat
            | TokenKind::AmpDGreatClobber
            | TokenKind::DLess
            | TokenKind::DLessDash
            | TokenKind::TLess
    )
}
