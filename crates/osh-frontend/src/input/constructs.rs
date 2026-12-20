//! Reads quotes, expansions and groups. Each function copies what it reads to `out`.

use super::{Mark, ShellInput};
use crate::context::Diagnostic;
use crate::scan::{CaseParenTracker, Within};

impl ShellInput<'_, '_, '_> {
    fn unclosed(&self, mark: Mark, close: u8, message: &'static str) -> Diagnostic {
        Diagnostic::unclosed(self.finish_span(mark), close, message)
    }

    /// Reads the quote, escape or expansion that starts here.
    ///
    /// Sets `quoted` if it was a quote. Returns `None` if nothing like that starts here, and
    /// `Some(false)` for an escaped newline, which adds nothing.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the construct does not end.
    pub fn scan_atom(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: Mark,
    ) -> Result<Option<bool>, Diagnostic> {
        self.scan_atom_within(out, quoted, mark, Within::Plain)
    }

    fn scan_atom_within(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: Mark,
        within: Within,
    ) -> Result<Option<bool>, Diagnostic> {
        match self.peek_raw() {
            Some(b'\'') if within == Within::Plain => {
                *quoted = true;
                self.scan_single_quoted(out, mark)?;
            }
            Some(b'"') => {
                *quoted = true;
                self.scan_double_quoted(out, mark)?;
            }
            Some(b'\\') => return Ok(Some(self.scan_backslash(out, quoted))),
            Some(b'$') => self.scan_dollar(out, quoted, mark, within)?,
            Some(b'`') => {
                let message = "unterminated backtick command substitution";
                self.scan_escaped_delim(out, mark, b'`', message)?;
            }
            _ => return Ok(None),
        }
        Ok(Some(true))
    }

    /// Whether an escaped newline goes away in backticks, as Bash does it.
    fn drops_newlines(&self) -> bool {
        !self.in_code && !self.is_zsh()
    }

    fn scan_backslash(&mut self, out: &mut Vec<u8>, quoted: &mut bool) -> bool {
        if self.peek_raw_n(1) == Some(b'\n') {
            if self.in_code {
                self.copy(2, out);
            } else {
                self.skip(2);
            }
            return false;
        }
        *quoted = true;
        self.copy(1, out);
        let esc = self.mb_char_len().max(1);
        self.copy(esc, out);
        true
    }

    fn scan_single_quoted(&mut self, out: &mut Vec<u8>, mark: Mark) -> Result<(), Diagnostic> {
        let options = self.view.options;
        self.copy(1, out);
        loop {
            if self.copy_multibyte(out).is_some() {
                continue;
            }
            let Some(b) = self.bump_raw() else { break };
            if options.csh_junkie_quotes {
                if b == b'\\' && self.peek_raw() == Some(b'\n') {
                    self.copy(1, out);
                    continue;
                }
                if b == b'\n' {
                    return Err(Diagnostic::new(self.finish_span(mark), "unmatched '"));
                }
            }
            out.push(b);
            if b == b'\'' {
                if !options.rc_quotes || self.peek_raw() != Some(b'\'') {
                    return Ok(());
                }
                self.copy(1, out);
            }
        }
        Err(self.unclosed(mark, b'\'', "unterminated single-quoted string"))
    }

    fn scan_double_quoted(&mut self, out: &mut Vec<u8>, mark: Mark) -> Result<(), Diagnostic> {
        let csh_quotes = self.view.options.csh_junkie_quotes;
        self.copy(1, out);
        loop {
            self.copy_plain(out);
            if self.copy_multibyte(out).is_some() {
                continue;
            }
            let Some(b) = self.peek_raw() else { break };
            match b {
                b'"' => {
                    self.copy(1, out);
                    return Ok(());
                }
                b'\n' if csh_quotes => {
                    return Err(Diagnostic::new(self.finish_span(mark), "unmatched \""));
                }
                b'\\' if csh_quotes && self.peek_raw_n(1) == Some(b'\n') => {
                    self.skip(1);
                    self.copy(1, out);
                }
                b'\\' | b'$' | b'`' => {
                    self.scan_atom_within(out, &mut false, mark, Within::Double)?;
                }
                _ => self.copy(1, out),
            }
        }
        Err(self.unclosed(mark, b'"', "unterminated double-quoted string"))
    }

    fn scan_escaped_delim(
        &mut self,
        out: &mut Vec<u8>,
        mark: Mark,
        delim: u8,
        message: &'static str,
    ) -> Result<(), Diagnostic> {
        self.copy(1, out);
        loop {
            if self.copy_multibyte(out).is_some() {
                continue;
            }
            let Some(b) = self.bump_raw() else { break };
            if b == b'\\'
                && delim == b'`'
                && self.peek_raw() == Some(b'\n')
                && self.drops_newlines()
            {
                self.skip(1);
                continue;
            }
            out.push(b);
            if b == delim {
                return Ok(());
            }
            if b == b'\\' {
                let esc = self.mb_char_len().max(1);
                self.copy(esc, out);
            }
        }
        Err(self.unclosed(mark, delim, message))
    }

    fn scan_dollar(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: Mark,
        within: Within,
    ) -> Result<(), Diagnostic> {
        let zsh = self.is_zsh();
        if self.peek_raw_n(1) == Some(b'"') && within == Within::Plain && !zsh {
            // There are no translations, so the `$` has no meaning.
            *quoted = true;
            if self.in_code {
                self.copy(1, out);
            } else {
                self.skip(1);
            }
            return self.scan_double_quoted(out, mark);
        }
        self.copy(1, out);
        match self.peek_raw() {
            Some(b'\'') if within != Within::Double => {
                *quoted = true;
                let message = "unterminated ANSI-C quoted string";
                return self.scan_escaped_delim(out, mark, b'\'', message);
            }
            Some(b'{') => return self.scan_param(out, mark, within),
            _ => {}
        }
        let opener = self.after_escaped_newlines(0);
        match self.peek_raw_n(opener) {
            Some(b'[') => {
                self.skip(opener);
                self.copy(1, out);
                let message = "unterminated '$[...]' arithmetic expansion";
                self.scan_group(out, mark, *b"[]", Within::Plain, true, message)
            }
            Some(b'(') => {
                self.skip(opener);
                let second = self.after_escaped_newlines(1);
                let is_arith =
                    self.peek_raw_n(second) == Some(b'(') && self.is_arith_ahead(second + 1);
                self.copy(1, out);
                if is_arith {
                    self.skip(second - 1);
                    self.copy(1, out);
                    self.scan_arith(out, mark)?;
                    out.extend_from_slice(b"))");
                    return Ok(());
                }
                self.scan_shell_parens(out, mark).map_err(|err| {
                    if zsh {
                        Diagnostic::unclosed(err.span, b')', "parse error near `$('")
                    } else {
                        err
                    }
                })
            }
            _ if zsh => self.scan_unbraced_name(out, mark, within),
            _ => Ok(()),
        }
    }

    fn scan_param(
        &mut self,
        out: &mut Vec<u8>,
        mark: Mark,
        within: Within,
    ) -> Result<(), Diagnostic> {
        // The body of `${ command; }` is not in the quotes around it.
        let is_command = matches!(
            self.peek_raw_n(1),
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'|')
        );
        let posix = !self.is_zsh()
            && (self.view.options.dialect == osh_core::DialectId::Posix
                || self.view.options.posix_aliases);
        let inner = crate::scan::param_inner_within(self.is_zsh(), within, posix, |n| {
            self.peek_raw_n(1 + n)
        });
        let nested = is_command || (self.is_zsh() && inner == Within::Plain);
        let message = if self.is_zsh() {
            "closing brace expected"
        } else {
            "unterminated '${...}' parameter expansion"
        };
        self.copy(1, out);
        if !self.is_zsh() && is_command {
            return self.scan_command_brace(out, mark, message);
        }
        self.scan_group(out, mark, *b"{}", inner, nested, message)
    }

    fn scan_command_brace(
        &mut self,
        out: &mut Vec<u8>,
        mark: Mark,
        message: &'static str,
    ) -> Result<(), Diagnostic> {
        let mut tracker = CaseParenTracker::new();
        if self.peek_raw() == Some(b'|') {
            self.copy(1, out);
        }
        loop {
            if let Some(lead) = self.copy_multibyte(out) {
                tracker.on_word_byte(lead);
                continue;
            }
            let Some(b) = self.peek_raw() else { break };
            if let Some(added) = self.scan_atom(out, &mut false, mark)? {
                if added {
                    tracker.on_opaque_part();
                }
                continue;
            }
            match b {
                b'#' if tracker.is_between_words() => {
                    while self.peek_raw().is_some_and(|c| c != b'\n') {
                        self.copy(1, out);
                    }
                    continue;
                }
                b'<' if self.peek_raw_n(1) == Some(b'<') => {
                    tracker.on_whitespace();
                    let len = tracker.heredocs.operator_len(|n| self.peek_raw_n(n));
                    self.copy(len, out);
                    continue;
                }
                b' ' | b'\t' | b'\r' => tracker.on_whitespace(),
                b'\n' => {
                    tracker.on_newline();
                    self.copy(1, out);
                    let scan = tracker
                        .heredocs
                        .bodies_scan(self.is_zsh(), |n| self.peek_raw_n(n));
                    self.copy(scan.len, out);
                    continue;
                }
                b';' => {
                    if tracker.on_semi(self.peek_raw_n(1)) {
                        self.copy(1, out);
                        if self.starts_with(b";&") {
                            self.copy(1, out);
                        }
                    }
                }
                b'&' | b'|' => tracker.on_amp_or_pipe_byte(b),
                b'(' if tracker.is_at_command()
                    && self.peek_raw_n(1) == Some(b'(')
                    && self.is_arith_ahead(2) =>
                {
                    tracker.on_opaque_part();
                    self.copy(2, out);
                    self.scan_arith(out, mark)?;
                    out.extend_from_slice(b"))");
                    continue;
                }
                b'(' => tracker.on_lparen(),
                b')' => {
                    let _ = tracker.on_rparen(self.peek_raw_n(1));
                }
                b'{' => {
                    let _ = tracker.on_lbrace(self.peek_raw_n(1));
                }
                b'}' => {
                    if tracker.on_rbrace() {
                        self.copy(1, out);
                        return Ok(());
                    }
                }
                other => tracker.on_word_byte(other),
            }
            self.copy(1, out);
        }
        let span = if self.is_zsh() {
            self.finish_span(mark)
        } else {
            self.cursor.span_from(self.cursor.pos())
        };
        Err(Diagnostic::unclosed(span, b'}', message))
    }

    /// Reads the rest of a group after its opener.
    fn scan_group(
        &mut self,
        out: &mut Vec<u8>,
        mark: Mark,
        [opener, closer]: [u8; 2],
        within: Within,
        nested: bool,
        message: &'static str,
    ) -> Result<(), Diagnostic> {
        let mut depth = 1usize;
        loop {
            self.copy_plain(out);
            if self.copy_multibyte(out).is_some() {
                continue;
            }
            let Some(b) = self.peek_raw() else { break };
            if self
                .scan_atom_within(out, &mut false, mark, within)?
                .is_some()
            {
                continue;
            }
            self.copy(1, out);
            if b == closer {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            } else if nested && b == opener {
                depth += 1;
            }
        }
        Err(self.unclosed(mark, closer, message))
    }

    /// Reads a subscript whose `[` is next. It can contain blanks.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the subscript does not end.
    pub fn scan_subscript(&mut self, out: &mut Vec<u8>, mark: Mark) -> Result<(), Diagnostic> {
        self.copy(1, out);
        let message = "unterminated subscript '['";
        self.scan_group(out, mark, *b"[]", Within::Plain, true, message)
    }

    /// Reads a group in a pattern after its `(`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the group does not end.
    pub fn scan_pattern_parens(&mut self, out: &mut Vec<u8>, mark: Mark) -> Result<(), Diagnostic> {
        let message = "unterminated parentheses in a pattern";
        self.scan_group(out, mark, *b"()", Within::Plain, true, message)
    }

    /// Reads arithmetic up to its `))`, which is dropped.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if there is no `))`.
    pub fn scan_arith(&mut self, out: &mut Vec<u8>, mark: Mark) -> Result<(), Diagnostic> {
        let mut depth = 0usize;
        loop {
            if self.copy_multibyte(out).is_some() {
                continue;
            }
            let Some(b) = self.peek_raw() else { break };
            if self.scan_atom(out, &mut false, mark)?.is_some() {
                continue;
            }
            match b {
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                b')' => {
                    let second = self.after_escaped_newlines(1);
                    if self.peek_raw_n(second) == Some(b')') {
                        self.skip(second + 1);
                        return Ok(());
                    }
                }
                _ => {}
            }
            self.copy(1, out);
        }
        Err(self.unclosed(mark, b')', "unterminated '((...))' arithmetic"))
    }

    /// Reads shell code after its `(` up to the `)` that closes it.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if there is no such `)`.
    pub fn scan_shell_parens(&mut self, out: &mut Vec<u8>, mark: Mark) -> Result<(), Diagnostic> {
        let outer = std::mem::replace(&mut self.in_code, true);
        let result = self.scan_code(out, mark);
        self.in_code = outer;
        result
    }

    fn scan_code(&mut self, out: &mut Vec<u8>, mark: Mark) -> Result<(), Diagnostic> {
        let mut tracker = CaseParenTracker::new();
        let expand_aliases = !self.is_zsh()
            && self.view.options.posix_aliases
            && self.view.options.alias_mode != osh_core::AliasMode::Disabled;
        let mut allow_alias = expand_aliases;
        loop {
            if expand_aliases {
                self.pop_exhausted_frames();
                allow_alias |= self.take_ended_with_blank();
                if allow_alias
                    && tracker.is_between_words()
                    && let Some((word, text, origin)) = self.peek_comsub_alias_ahead()
                {
                    let len = word.len();
                    self.skip(len);
                    self.push_alias(osh_core::SmallBytes::from(word), text, origin);
                    continue;
                }
            }
            if let Some(lead) = self.copy_multibyte(out) {
                tracker.on_word_byte(lead);
                allow_alias = false;
                continue;
            }
            let Some(b) = self.peek_raw() else { break };
            if let Some(added) = self.scan_atom(out, &mut false, mark)? {
                if added {
                    tracker.on_opaque_part();
                    allow_alias = false;
                }
                continue;
            }
            match b {
                b'#' if self.view.options.interactive_comments && tracker.is_between_words() => {
                    while self.peek_raw().is_some_and(|b| b != b'\n') {
                        self.copy(1, out);
                    }
                    continue;
                }
                b'<' if self.peek_raw_n(1) == Some(b'<') => {
                    tracker.on_whitespace();
                    let len = tracker.heredocs.operator_len(|n| self.peek_raw_n(n));
                    self.copy(len, out);
                    allow_alias = false;
                    continue;
                }
                b' ' | b'\t' | b'\r' => {
                    tracker.on_whitespace();
                    allow_alias = expand_aliases && tracker.is_at_command();
                }
                b'\n' => {
                    tracker.on_newline();
                    self.copy(1, out);
                    let body_start = self.cursor.pos();
                    let scan = tracker
                        .heredocs
                        .bodies_scan(self.is_zsh(), |n| self.peek_raw_n(n));
                    self.copy(scan.len, out);
                    if scan.skip_before_rparen > 0 {
                        self.skip(scan.skip_before_rparen);
                    }
                    if let Some(delim) = scan.eof_delimited {
                        let delim = osh_core::SmallBytes::from(delim);
                        if scan.closed_by_rparen {
                            self.cursor
                                .set_open_heredoc_at(body_start, self.cursor.pos(), delim);
                        } else {
                            self.cursor.set_open_heredoc(body_start, delim);
                        }
                    }
                    allow_alias = expand_aliases && tracker.is_at_command();
                    continue;
                }
                b';' => {
                    if tracker.on_semi(self.peek_raw_n(1)) {
                        self.copy(1, out);
                        if self.starts_with(b";&") {
                            self.copy(1, out);
                        }
                    }
                    allow_alias = expand_aliases && tracker.is_at_command();
                }
                b'&' | b'|' => {
                    tracker.on_amp_or_pipe();
                    allow_alias = expand_aliases && tracker.is_at_command();
                }
                b'(' if tracker.is_at_command()
                    && self.peek_raw_n(1) == Some(b'(')
                    && self.is_arith_ahead(2) =>
                {
                    tracker.on_opaque_part();
                    self.copy(2, out);
                    self.scan_arith(out, mark)?;
                    out.extend_from_slice(b"))");
                    allow_alias = false;
                    continue;
                }
                b'(' => {
                    tracker.on_lparen();
                    allow_alias = expand_aliases && tracker.is_at_command();
                }
                b')' => {
                    if tracker.on_rparen(self.peek_raw_n(1)) {
                        if !self.is_zsh() && tracker.heredocs.pending_len() > 0 {
                            self.cursor.set_comsub_unterminated_heredoc(
                                self.cursor.pos(),
                                tracker.heredocs.pending_len(),
                            );
                        }
                        self.copy(1, out);
                        return Ok(());
                    }
                    allow_alias = false;
                }
                other => {
                    tracker.on_word_byte(other);
                    allow_alias = false;
                }
            }
            self.copy(1, out);
        }
        let span = if self.is_zsh() {
            self.finish_span(mark)
        } else {
            self.cursor.span_from(self.cursor.pos())
        };
        Err(Diagnostic::unclosed(
            span,
            b')',
            "unterminated parenthesized substitution",
        ))
    }

    fn peek_comsub_alias_ahead(&self) -> Option<(Vec<u8>, Vec<u8>, osh_core::Span)> {
        let mut word = Vec::new();
        let mut i = 0;
        while let Some(b) = self.peek_raw_n(i) {
            if crate::scan::is_meta(b) {
                break;
            }
            if matches!(b, b'\'' | b'"' | b'\\' | b'$' | b'`') {
                return None;
            }
            word.push(b);
            i += 1;
        }
        if word.is_empty()
            || matches!(
                word.as_slice(),
                b"!" | b"{"
                    | b"}"
                    | b"case"
                    | b"do"
                    | b"done"
                    | b"elif"
                    | b"else"
                    | b"esac"
                    | b"fi"
                    | b"for"
                    | b"if"
                    | b"in"
                    | b"then"
                    | b"until"
                    | b"while"
                    | b"[["
                    | b"]]"
                    | b"coproc"
                    | b"function"
                    | b"select"
                    | b"time"
            )
        {
            return None;
        }
        let text = self.lookup_alias(&word, true)?.to_vec();
        Some((word, text, self.current_span()))
    }

    /// Reads what can follow a `$` in Zsh without braces: operators, a name and its subscripts.
    fn scan_unbraced_name(
        &mut self,
        out: &mut Vec<u8>,
        mark: Mark,
        within: Within,
    ) -> Result<(), Diagnostic> {
        let multibyte = !self.view.options.posix_identifiers;
        let is_start = |b: u8| b.is_ascii_alphabetic() || b == b'_' || (multibyte && b >= 0x80);
        let (mut operators, mut saw_hash) = (0usize, false);
        while let Some(b) = self.peek_raw_n(operators) {
            match b {
                b'+' => {}
                b'=' | b'~' | b'^' => {
                    operators += usize::from(self.peek_raw_n(operators + 1) == Some(b));
                }
                b'#' => saw_hash = true,
                _ => break,
            }
            operators += 1;
        }
        match self.peek_raw_n(operators) {
            Some(b) if is_start(b) => {
                self.copy(operators, out);
                while self
                    .peek_raw()
                    .is_some_and(|b| is_start(b) || b.is_ascii_digit())
                {
                    self.copy(1, out);
                }
                let in_double = within != Within::Plain;
                while self.peek_raw() == Some(b'[') && self.has_balanced_subscript_ahead(in_double)
                {
                    self.scan_unbraced_subscript(out, mark, in_double)?;
                }
            }
            Some(b'*' | b'@') if saw_hash => self.copy(operators + 1, out),
            _ => {}
        }
        Ok(())
    }

    fn scan_unbraced_subscript(
        &mut self,
        out: &mut Vec<u8>,
        mark: Mark,
        in_double: bool,
    ) -> Result<(), Diagnostic> {
        self.copy(1, out);
        let mut depth = 1usize;
        while let Some(b) = self.peek_raw() {
            // The `"` around the expansion can end in the subscript.
            let is_text = in_double && matches!(b, b'"' | b'\'');
            let within = if in_double {
                Within::DoubleParam
            } else {
                Within::Plain
            };
            if !is_text
                && self
                    .scan_atom_within(out, &mut false, mark, within)?
                    .is_some()
            {
                continue;
            }
            self.copy(1, out);
            match b {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn has_balanced_subscript_ahead(&self, in_double: bool) -> bool {
        let (mut i, mut brackets, mut parens, mut braces) = (1usize, 1usize, 0usize, 0usize);
        while let Some(b) = self.peek_raw_n(i) {
            let is_top = parens == 0 && braces == 0;
            match b {
                b'\\' => i += 1,
                b' ' | b'\t' | b'\r' | b'\n' if is_top && !in_double => return false,
                b'"' if is_top && in_double => return false,
                b'\'' | b'"' if is_top && !in_double => {
                    i += 1;
                    while let Some(c) = self.peek_raw_n(i) {
                        if c == b {
                            break;
                        }
                        i += 1 + usize::from(b == b'"' && c == b'\\');
                    }
                }
                b'$' if self.peek_raw_n(i + 1) == Some(b'{') => {
                    braces += 1;
                    i += 1;
                }
                b'}' if braces > 0 => braces -= 1,
                b'(' => parens += 1,
                b')' if parens > 0 => parens -= 1,
                b'[' if is_top => brackets += 1,
                b']' if is_top => {
                    brackets -= 1;
                    if brackets == 0 {
                        return true;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }
}
