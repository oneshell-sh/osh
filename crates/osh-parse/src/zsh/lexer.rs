//! The lexer of Zsh.

use crate::scan::{Scanner, is_meta};
use crate::token::{Token, TokenKind};
use crate::{Diagnostic, Mark, ShellInput, SourceCursor, SyntaxView};
use osh_core::{AliasMode, SmallBytes, Span};

use crate::zsh::word::SCAN;

/// Reads tokens from a [`SourceCursor`].
#[derive(Debug)]
pub(crate) struct Lexer<'src, 'view, 'c> {
    pub(crate) input: ShellInput<'src, 'view, 'c>,
    /// The alias that expanded last, which an error message names.
    pub(crate) last_alias_name: Option<SmallBytes>,
    /// How many `{` have yet to be closed. Outside of them `}` is an ordinary character.
    pub(crate) brace_depth: usize,
    /// Set for the arguments of `typeset` and the like, which can be array assignments.
    pub(crate) in_declaration: bool,
    /// Set after an alias whose text ends with a blank. The next word can be an alias then.
    pub(crate) after_blank_alias: bool,
}

impl<'src, 'view, 'c> Lexer<'src, 'view, 'c> {
    pub(crate) fn new(cursor: &'c mut SourceCursor<'src>, view: SyntaxView<'view>) -> Self {
        Self {
            input: ShellInput::new(cursor, view, SCAN),
            last_alias_name: None,
            brace_depth: 0,
            in_declaration: false,
            after_blank_alias: false,
        }
    }

    /// Reads the next token in command or argument position.
    pub(crate) fn next_token(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        loop {
            self.input.skip_ws_and_comments();
            let mark = self.input.mark_start();
            let Some(kind) = self.scan_non_word(cmd_pos, mark)? else {
                if let Some(token) = self.scan_word_token(cmd_pos, mark)? {
                    return Ok(token);
                }
                continue;
            };
            let token = self.input.token(kind, mark);
            let name = match &token.kind {
                TokenKind::Word(brace) if brace.as_bytes() == b"{" => brace.as_bytes(),
                kind => kind.control_operator().unwrap_or_default().as_bytes(),
            };
            let is_brace = name == b"{";
            let Some(text) = self.input.lookup_alias(name, is_brace && cmd_pos) else {
                return Ok(token);
            };
            let mut text = text.to_vec();
            if is_brace && self.input.peek_raw().is_some_and(|b| !is_meta(b)) {
                text.push(b' ');
            }
            self.push_alias(SmallBytes::from_slice(name), text, token.span);
        }
    }

    /// Reads a token that is not an ordinary word.
    fn scan_non_word(
        &mut self,
        cmd_pos: bool,
        mark: Mark,
    ) -> Result<Option<TokenKind>, Diagnostic> {
        let Some(b) = self.input.peek_raw() else {
            return Ok(Some(TokenKind::Eof));
        };
        if b == b'\n' {
            self.input.skip(1);
            return Ok(Some(TokenKind::Newline));
        }
        if cmd_pos && self.input.starts_with(b"((") && self.input.is_arith_ahead(2) {
            let mut body = Vec::new();
            self.input.skip(2);
            self.input.scan_arith(&mut body, mark)?;
            return Ok(Some(TokenKind::ArithCmd(SmallBytes::from(body))));
        }
        // Like `(a|b)*`. Outside of the command position only `()` is an operator.
        if b == b'('
            && !cmd_pos
            && !self.input.view.options.sh_glob
            && self.input.peek_raw_n(1) != Some(b')')
        {
            return Ok(None);
        }
        if let Some(operator) = self.input.scan_operator() {
            return Ok(Some(operator));
        }
        let is_brace = !self.input.view.options.ignore_braces
            && match b {
                b'{' => cmd_pos,
                b'}' => self.brace_depth > 0,
                _ => false,
            };
        if is_brace {
            self.input.skip(1);
        }
        Ok(is_brace.then(|| TokenKind::Word(SmallBytes::from_slice(&[b]))))
    }

    /// Reads a word, or returns `None` if it was an alias, whose text is next then.
    fn scan_word_token(&mut self, cmd_pos: bool, mark: Mark) -> Result<Option<Token>, Diagnostic> {
        let (word, quoted) = self.scan_word(cmd_pos, mark)?;
        let span = self.input.finish_span(mark);
        let is_reserved = self.input.view.options.posix_aliases && is_reserved_word(&word);
        if !is_reserved
            && let Some(text) = self
                .input
                .lookup_alias(&word, cmd_pos || self.after_blank_alias)
        {
            self.push_alias(SmallBytes::from(word), text.to_vec(), span);
            return Ok(None);
        }
        if cmd_pos
            && !quoted
            && let Some(command) = self.lookup_suffix_alias(&word)
        {
            let text = [command, b" ", &word].concat();
            self.push_alias(SmallBytes::from(word), text, span);
            return Ok(None);
        }
        let alias_allows_next = self.input.is_at_alias_final_blank();
        let word = TokenKind::Word(SmallBytes::from(word));
        Ok(Some(Token {
            quoted,
            alias_allows_next,
            ..self.input.token(word, mark)
        }))
    }

    fn push_alias(&mut self, name: SmallBytes, text: Vec<u8>, origin: Span) {
        self.last_alias_name = Some(name.clone());
        self.input.push_alias(name, text, origin);
    }

