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
        let (mut i, mut depth, mut in_single, mut in_double) = (start, 0usize, false, false);
        while let Some(b) = self.peek_raw_n(i) {
            if in_single {
                in_single = b != b'\'';
                i += 1;
                continue;
            }
            if b == b'\\' {
                i += 2;
                continue;
            }
            if in_double {
                in_double = b != b'"';
                i += 1;
                continue;
            }
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                b')' => {
                    let mut k = i + 1;
                    while self.peek_raw_n(k) == Some(b'\\') && self.peek_raw_n(k + 1) == Some(b'\n')
                    {
                        k += 2;
                    }
                    return self.peek_raw_n(k) == Some(b')');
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
        let (mut body, mut depth, mut in_single, mut in_double) =
            (Vec::new(), 0usize, false, false);
        while let Some(b) = self.bump_raw() {
            if in_single {
                in_single = b != b'\'';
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
                in_double = b != b'"';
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
                b')' if self.peek_raw() == Some(b')') => {
                    self.bump_raw();
                    return Ok((SmallBytes::from(body), self.finish_span(mark)));
                }
                _ => body.push(b),
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b')',
            "unterminated '((' arithmetic command",
        ))
    }

    pub(super) fn scan_backslash(&mut self, out: &mut Vec<u8>, quoted: &mut bool) -> bool {
        self.bump_raw();
        if self.peek_raw() == Some(b'\n') {
            self.bump_raw();
            return false;
        }
        *quoted = true;
        out.push(b'\\');
        if let Some(esc) = self.bump_raw() {
            out.push(esc);
        }
        true
    }

    /// Scans one quote, backslash escape, `$` expansion, or backtick if present at the cursor.
    /// Returns `Ok(Some(emitted))` if a construct was consumed (`emitted = false` for `\<nl>`).
    pub(super) fn try_scan_shell_atom(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: (usize, Option<Span>),
        in_double: bool,
        allow_single: bool,
        allow_double: bool,
    ) -> Result<Option<bool>, Diagnostic> {
        match self.peek_raw() {
            Some(b'\'') if allow_single => {
                *quoted = true;
                self.scan_single_quoted(out, mark)?;
                Ok(Some(true))
            }
            Some(b'"') if allow_double => {
                *quoted = true;
                self.scan_double_quoted(out, mark)?;
                Ok(Some(true))
            }
            Some(b'\\') => Ok(Some(self.scan_backslash(out, quoted))),
            Some(b'$') => {
                self.scan_dollar(out, quoted, mark, in_double)?;
                Ok(Some(true))
            }
            Some(b'`') => {
                self.scan_backtick(out, mark)?;
                Ok(Some(true))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn scan_word(&mut self, in_cond: bool) -> Result<(SmallBytes, bool), Diagnostic> {
        let (mut out, mut quoted, mut has_glob, mut word_brace_depth) =
            (Vec::new(), false, false, 0usize);
        let mark = self.mark_start();

        if self.starts_process_subst() {
            out.push(self.bump_raw().expect("checked"));
            out.push(self.bump_raw().expect("checked"));
            self.scan_balanced_parens_shell(&mut out, mark)?;
        }

        while let Some(b) = self.peek_raw() {
            if !in_cond && is_meta(b) {
                if matches!(b, b'<' | b'>') && self.starts_process_subst() {
                    out.push(self.bump_raw().expect("checked"));
                    out.push(self.bump_raw().expect("checked"));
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
                let is_assign_eq = out.last() == Some(&b'=')
                    && super::cond_scan::is_assign_prefix(
                        &out,
                        self.view.options.posix_identifiers,
                    );
                if b == b'('
                    && !is_assign_eq
                    && ((self.view.options.ksh_glob && is_extglob_prefix(&out))
                        || (!self.view.options.sh_glob
                            && (has_glob || (!out.is_empty() && self.peek_raw_n(1) != Some(b')')))))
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
            if b == b'=' && out.last() == Some(&b'=') && self.starts_process_subst() {
                out.push(self.bump_raw().expect("="));
                out.push(self.bump_raw().expect("("));
                self.scan_balanced_parens_shell(&mut out, mark)?;
                continue;
            }
            if self
                .try_scan_shell_atom(&mut out, &mut quoted, mark, false, true, true)?
                .is_some()
            {
                continue;
            }
            match b {
                b'*' | b'?' => {
                    has_glob = true;
                    out.push(self.bump_raw().expect("checked"));
                }
                b'[' => {
                    has_glob = true;
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_bracket_group_inner(&mut out, mark, false)?;
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Ok((SmallBytes::from(out), quoted))
    }

    /// Scans a shell word that begins with an already-peeked `(`.
    pub(crate) fn scan_word_after_lparen(&mut self) -> Result<(SmallBytes, Span), Diagnostic> {
        let mark = self.mark_start();
        let mut out = vec![b'('];
        self.scan_balanced_parens(&mut out, mark)?;
        let (tail, _quoted) = self.scan_word(false)?;
        out.extend_from_slice(tail.as_bytes());
        Ok((SmallBytes::from(out), self.finish_span(mark)))
    }

    pub(super) fn scan_dollar(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: (usize, Option<Span>),
        in_double: bool,
    ) -> Result<(), Diagnostic> {
        let mut after_dollar = 1usize;
        while self.peek_raw_n(after_dollar) == Some(b'\\')
            && self.peek_raw_n(after_dollar + 1) == Some(b'\n')
        {
            after_dollar += 2;
        }
        match self.peek_raw_n(after_dollar) {
            Some(b'\'') if after_dollar == 1 && !in_double => {
                *quoted = true;
                out.push(self.bump_raw().expect("$"));
                self.scan_escaped_delim(out, mark, b'\'', "unterminated ANSI-C quoted string")
            }
            Some(b'{') if after_dollar == 1 => {
                out.push(self.bump_raw().expect("$"));
                out.push(self.bump_raw().expect("{"));
                self.scan_balanced_delim(
                    out,
                    mark,
                    b'{',
                    b'}',
                    in_double,
                    !in_double,
                    true,
                    Some("unterminated '${...}' parameter expansion"),
                )
            }
            Some(b'[') => {
                out.push(self.bump_raw().expect("$"));
                for _ in 1..after_dollar {
                    self.bump_raw();
                }
                out.push(self.bump_raw().expect("["));
                self.scan_bracket_arith_subst(out, mark)
            }
            Some(b'(') => {
                out.push(self.bump_raw().expect("$"));
                for _ in 1..after_dollar {
                    self.bump_raw();
                }
                let mut k = 1usize;
                while self.peek_raw_n(k) == Some(b'\\') && self.peek_raw_n(k + 1) == Some(b'\n') {
                    k += 2;
                }
                let is_arith =
                    self.peek_raw_n(k) == Some(b'(') && self.is_double_paren_arith_ahead(k + 1);
                out.push(self.bump_raw().expect("("));
                if is_arith {
                    for _ in 0..(k - 1) {
                        self.bump_raw();
                    }
                    out.push(self.bump_raw().expect("("));
                    self.scan_arith_subst(out, mark)
                } else {
                    self.scan_balanced_parens_shell(out, mark)
                        .map_err(|d| Diagnostic::unclosed(d.span, b')', "parse error near `$('"))
                }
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
        let (mut p, mut saw_hash) = (0usize, false);
        while let Some(ch) = self.peek_raw_n(p) {
            match ch {
                b'+' => p += 1,
                b'=' | b'~' | b'^' => {
                    p += 1 + usize::from(self.peek_raw_n(p + 1) == Some(ch));
                }
                b'#' => {
                    saw_hash = true;
                    p += 1;
                }
                _ => break,
            }
        }
        let allow_mb = !self.view.options.posix_identifiers;
        match self.peek_raw_n(p) {
            Some(b) if b.is_ascii_alphabetic() || b == b'_' || (allow_mb && b >= 0x80) => {
                for _ in 0..p {
                    out.push(self.bump_raw().expect("prefix"));
                }
                while self.peek_raw().is_some_and(|c| {
                    c.is_ascii_alphanumeric() || c == b'_' || (allow_mb && c >= 0x80)
                }) {
                    out.push(self.bump_raw().expect("ident"));
                }
                while self.peek_raw() == Some(b'[') && self.has_balanced_subscript_ahead(in_double)
                {
                    out.push(self.bump_raw().expect("["));
                    self.scan_balanced_delim(
                        out, mark, b'[', b']', in_double, !in_double, !in_double, None,
                    )?;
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
        let (mut i, mut depth, mut paren_depth, mut brace_depth) = (1usize, 1usize, 0usize, 0usize);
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

    pub(super) fn scan_escaped_delim(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
        delim: u8,
        err_msg: &'static str,
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("opening delim"));
        while let Some(b) = self.bump_raw() {
            out.push(b);
            if b == b'\\' {
                if let Some(esc) = self.bump_raw() {
                    out.push(esc);
                }
            } else if b == delim {
                return Ok(());
            }
        }
        Err(Diagnostic::unclosed(self.finish_span(mark), delim, err_msg))
    }

    pub(super) fn scan_backtick(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        self.scan_escaped_delim(
            out,
            mark,
            b'`',
            "unterminated backtick command substitution",
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared balanced-delimiter scanner parameterizes quoting and error handling"
    )]
    fn scan_balanced_delim(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
        open: u8,
        close: u8,
        in_double: bool,
        allow_single: bool,
        allow_double: bool,
        unterminated_err: Option<&'static str>,
    ) -> Result<(), Diagnostic> {
        let mut depth: usize = 1;
        let mut dummy = false;
        while let Some(b) = self.peek_raw() {
            if self
                .try_scan_shell_atom(out, &mut dummy, mark, in_double, allow_single, allow_double)?
                .is_some()
            {
                continue;
            }
            if b == open && (!in_double || open != b'{') {
                depth += 1;
                out.push(self.bump_raw().expect("open"));
            } else if b == close {
                depth -= 1;
                out.push(self.bump_raw().expect("close"));
                if depth == 0 {
                    return Ok(());
                }
            } else {
                out.push(self.bump_raw().expect("checked"));
            }
        }
        match unterminated_err {
            Some(msg) => Err(Diagnostic::unclosed(self.finish_span(mark), close, msg)),
            None => Ok(()),
        }
    }

    fn scan_balanced_parens(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let (mut depth, mut dummy) = (1usize, false);
        while let Some(b) = self.peek_raw() {
            if self
                .try_scan_shell_atom(out, &mut dummy, mark, false, true, true)?
                .is_some()
            {
                continue;
            }
            match b {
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
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b')',
            "unterminated parenthesized substitution",
        ))
    }

    fn scan_arith_subst(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let (mut depth, mut dummy) = (0usize, false);
        while let Some(b) = self.peek_raw() {
            match b {
                b'\'' => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'\\' => {
                    self.scan_backslash(out, &mut dummy);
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
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b')',
            "unterminated '$((...))' arithmetic expansion",
        ))
    }

    fn scan_bracket_arith_subst(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let (mut depth, mut dummy) = (0usize, false);
        while let Some(b) = self.peek_raw() {
            match b {
                b'\'' => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'`' => self.scan_escaped_delim(
                    out,
                    mark,
                    b'`',
                    "unterminated backtick command substitution",
                )?,
                b'$' => self.scan_dollar(out, &mut dummy, mark, false)?,
                b'\\' => {
                    self.scan_backslash(out, &mut dummy);
                }
                b'[' => {
                    depth += 1;
                    out.push(self.bump_raw().expect("["));
                }
                b']' if depth > 0 => {
                    depth -= 1;
                    out.push(self.bump_raw().expect("]"));
                }
                b']' => {
                    out.push(self.bump_raw().expect("]"));
                    return Ok(());
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b']',
            "unterminated '$[...]' arithmetic expansion",
        ))
    }

    pub(super) fn scan_bracket_group_inner(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
        is_cond: bool,
    ) -> Result<(), Diagnostic> {
        let mut first = true;
        let has_close_before_ws = is_cond || self.has_bracket_close_before_ws();
        let mut dummy = false;
        while let Some(b) = self.peek_raw() {
            let stop = if is_cond {
                matches!(b, b' ' | b'\t' | b'\n' | b'\r')
            } else {
                matches!(b, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|')
                    || (!has_close_before_ws && matches!(b, b'<' | b'>'))
            };
            if stop {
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
            if (!is_cond || b != b'`')
                && matches!(b, b'\'' | b'"' | b'$' | b'`')
                && self
                    .try_scan_shell_atom(out, &mut dummy, mark, false, true, true)?
                    .is_some()
            {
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
