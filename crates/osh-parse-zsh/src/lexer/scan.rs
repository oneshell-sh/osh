use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;

use super::{Lexer, is_extglob_prefix, is_meta};

impl<'src, 'view, 'c> Lexer<'src, 'view, 'c> {
    /// Returns `true` if the upcoming unconsumed input starts an arithmetic `(( ... ))`
    /// command rather than a nested subshell `((cmd); cmd2)`.
    pub fn is_arith_cmd_ahead(&mut self) -> bool {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        self.peek_raw() == Some(b'(')
            && self.peek_raw_n(1) == Some(b'(')
            && self.is_double_paren_arith_ahead(2)
    }

    fn is_double_paren_arith_ahead(&self, start: usize) -> bool {
        let mut i = start;
        let mut depth: usize = 0;
        let mut in_single = false;
        let mut in_double = false;
        while let Some(b) = self.peek_raw_n(i) {
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                i += 2;
                continue;
            }
            if in_double {
                if b == b'"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                b')' => return self.peek_raw_n(i + 1) == Some(b')'),
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Consumes a `(( ... ))` arithmetic body after checking [`Self::is_arith_cmd_ahead`].
    ///
    /// # Errors
    ///
    /// Returns [`Diagnostic`] if `((` is not closed by a matching `))`.
    pub fn read_arith_cmd_body(&mut self) -> Result<(SmallBytes, Span), Diagnostic> {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        let mark = self.mark_start();
        if self.bump_raw() != Some(b'(') || self.bump_raw() != Some(b'(') {
            return Err(Diagnostic::new(
                self.finish_span(mark),
                "expected '((' to start arithmetic command",
            ));
        }
        let mut body = Vec::new();
        let mut depth: usize = 0;
        let mut in_single = false;
        let mut in_double = false;
        while let Some(b) = self.bump_raw() {
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                body.push(b);
                continue;
            }
            if b == b'\\' {
                if self.peek_raw() == Some(b'\n') {
                    self.bump_raw();
                    continue;
                }
                body.push(b);
                if let Some(next) = self.bump_raw() {
                    body.push(next);
                }
                continue;
            }
            if in_double {
                if b == b'"' {
                    in_double = false;
                }
                body.push(b);
                continue;
            }
            match b {
                b'\'' => {
                    in_single = true;
                    body.push(b);
                }
                b'"' => {
                    in_double = true;
                    body.push(b);
                }
                b'(' => {
                    depth += 1;
                    body.push(b);
                }
                b')' if depth > 0 => {
                    depth -= 1;
                    body.push(b);
                }
                b')' => {
                    if self.peek_raw() == Some(b')') {
                        self.bump_raw();
                        return Ok((SmallBytes::from(body), self.finish_span(mark)));
                    }
                    body.push(b);
                }
                _ => body.push(b),
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated '((' arithmetic command",
        ))
    }

    pub(super) fn scan_word(&mut self, in_cond: bool) -> Result<(SmallBytes, bool), Diagnostic> {
        let mut out = Vec::new();
        let mut quoted = false;
        let mut has_glob = false;
        let mut word_brace_depth: usize = 0;
        let mark = self.mark_start();

        if self.starts_process_subst() {
            let dir = self.bump_raw().expect("checked");
            let lp = self.bump_raw().expect("checked");
            out.push(dir);
            out.push(lp);
            self.scan_balanced_parens_shell(&mut out, mark)?;
        }

        while let Some(b) = self.peek_raw() {
            if !in_cond && is_meta(b) {
                if matches!(b, b'<' | b'>') && self.starts_process_subst() {
                    let dir = self.bump_raw().expect("checked");
                    let lp = self.bump_raw().expect("checked");
                    out.push(dir);
                    out.push(lp);
                    self.scan_balanced_parens_shell(&mut out, mark)?;
                    continue;
                }
                if b == b'<' && self.starts_numeric_range_glob() {
                    has_glob = true;
                    while let Some(rb) = self.bump_raw() {
                        out.push(rb);
                        if rb == b'>' {
                            break;
                        }
                    }
                    continue;
                }
                let is_assign_eq =
                    out.last() == Some(&b'=') && super::cond_scan::is_assign_prefix(&out);
                if b == b'('
                    && !is_assign_eq
                    && (has_glob
                        || (self.view.options.ksh_glob && is_extglob_prefix(&out))
                        || (!out.is_empty() && self.peek_raw_n(1) != Some(b')')))
                {
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_balanced_parens(&mut out, mark)?;
                    continue;
                }
                break;
            }
            if !in_cond && !self.view.options.ignore_braces && self.brace_depth > 0 {
                if b == b'{' {
                    word_brace_depth += 1;
                } else if b == b'}' {
                    if word_brace_depth == 0 {
                        break;
                    }
                    word_brace_depth -= 1;
                }
            }
            if in_cond && matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                break;
            }
            match b {
                b'=' if out.last() == Some(&b'=') && self.starts_process_subst() => {
                    out.push(self.bump_raw().expect("="));
                    out.push(self.bump_raw().expect("("));
                    self.scan_balanced_parens_shell(&mut out, mark)?;
                }
                b'\'' => {
                    quoted = true;
                    self.scan_single_quoted(&mut out, mark)?;
                }
                b'"' => {
                    quoted = true;
                    self.scan_double_quoted(&mut out, mark)?;
                }
                b'\\' => {
                    self.bump_raw();
                    if self.peek_raw() == Some(b'\n') {
                        self.bump_raw();
                        continue;
                    }
                    quoted = true;
                    out.push(b'\\');
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'$' => self.scan_dollar(&mut out, &mut quoted, mark, false)?,
                b'`' => self.scan_backtick(&mut out, mark)?,
                b'*' | b'?' => {
                    has_glob = true;
                    out.push(self.bump_raw().expect("checked"));
                }
                b'[' => {
                    has_glob = true;
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_bracket_group(&mut out, mark)?;
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Ok((SmallBytes::from(out), quoted))
    }

    /// Scans a shell word that begins with an already-peeked `(` (such as a Zsh glob group
    /// `(#a1)foo(N)` or `(../)#bar` inside an array literal or `case` scrutinee).
    ///
    /// # Errors
    ///
    /// Returns [`Diagnostic`] on unterminated parens, quotes, or nested substitutions.
    pub(crate) fn scan_word_after_lparen(&mut self) -> Result<(SmallBytes, Span), Diagnostic> {
        let mark = self.mark_start();
        let mut out = vec![b'('];
        self.scan_balanced_parens(&mut out, mark)?;
        let (tail, _quoted) = self.scan_word(false)?;
        out.extend_from_slice(tail.as_bytes());
        Ok((SmallBytes::from(out), self.finish_span(mark)))
    }

    pub(super) fn scan_single_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("opening quote"));
        while let Some(b) = self.bump_raw() {
            out.push(b);
            if b == b'\'' {
                if self.view.options.rc_quotes && self.peek_raw() == Some(b'\'') {
                    out.push(self.bump_raw().expect("rc quote"));
                    continue;
                }
                return Ok(());
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated single-quoted string",
        ))
    }

    fn scan_ansi_c_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("$"));
        out.push(self.bump_raw().expect("'"));
        while let Some(b) = self.bump_raw() {
            out.push(b);
            if b == b'\\' {
                if let Some(esc) = self.bump_raw() {
                    out.push(esc);
                }
            } else if b == b'\'' {
                return Ok(());
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated ANSI-C quoted string",
        ))
    }

    pub(super) fn scan_double_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("opening dquote"));
        while let Some(b) = self.peek_raw() {
            match b {
                b'"' => {
                    out.push(self.bump_raw().expect("closing dquote"));
                    return Ok(());
                }
                b'\\' => {
                    self.bump_raw();
                    if self.peek_raw() == Some(b'\n') {
                        self.bump_raw();
                        continue;
                    }
                    out.push(b'\\');
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'$' => {
                    let mut dummy = false;
                    self.scan_dollar(out, &mut dummy, mark, true)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated double-quoted string",
        ))
    }

    pub(super) fn scan_dollar(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: (usize, Option<Span>),
        in_double: bool,
    ) -> Result<(), Diagnostic> {
        match self.peek_raw_n(1) {
            Some(b'\'') => {
                *quoted = true;
                self.scan_ansi_c_quoted(out, mark)
            }
            Some(b'{') => {
                out.push(self.bump_raw().expect("$"));
                out.push(self.bump_raw().expect("{"));
                self.scan_balanced_braces(out, mark, in_double)
            }
            Some(b'(')
                if self.peek_raw_n(2) == Some(b'(') && self.is_double_paren_arith_ahead(3) =>
            {
                out.push(self.bump_raw().expect("$"));
                out.push(self.bump_raw().expect("("));
                out.push(self.bump_raw().expect("("));
                self.scan_arith_subst(out, mark)
            }
            Some(b'(') => {
                out.push(self.bump_raw().expect("$"));
                out.push(self.bump_raw().expect("("));
                self.scan_balanced_parens_shell(out, mark)
            }
            _ => {
                out.push(self.bump_raw().expect("$"));
                self.scan_unbraced_dollar_tail(out, mark, in_double)
            }
        }
    }

    fn scan_unbraced_dollar_tail(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
        in_double: bool,
    ) -> Result<(), Diagnostic> {
        let mut p = 0usize;
        let mut saw_hash = false;
        while let Some(ch) = self.peek_raw_n(p) {
            match ch {
                b'+' => p += 1,
                b'=' | b'~' | b'^' => {
                    p += 1;
                    if self.peek_raw_n(p) == Some(ch) {
                        p += 1;
                    }
                }
                b'#' => {
                    saw_hash = true;
                    p += 1;
                }
                _ => break,
            }
        }
        match self.peek_raw_n(p) {
            Some(b) if b.is_ascii_alphabetic() || b == b'_' => {
                for _ in 0..p {
                    out.push(self.bump_raw().expect("prefix"));
                }
                while self
                    .peek_raw()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    out.push(self.bump_raw().expect("ident"));
                }
                while self.peek_raw() == Some(b'[') && self.has_balanced_subscript_ahead(in_double)
                {
                    self.scan_unbraced_subscript(out, mark, in_double)?;
                }
            }
            Some(b'*' | b'@') if saw_hash => {
                for _ in 0..=p {
                    out.push(self.bump_raw().expect("prefix+*"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn has_balanced_subscript_ahead(&self, in_double: bool) -> bool {
        if self.peek_raw() != Some(b'[') {
            return false;
        }
        let mut i = 1usize;
        let mut depth = 1usize;
        let mut paren_depth = 0usize;
        let mut brace_depth = 0usize;
        while let Some(b) = self.peek_raw_n(i) {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if !in_double && paren_depth == 0 && brace_depth == 0 {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    return false;
                }
                if b == b'\'' {
                    i += 1;
                    while let Some(c) = self.peek_raw_n(i) {
                        i += 1;
                        if c == b'\'' {
                            break;
                        }
                    }
                    continue;
                }
                if b == b'"' {
                    i += 1;
                    while let Some(c) = self.peek_raw_n(i) {
                        i += 1;
                        if c == b'\\' {
                            i += 1;
                        } else if c == b'"' {
                            break;
                        }
                    }
                    continue;
                }
            } else if in_double && b == b'"' && paren_depth == 0 && brace_depth == 0 {
                return false;
            }
            match b {
                b'$' if self.peek_raw_n(i + 1) == Some(b'{') => {
                    brace_depth += 1;
                    i += 2;
                    continue;
                }
                b'}' if brace_depth > 0 => brace_depth -= 1,
                b'(' => paren_depth += 1,
                b')' if paren_depth > 0 => paren_depth -= 1,
                b'[' if paren_depth == 0 && brace_depth == 0 => depth += 1,
                b']' if paren_depth == 0 && brace_depth == 0 => {
                    depth -= 1;
                    if depth == 0 {
                        return true;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn scan_unbraced_subscript(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
        in_double: bool,
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("["));
        let mut depth = 1usize;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\\' => {
                    out.push(self.bump_raw().expect("\\"));
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'\'' if !in_double => self.scan_single_quoted(out, mark)?,
                b'"' if !in_double => self.scan_double_quoted(out, mark)?,
                b'$' => {
                    let mut dummy = false;
                    self.scan_dollar(out, &mut dummy, mark, in_double)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                b'[' => {
                    depth += 1;
                    out.push(self.bump_raw().expect("["));
                }
                b']' => {
                    depth -= 1;
                    out.push(self.bump_raw().expect("]"));
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Ok(())
    }

    pub(super) fn scan_backtick(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("`"));
        while let Some(b) = self.bump_raw() {
            out.push(b);
            if b == b'\\' {
                if let Some(esc) = self.bump_raw() {
                    out.push(esc);
                }
            } else if b == b'`' {
                return Ok(());
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated backtick command substitution",
        ))
    }

    fn scan_balanced_braces(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
        in_double: bool,
    ) -> Result<(), Diagnostic> {
        let mut depth: usize = 1;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\'' if !in_double => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'\\' => {
                    out.push(self.bump_raw().expect("\\"));
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'$' => {
                    let mut dummy = false;
                    self.scan_dollar(out, &mut dummy, mark, in_double)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                b'{' if !in_double => {
                    depth += 1;
                    out.push(self.bump_raw().expect("{"));
                }
                b'}' => {
                    depth -= 1;
                    out.push(self.bump_raw().expect("}"));
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated '${...}' parameter expansion",
        ))
    }

    fn scan_balanced_parens(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut depth: usize = 1;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\'' => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'\\' => {
                    out.push(self.bump_raw().expect("\\"));
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'$' => {
                    let mut dummy = false;
                    self.scan_dollar(out, &mut dummy, mark, false)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                b'#' if self.view.options.interactive_comments
                    && out
                        .last()
                        .is_none_or(|&p| matches!(p, b' ' | b'\t' | b'\n' | b';')) =>
                {
                    while let Some(cb) = self.peek_raw() {
                        if cb == b'\n' {
                            break;
                        }
                        out.push(self.bump_raw().expect("checked"));
                    }
                }
                b'(' => {
                    depth += 1;
                    out.push(self.bump_raw().expect("("));
                }
                b')' => {
                    depth -= 1;
                    out.push(self.bump_raw().expect(")"));
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated parenthesized substitution",
        ))
    }

    fn scan_arith_subst(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut depth: usize = 0;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\'' => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'\\' => {
                    out.push(self.bump_raw().expect("\\"));
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'(' => {
                    depth += 1;
                    out.push(self.bump_raw().expect("("));
                }
                b')' if depth > 0 => {
                    depth -= 1;
                    out.push(self.bump_raw().expect(")"));
                }
                b')' if self.peek_raw_n(1) == Some(b')') => {
                    out.push(self.bump_raw().expect(")"));
                    out.push(self.bump_raw().expect(")"));
                    return Ok(());
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated '$((...))' arithmetic expansion",
        ))
    }

    fn scan_bracket_group(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut first = true;
        let has_close_before_ws = self.has_bracket_close_before_ws();
        while let Some(b) = self.peek_raw() {
            if matches!(b, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|')
                || (!has_close_before_ws && matches!(b, b'<' | b'>'))
            {
                break;
            }
            if b == b'\\' {
                out.push(self.bump_raw().expect("\\"));
                if let Some(esc) = self.bump_raw() {
                    out.push(esc);
                }
                first = false;
                continue;
            }
            if b == b'\'' {
                self.scan_single_quoted(out, mark)?;
                first = false;
                continue;
            }
            if b == b'"' {
                self.scan_double_quoted(out, mark)?;
                first = false;
                continue;
            }
            if b == b'$' {
                let mut dummy = false;
                self.scan_dollar(out, &mut dummy, mark, false)?;
                first = false;
                continue;
            }
            if b == b'`' {
                self.scan_backtick(out, mark)?;
                first = false;
                continue;
            }
            if b == b'[' && self.peek_raw_n(1) == Some(b':') {
                out.push(self.bump_raw().expect("["));
                out.push(self.bump_raw().expect(":"));
                while let Some(nb) = self.bump_raw() {
                    out.push(nb);
                    if nb == b':' && self.peek_raw() == Some(b']') {
                        out.push(self.bump_raw().expect("]"));
                        break;
                    }
                }
                first = false;
                continue;
            }
            out.push(self.bump_raw().expect("checked"));
            if b == b']' && !first {
                break;
            }
            if !(first && matches!(b, b'!' | b'^')) {
                first = false;
            }
        }
        Ok(())
    }
}
