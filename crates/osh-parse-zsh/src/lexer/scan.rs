use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;

use super::{Lexer, is_extglob_prefix, is_meta};

impl<'src, 'view, 'c> Lexer<'src, 'view, 'c> {
    /// Returns `true` if the upcoming unconsumed input starts an arithmetic `(( ... ))`
    /// command rather than a nested subshell `((cmd); cmd2)`.
    pub fn is_arith_cmd_ahead(&mut self) -> bool {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        if self.peek_raw() != Some(b'(') || self.peek_raw_n(1) != Some(b'(') {
            return false;
        }
        let mut i = 2usize;
        let mut depth: usize = 2;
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
                b')' => {
                    if depth == 2 {
                        return self.peek_raw_n(i + 1) == Some(b')');
                    }
                    depth -= 1;
                }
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
        let mark = self.mark_start();

        if self.starts_process_subst() {
            let dir = self.bump_raw().expect("checked");
            let lp = self.bump_raw().expect("checked");
            out.push(dir);
            out.push(lp);
            self.scan_balanced_parens(&mut out, mark)?;
        }

        while let Some(b) = self.peek_raw() {
            if !in_cond && is_meta(b) {
                if b == b'('
                    && (has_glob || (self.view.options.ksh_glob && is_extglob_prefix(&out)))
                {
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_balanced_parens(&mut out, mark)?;
                    continue;
                }
                break;
            }
            if in_cond && matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                break;
            }
            match b {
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
                b'$' => self.scan_dollar(&mut out, &mut quoted, mark)?,
                b'`' => self.scan_backtick(&mut out, mark)?,
                b'*' | b'?' => {
                    has_glob = true;
                    out.push(self.bump_raw().expect("checked"));
                }
                b'[' => {
                    has_glob = true;
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_bracket_group(&mut out);
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Ok((SmallBytes::from(out), quoted))
    }

    pub(super) fn scan_cond_word(
        &mut self,
        allow_regex_parens: bool,
    ) -> Result<(SmallBytes, bool), Diagnostic> {
        let mut out = Vec::new();
        let mut quoted = false;
        let mark = self.mark_start();
        let mut paren_depth: usize = 0;

        while let Some(b) = self.peek_raw() {
            if paren_depth == 0 {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                if !allow_regex_parens
                    && (b == b'('
                        || b == b')'
                        || (b == b'&' && self.peek_raw_n(1) == Some(b'&'))
                        || (b == b'|' && self.peek_raw_n(1) == Some(b'|')))
                {
                    break;
                }
                if allow_regex_parens && b == b')' {
                    break;
                }
            }
            match b {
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
                b'$' => self.scan_dollar(&mut out, &mut quoted, mark)?,
                b'`' => self.scan_backtick(&mut out, mark)?,
                b'(' if allow_regex_parens => {
                    paren_depth += 1;
                    out.push(self.bump_raw().expect("checked"));
                }
                b')' if allow_regex_parens && paren_depth > 0 => {
                    paren_depth -= 1;
                    out.push(self.bump_raw().expect("checked"));
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Ok((SmallBytes::from(out), quoted))
    }

    fn scan_single_quoted(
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

    fn scan_double_quoted(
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
                    self.scan_dollar(out, &mut dummy, mark)?;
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

    fn scan_dollar(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        match self.peek_raw_n(1) {
            Some(b'\'') => {
                *quoted = true;
                self.scan_ansi_c_quoted(out, mark)
            }
            Some(b'{') => {
                out.push(self.bump_raw().expect("$"));
                out.push(self.bump_raw().expect("{"));
                self.scan_balanced_braces(out, mark)
            }
            Some(b'(') if self.peek_raw_n(2) == Some(b'(') => {
                out.push(self.bump_raw().expect("$"));
                out.push(self.bump_raw().expect("("));
                out.push(self.bump_raw().expect("("));
                self.scan_arith_subst(out, mark)
            }
            Some(b'(') => {
                out.push(self.bump_raw().expect("$"));
                out.push(self.bump_raw().expect("("));
                self.scan_balanced_parens(out, mark)
            }
            _ => {
                out.push(self.bump_raw().expect("$"));
                Ok(())
            }
        }
    }

    fn scan_backtick(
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
                    self.scan_dollar(out, &mut dummy, mark)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                b'{' => {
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
                    self.scan_dollar(out, &mut dummy, mark)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                b'#' if self.view.options.interactive_comments
                    && out
                        .last()
                        .is_none_or(|&p| matches!(p, b' ' | b'\t' | b'\n' | b';' | b'(')) =>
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

    fn scan_bracket_group(&mut self, out: &mut Vec<u8>) {
        let mut first = true;
        while let Some(b) = self.peek_raw() {
            if matches!(b, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|') {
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
    }
}
