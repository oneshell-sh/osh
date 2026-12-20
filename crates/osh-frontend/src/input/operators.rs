//! Reads operators, redirections and here-document bodies.

use osh_core::{AliasMode, DialectId, Fd, SmallBytes, Span};

use super::{Mark, ShellInput};
use crate::context::PendingHereDoc;
use crate::scan::{Scanner, is_meta, is_valid_ident};
use crate::token::{RedirOp, RedirPrefix, Token, TokenKind};

impl<'view> ShellInput<'_, 'view, '_> {
    /// Returns a token from `mark` to the current position.
    #[must_use]
    pub fn token(&self, kind: TokenKind, mark: Mark) -> Token {
        Token {
            kind,
            span: self.finish_span(mark),
            quoted: false,
            alias_allows_next: false,
            from_alias: mark.alias.is_some(),
        }
    }

    pub(crate) fn is_zsh(&self) -> bool {
        self.syntax == Scanner::ZSH
    }

    /// Returns `false` for a POSIX shell, which has none of the extensions.
    pub(super) fn has_extensions(&self) -> bool {
        self.is_zsh() || self.view.options.dialect != DialectId::Posix
    }

    /// Returns the text of the alias `name`, unless it is being read.
    ///
    /// Only global aliases expand outside of the command position.
    #[must_use]
    pub fn lookup_alias(&self, name: &[u8], cmd_pos: bool) -> Option<&'view [u8]> {
        let aliases = self.view.aliases;
        let mode = self.view.options.alias_mode;
        if name.is_empty() || mode == AliasMode::Disabled || self.is_expanding(name) {
            return None;
        }
        let normal = cmd_pos.then(|| aliases.lookup_normal(name)).flatten();
        if mode == AliasMode::GlobalAndSuffix {
            normal.or_else(|| aliases.lookup_global(name))
        } else {
            normal
        }
    }

    /// Returns `true` if a process substitution starts here.
    #[must_use]
    pub fn is_process_subst_ahead(&self) -> bool {
        self.is_process_subst_at(0)
    }

    fn is_process_subst_at(&self, offset: usize) -> bool {
        let starts = match self.peek_raw_n(offset) {
            Some(b'<' | b'>') => self.has_extensions(),
            Some(b'=') => self.is_zsh(),
            _ => false,
        };
        starts && self.view.options.process_subst && self.peek_raw_n(offset + 1) == Some(b'(')
    }

    /// Returns `true` if a range of numbers like `<1-9>` starts here, which Zsh has.
    #[must_use]
    pub fn is_numeric_range_ahead(&self) -> bool {
        self.is_numeric_range_at(0)
    }

    /// Reads a range of numbers, which is next.
    pub fn scan_numeric_range(&mut self, out: &mut Vec<u8>) {
        while self.peek_raw().is_some_and(|b| b != b'>') {
            self.copy(1, out);
        }
        self.copy(1, out);
    }

    fn is_numeric_range_at(&self, offset: usize) -> bool {
        if !self.is_zsh() || self.view.options.sh_glob || self.peek_raw_n(offset) != Some(b'<') {
            return false;
        }
        let dash = self.after_digits(offset + 1);
        self.peek_raw_n(dash) == Some(b'-')
            && self.peek_raw_n(self.after_digits(dash + 1)) == Some(b'>')
    }

    fn after_digits(&self, mut offset: usize) -> usize {
        while self.peek_raw_n(offset).is_some_and(|b| b.is_ascii_digit()) {
            offset += 1;
        }
        offset
    }

    /// Reads a control operator or a redirection.
    pub fn scan_operator(&mut self) -> Option<TokenKind> {
        let first = self.peek_raw()?;
        // A digit or `{name}` can be the descriptor of a redirection.
        if !(is_meta(first) || first.is_ascii_digit() || first == b'{')
            || self.is_process_subst_ahead()
            || self.is_numeric_range_ahead()
        {
            return None;
        }
        if let Some((prefix, len)) = self.redir_prefix_ahead() {
            self.skip(len);
            let op = self.scan_redir_op()?;
            return Some(TokenKind::Redir { prefix, op });
        }
        if let Some(op) = self.scan_redir_op() {
            return Some(TokenKind::redir(op));
        }
        let (zsh, extended) = (self.is_zsh(), self.has_extensions());
        let next = [self.peek_raw_n(1), self.peek_raw_n(2)];
        let (kind, len) = match (first, next) {
            (b';', [Some(b';'), Some(b'&')]) if extended => (TokenKind::DoubleSemiAmp, 3),
            (b';', [Some(b';'), _]) => (TokenKind::DoubleSemi, 2),
            (b';', [Some(b'&'), _]) => (TokenKind::SemiAmp, 2),
            (b';', [Some(b'|'), _]) if zsh => (TokenKind::SemiPipe, 2),
            (b';', _) => (TokenKind::Semi, 1),
            (b'&', [Some(b'&'), _]) => (TokenKind::AndIf, 2),
            (b'&', [Some(b'!'), _]) if zsh => (TokenKind::AmpBang, 2),
            (b'&', [Some(b'|'), _]) if zsh => (TokenKind::AmpPipe, 2),
            (b'&', _) => (TokenKind::Amp, 1),
            (b'|', [Some(b'|'), _]) => (TokenKind::OrIf, 2),
            (b'|', [Some(b'&'), _]) if extended => (TokenKind::PipeAmp, 2),
            (b'|', _) => (TokenKind::Pipe, 1),
            (b'(', _) => (TokenKind::LParen, 1),
            (b')', _) => (TokenKind::RParen, 1),
            _ => return None,
        };
        self.skip(len);
        Some(kind)
    }

    fn scan_redir_op(&mut self) -> Option<RedirOp> {
        let (zsh, extended) = (self.is_zsh(), self.has_extensions());
        let next = [
            self.peek_raw_n(1),
            self.peek_raw_n(2),
            self.peek_raw_n(3).filter(|_| zsh),
        ];
        let (op, len) = match (self.peek_raw()?, next) {
            (b'<', [Some(b'<'), Some(b'<'), _]) if extended => (RedirOp::TLess, 3),
            (b'<', [Some(b'<'), Some(b'-'), _]) => (RedirOp::DLessDash, 3),
            (b'<', [Some(b'<'), ..]) => (RedirOp::DLess, 2),
            (b'<', [Some(b'>'), ..]) => (RedirOp::LessGreat, 2),
            (b'<', [Some(b'&'), ..]) => (RedirOp::LessAmp, 2),
            (b'<', _) => (RedirOp::Less, 1),
            (b'>', [Some(b'>'), Some(b'&'), Some(b'|' | b'!')]) => (RedirOp::AmpDGreatClobber, 4),
            (b'>', [Some(b'>'), Some(b'&'), _]) if zsh => (RedirOp::AmpDGreat, 3),
            (b'>', [Some(b'>'), Some(b'|' | b'!'), _]) if zsh => (RedirOp::AppendClobber, 3),
            (b'>', [Some(b'>'), ..]) => (RedirOp::DGreater, 2),
            (b'>', [Some(b'&'), Some(b'|' | b'!'), _]) if zsh => (RedirOp::AmpGreatClobber, 3),
            (b'>', [Some(b'&'), ..]) => (RedirOp::GreatAmp, 2),
            (b'>', [Some(b'|'), ..]) => (RedirOp::Clobber, 2),
            (b'>', [Some(b'!'), ..]) if zsh => (RedirOp::Clobber, 2),
            (b'>', _) => (RedirOp::Greater, 1),
            (b'&', [Some(b'>'), Some(b'>'), Some(b'|' | b'!')]) => (RedirOp::AmpDGreatClobber, 4),
            (b'&', [Some(b'>'), Some(b'>'), _]) if extended => (RedirOp::AmpDGreat, 3),
            (b'&', [Some(b'>'), Some(b'|' | b'!'), _]) if zsh => (RedirOp::AmpGreatClobber, 3),
            (b'&', [Some(b'>'), ..]) if extended => (RedirOp::AmpGreat, 2),
            _ => return None,
        };
        self.skip(len);
        Some(op)
    }

    /// Returns the file descriptor before a redirection operator, and its length.
    fn redir_prefix_ahead(&self) -> Option<(RedirPrefix, usize)> {
        let in_braces = self.has_extensions() && self.peek_raw() == Some(b'{');
        let mut text: Vec<u8> = (usize::from(in_braces)..)
            .map_while(|i| self.peek_raw_n(i))
            .take_while(|&b| {
                b.is_ascii_digit() || (in_braces && (b == b'_' || b.is_ascii_alphabetic()))
            })
            .collect();
        let mut len = text.len() + 2 * usize::from(in_braces);
        if in_braces
            && !self.is_zsh()
            && is_valid_ident(&text)
            && self.peek_raw_n(1 + text.len()) == Some(b'[')
            && let Some(sub_len) = self.brace_subscript_len(1 + text.len())
        {
            for _ in 0..sub_len {
                text.push(self.peek_raw_n(1 + text.len())?);
            }
            len = 1 + text.len() + 1;
        }
        if text.is_empty() || (in_braces && self.peek_raw_n(len - 1) != Some(b'}')) {
            return None;
        }
        let mut op_pos = len;
        if in_braces && self.is_zsh() {
            while matches!(self.peek_raw_n(op_pos), Some(b' ' | b'\t')) {
                op_pos += 1;
            }
        }
        if !matches!(self.peek_raw_n(op_pos), Some(b'<' | b'>'))
            || self.is_process_subst_at(op_pos)
            || self.is_numeric_range_at(op_pos)
            || (!self.is_zsh() && self.crosses_alias_end(op_pos))
        {
            return None;
        }
        if !in_braces {
            let fd = std::str::from_utf8(&text).ok()?.parse().ok()?;
            return Some((RedirPrefix::Fd(Fd::new(fd).ok()?), op_pos));
        }
        // In Zsh `{1}<&-` closes the file descriptor that is in `$1`.
        let is_subscript = text.contains(&b'[');
        let is_name = is_valid_ident(&text)
            || is_subscript
            || (self.is_zsh() && text.iter().all(u8::is_ascii_digit));
        is_name.then(|| (RedirPrefix::Var(SmallBytes::from(text)), op_pos))
    }

    fn brace_subscript_len(&self, start: usize) -> Option<usize> {
        let mut i = start + 1;
        let mut depth = 1usize;
        while let Some(b) = self.peek_raw_n(i) {
            match b {
                b'\\' => {
                    self.peek_raw_n(i + 1)?;
                    i += 2;
                }
                b'\'' => {
                    i += 1;
                    while let Some(c) = self.peek_raw_n(i) {
                        i += 1;
                        if c == b'\'' {
                            break;
                        }
                    }
                }
                b'"' => {
                    i += 1;
                    while let Some(c) = self.peek_raw_n(i) {
                        if c == b'\\' {
                            self.peek_raw_n(i + 1)?;
                            i += 2;
                        } else if c == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'[' => {
                    depth += 1;
                    i += 1;
                }
                b']' => {
                    depth -= 1;
                    i += 1;
                    if depth == 0 {
                        return (i > start + 2).then_some(i - start);
                    }
                }
                _ => i += 1,
            }
        }
        None
    }

    /// Returns `true` if a redirection follows the blanks here.
    pub fn is_redir_ahead(&mut self) -> bool {
        self.skip_horizontal_ws();
        if self.is_process_subst_ahead() {
            return false;
        }
        match self.peek_raw() {
            Some(b'<' | b'>') => true,
            Some(b'&') => self.has_extensions() && self.peek_raw_n(1) == Some(b'>'),
            _ => self.redir_prefix_ahead().is_some(),
        }
    }

    /// Reads the body of `heredoc`. If its delimiter is missing, the cursor records that. Returns its span too.
    ///
    /// Without quotes, an escaped newline joins two lines before one is compared to the delimiter.
    pub fn read_heredoc(&mut self, heredoc: &PendingHereDoc) -> (SmallBytes, Span) {
        let start = self.cursor.pos();
        let mut body = Vec::new();
        loop {
            self.pop_exhausted_frames();
            if self.peek_raw().is_none() {
                break;
            }
            let line_start = body.len();
            let body_end = self.cursor.pos();
            let mut strips_tabs = heredoc.strip_tabs;
            let mut has_newline = false;
            while let Some(b) = self.bump_raw() {
                if b == b'\n' {
                    let escapes = body[line_start..]
                        .iter()
                        .rev()
                        .take_while(|&&c| c == b'\\')
                        .count();
                    if heredoc.quoted || escapes % 2 == 0 {
                        has_newline = true;
                        break;
                    }
                    body.pop();
                    strips_tabs = false;
                    continue;
                }
                if strips_tabs && b == b'\t' {
                    continue;
                }
                strips_tabs = false;
                body.push(b);
            }
            if body[line_start..] == *heredoc.delimiter.as_bytes() {
                body.truncate(line_start);
                return (SmallBytes::from(body), self.cursor.span(start, body_end));
            }
            if has_newline || !self.is_zsh() {
                body.push(b'\n');
            }
        }
        self.cursor
            .set_open_heredoc(start, heredoc.delimiter.clone());
        (SmallBytes::from(body), self.cursor.span_from(start))
    }
}