    /// Returns the command for files whose names end like `word`.
    fn lookup_suffix_alias(&self, word: &[u8]) -> Option<&'view [u8]> {
        let has_suffixes = self.input.view.options.alias_mode == AliasMode::GlobalAndSuffix;
        if !has_suffixes || self.input.is_expanding(word) {
            return None;
        }
        let base_start = word.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let dot = word[base_start..]
            .iter()
            .rposition(|&b| b == b'.')
            .filter(|&i| i > 0)
            .map(|i| base_start + i)?;
        let suffix = word.get(dot + 1..).filter(|s| !s.is_empty())?;
        self.input.view.aliases.lookup_suffix(suffix)
    }

    fn scan_word(&mut self, cmd_pos: bool, mark: Mark) -> Result<(Vec<u8>, bool), Diagnostic> {
        let takes_arrays = (cmd_pos || self.in_declaration) && !self.input.in_array_items;
        let (mut out, mut quoted) = (Vec::new(), false);
        let (mut has_glob, mut depth) = (false, 0usize);
        let options = self.input.view.options;
        loop {
            self.input.copy_plain(&mut out);
            let Some(b) = self.input.peek_raw() else {
                break;
            };
            let is_word_start = out.is_empty() || out.last() == Some(&b'=');
            if self.input.is_process_subst_ahead() && (b != b'=' || is_word_start) {
                self.input.copy(2, &mut out);
                self.input.scan_shell_parens(&mut out, mark)?;
                continue;
            }
            if self.input.is_numeric_range_ahead() {
                has_glob = true;
                self.input.scan_numeric_range(&mut out);
                continue;
            }
            if is_meta(b) {
                let is_array =
                    takes_arrays && out.ends_with(b"=") && self.ends_with_assign_op(&out);
                let is_ksh_group = options.ksh_glob
                    && matches!(out.last(), Some(b'?' | b'*' | b'+' | b'@' | b'!'));
                let is_group =
                    !options.sh_glob && (has_glob || self.input.peek_raw_n(1) != Some(b')'));
                if b != b'(' || is_array || !(is_ksh_group || is_group) {
                    break;
                }
                self.input.copy(1, &mut out);
                self.input.scan_pattern_parens(&mut out, mark)?;
                continue;
            }
            if !options.ignore_braces && self.brace_depth > 0 {
                match b {
                    b'{' => depth += 1,
                    b'}' if depth == 0 => break,
                    b'}' => depth -= 1,
                    _ => {}
                }
            }
            if self.input.scan_atom(&mut out, &mut quoted, mark)?.is_some() {
                continue;
            }
            has_glob |= matches!(b, b'*' | b'?' | b'[');
            self.input.copy(1, &mut out);
            if b == b'[' {
                self.scan_bracket_members(&mut out, &mut quoted, mark)?;
            }
        }
        Ok((out, quoted))
    }

    /// Reads the members of a bracket expression, where `(`, `{` and `}` are ordinary characters.
    fn scan_bracket_members(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: Mark,
    ) -> Result<(), Diagnostic> {
        let (start, mut depth) = (out.len(), 0usize);
        while let Some(b) = self.input.peek_raw() {
            match b {
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                _ if is_meta(b) => break,
                _ => {}
            }
            if self.input.scan_atom(out, quoted, mark)?.is_some() {
                continue;
            }
            let is_first = out[start..].iter().all(|m| matches!(m, b'!' | b'^'));
            self.input.copy(1, out);
            if b == b'[' && self.input.peek_raw() == Some(b':') {
                while self
                    .input
                    .peek_raw()
                    .is_some_and(|b| b != b']' && !is_meta(b))
                {
                    self.input.copy(1, out);
                }
                self.input.copy(1, out);
            } else if b == b']' && !is_first {
                break;
            }
        }
        Ok(())
    }

    /// Returns `true` for `name=`, `name+=` and `name[subscript]=`.
    fn ends_with_assign_op(&self, word: &[u8]) -> bool {
        Scanner::split_assignment(SCAN, word).is_some_and(|text| {
            text.value.is_empty()
                && is_valid_ident_with(text.name, self.input.view.options.posix_identifiers)
        })
    }
}

fn is_reserved_word(word: &[u8]) -> bool {
    matches!(
        word,
        b"!" | b"[["
            | b"{"
            | b"}"
            | b"always"
            | b"case"
            | b"coproc"
            | b"declare"
            | b"do"
            | b"done"
            | b"elif"
            | b"else"
            | b"end"
            | b"esac"
            | b"export"
            | b"fi"
            | b"float"
            | b"for"
            | b"foreach"
            | b"function"
            | b"if"
            | b"integer"
            | b"local"
            | b"nocorrect"
            | b"private"
            | b"readonly"
            | b"repeat"
            | b"select"
            | b"then"
            | b"time"
            | b"typeset"
            | b"until"
            | b"while"
    )
}

pub(crate) fn decode_utf8_char_at(bytes: &[u8], pos: usize) -> Option<(char, usize)> {
    let rest = bytes.get(pos..)?;
    let ch = match std::str::from_utf8(rest) {
        Ok(s) => s.chars().next()?,
        Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&rest[..e.valid_up_to()])
            .ok()?
            .chars()
            .next()?,
        Err(_) => return None,
    };
    Some((ch, ch.len_utf8()))
}

pub(crate) fn scan_ident_end(bytes: &[u8], start: usize, posix_identifiers: bool) -> usize {
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            let ok = if i == start {
                b.is_ascii_alphabetic() || b == b'_'
            } else {
                b.is_ascii_alphanumeric() || b == b'_'
            };
            if ok {
                i += 1;
                continue;
            }
            break;
        }
        if posix_identifiers {
            break;
        }
        if let Some((ch, len)) = decode_utf8_char_at(bytes, i)
            && ch.is_alphanumeric()
        {
            i += len;
            continue;
        }
        break;
    }
    i
}

pub(crate) fn is_valid_ident_with(bytes: &[u8], posix_identifiers: bool) -> bool {
    !bytes.is_empty() && scan_ident_end(bytes, 0, posix_identifiers) == bytes.len()
}
