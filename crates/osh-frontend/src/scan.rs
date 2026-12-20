//! Finds where quotes, expansions and brackets end, for every dialect.
//!
//! These functions read source text without parsing it. They return `None` when the construct does
//! not end in the text.

mod case_paren;
mod heredoc;
mod multibyte;

pub use case_paren::CaseParenTracker;
pub(crate) use multibyte::MultibyteEncoding;
pub use osh_core::{is_ident_cont, is_ident_start, is_valid_ident};

/// Returns `true` if `b` ends a word when it is not quoted.
#[inline]
#[must_use]
pub const fn is_meta(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
    )
}

/// Returns `true` if `b` is an ordinary character in every place of every dialect.
#[inline]
#[must_use]
pub const fn is_plain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-' | b',' | b':') || b >= 0x80
}

/// Returns the index after the `'` that closes the one at `open`.
#[must_use]
pub fn skip_single_quoted(bytes: &[u8], open: usize) -> Option<usize> {
    let rel = bytes.get(open + 1..)?.iter().position(|&b| b == b'\'')?;
    Some(open + 2 + rel)
}

/// Returns the index after the `'` that closes the `$'` at `dollar`.
#[must_use]
pub fn skip_ansi_c_quoted(bytes: &[u8], dollar: usize) -> Option<usize> {
    skip_escaped_delim(bytes, dollar + 2, b'\'')
}

/// Returns the index after the `` ` `` that closes the one at `open`.
#[must_use]
pub fn skip_backtick(bytes: &[u8], open: usize) -> Option<usize> {
    skip_escaped_delim(bytes, open + 1, b'`')
}

fn skip_escaped_delim(bytes: &[u8], mut i: usize, delim: u8) -> Option<usize> {
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == delim => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// What surrounds the text that a scan reads.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) enum Within {
    /// No quotes.
    Plain,
    /// A double-quoted string. A `'` is an ordinary character.
    Double,
    /// `${...}` in a double-quoted string. A `'` is an ordinary character, but `$'...'` is quoted.
    DoubleParam,
}

/// Scans source text of one dialect.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Scanner {
    /// Zsh pairs up `{` and `}` inside `${...}`, so `${x:-{}` does not end there.
    zsh: bool,
}

/// The parts of an assignment.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct AssignText<'t> {
    pub name: &'t [u8],
    pub subscript: Option<&'t [u8]>,
    /// Whether the operator is `+=`.
    pub append: bool,
    pub value: &'t [u8],
}

impl Scanner {
    pub const BASH: Self = Self { zsh: false };
    pub const ZSH: Self = Self { zsh: true };

    /// Skips an escaped character, a quoted string or an expansion that starts at `i`.
    ///
    /// Returns `None` if nothing like that starts there, and `Some(None)` if it does not end.
    #[inline]
    fn skip_atom(self, bytes: &[u8], i: usize, within: Within) -> Option<Option<usize>> {
        self.skip_atom_in(bytes, i, within, false)
    }

    #[inline]
    fn skip_atom_in(
        self,
        bytes: &[u8],
        i: usize,
        within: Within,
        posix: bool,
    ) -> Option<Option<usize>> {
        let after = |end: Option<usize>| Some(end.map(|end| end + 1));
        match bytes[i] {
            b'\\' => Some(Some((i + 2).min(bytes.len()))),
            b'\'' if within == Within::Plain => Some(skip_single_quoted(bytes, i)),
            b'"' => Some(self.skip_double_quoted_in(bytes, i, posix)),
            b'`' => Some(skip_backtick(bytes, i)),
            b'$' => match bytes.get(i + 1)? {
                b'\'' if within != Within::Double => Some(skip_ansi_c_quoted(bytes, i)),
                b'{' => after(self.find_matching_param_brace_in(
                    bytes,
                    i + 1,
                    within != Within::Plain,
                    posix,
                )),
                b'[' => after(self.find_bracket_arith_end(bytes, i + 2)),
                b'(' => {
                    if bytes.get(i + 2) == Some(&b'(')
                        && let Some(end) = self.find_arith_end(bytes, i + 3)
                    {
                        return Some(Some(end + 2));
                    }
                    after(self.find_matching_paren_shell(bytes, i + 1))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Skips an escaped character, a quoted string or an expansion that starts at `i`.
    ///
    /// With `in_double`, the text is in a `${...}` in a double-quoted string. Returns `None` if
    /// nothing like that starts there, and `Some(None)` if it does not end.
    #[must_use]
    pub fn try_skip_atom(self, bytes: &[u8], i: usize, in_double: bool) -> Option<Option<usize>> {
        self.skip_atom(bytes, i, self.param_context(in_double))
    }

    const fn param_context(self, in_double: bool) -> Within {
        if in_double && self.zsh {
            Within::DoubleParam
        } else {
            Within::Plain
        }
    }

    /// Returns the index after the `"` that closes the one at `open`.
    #[must_use]
    pub fn skip_double_quoted(self, bytes: &[u8], open: usize) -> Option<usize> {
        self.skip_double_quoted_in(bytes, open, false)
    }

    fn skip_double_quoted_in(self, bytes: &[u8], open: usize, posix: bool) -> Option<usize> {
        let mut i = open + 1;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                return Some(i + 1);
            }
            i = match self.skip_atom_in(bytes, i, Within::Double, posix) {
                Some(end) => end?,
                None => i + 1,
            };
        }
        None
    }

    /// Returns the index of the `}` that closes the `${` whose `{` is at `open`.
    #[must_use]
    pub fn find_matching_param_brace(
        self,
        bytes: &[u8],
        open: usize,
        in_double: bool,
    ) -> Option<usize> {
        self.find_matching_param_brace_in(bytes, open, in_double, false)
    }

    /// Like [`Scanner::find_matching_param_brace`], applying POSIX double-quoted rules when `posix`.
    #[must_use]
    pub fn find_matching_param_brace_in(
        self,
        bytes: &[u8],
        open: usize,
        in_double: bool,
        posix: bool,
    ) -> Option<usize> {
        let is_command = matches!(
            bytes.get(open + 1),
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'|')
        );
        if !self.zsh && is_command {
            return self.find_matching_command_brace(bytes, open);
        }
        let outer = if in_double {
            Within::Double
        } else {
            Within::Plain
        };
        let within =
            param_inner_within(self.zsh, outer, posix, |n| bytes.get(open + 1 + n).copied());
        let nested = is_command || (self.zsh && !in_double);
        self.find_close_in(bytes, open, *b"{}", within, nested, posix)
    }

    fn find_matching_command_brace(self, bytes: &[u8], open: usize) -> Option<usize> {
        if bytes.get(open) != Some(&b'{') {
            return None;
        }
        let mut tracker = CaseParenTracker::new();
        let mut i = open + 1;
        if bytes.get(i) == Some(&b'|') {
            i += 1;
        }
        while i < bytes.len() {
            if let Some(end) = self.skip_atom(bytes, i, Within::Plain) {
                tracker.on_opaque_part();
                i = end?;
                continue;
            }
            match bytes[i] {
                b'#' if tracker.is_between_words() => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'<' if bytes.get(i + 1) == Some(&b'<') => {
                    tracker.on_whitespace();
                    let rest = &bytes[i..];
                    i += tracker.heredocs.operator_len(|n| rest.get(n).copied());
                    continue;
                }
                b' ' | b'\t' | b'\r' => tracker.on_whitespace(),
                b'\n' => {
                    tracker.on_newline();
                    let rest = &bytes[i + 1..];
                    i += tracker
                        .heredocs
                        .bodies_len(self.zsh, |n| rest.get(n).copied());
                }
                b';' => {
                    if tracker.on_semi(bytes.get(i + 1).copied()) {
                        i += 1 + usize::from(bytes[i + 1..].starts_with(b";&"));
                    }
                }
                b'&' | b'|' => tracker.on_amp_or_pipe_byte(bytes[i]),
                b'(' if tracker.is_at_command()
                    && bytes.get(i + 1) == Some(&b'(')
                    && let Some(end) = self.find_arith_end(bytes, i + 2) =>
                {
                    tracker.on_opaque_part();
                    i = end + 2;
                    continue;
                }
                b'(' => tracker.on_lparen(),
                b')' => {
                    let _ = tracker.on_rparen(bytes.get(i + 1).copied());
                }
                b'{' => {
                    let _ = tracker.on_lbrace(bytes.get(i + 1).copied());
                }
                b'}' => {
                    if tracker.on_rbrace() {
                        return Some(i);
                    }
                }
                other => tracker.on_word_byte(other),
            }
            i += 1;
        }
        None
    }

    /// Returns the index of the `}` that closes the `{` at `open`.
    #[must_use]
    pub fn find_matching_brace(self, bytes: &[u8], open: usize) -> Option<usize> {
        self.find_close(bytes, open, *b"{}", Within::Plain, true)
    }

    /// Returns the index of the `)` that closes the `(` at `open`, outside shell code.
    #[must_use]
    pub fn find_matching_paren(self, bytes: &[u8], open: usize) -> Option<usize> {
        self.find_close(bytes, open, *b"()", Within::Plain, true)
    }

    /// Returns the index of the `]` that closes the `[` at `open`.
    #[must_use]
    pub fn find_matching_bracket(self, bytes: &[u8], open: usize) -> Option<usize> {
        self.find_close(bytes, open, *b"[]", Within::Plain, true)
    }

    fn find_close(
        self,
        bytes: &[u8],
        open: usize,
        delims: [u8; 2],
        within: Within,
        nested: bool,
    ) -> Option<usize> {
        self.find_close_in(bytes, open, delims, within, nested, false)
    }

    fn find_close_in(
        self,
        bytes: &[u8],
        open: usize,
        [opener, closer]: [u8; 2],
        within: Within,
        nested: bool,
        posix: bool,
    ) -> Option<usize> {
        if bytes.get(open) != Some(&opener) {
            return None;
        }
        let mut depth = 1usize;
        let mut i = open + 1;
        while i < bytes.len() {
            if let Some(end) = self.skip_atom_in(bytes, i, within, posix) {
                i = end?;
                continue;
            }
            if bytes[i] == closer {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            } else if nested && bytes[i] == opener {
                depth += 1;
            }
            i += 1;
        }
        None
    }

    /// Returns the index of the `))` that ends the arithmetic that starts at `start`.
    #[must_use]
    pub fn find_arith_end(self, bytes: &[u8], start: usize) -> Option<usize> {
        let end = self.find_unmatched(bytes, start, b'(', b')')?;
        (bytes.get(end + 1) == Some(&b')')).then_some(end)
    }

    /// Returns the index of the `]` that ends the `$[...]` whose expression starts at `start`.
    #[must_use]
    pub fn find_bracket_arith_end(self, bytes: &[u8], start: usize) -> Option<usize> {
        self.find_unmatched(bytes, start, b'[', b']')
    }

    fn find_unmatched(self, bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
        let (mut depth, mut i) = (0usize, start);
        while i < bytes.len() {
            if let Some(end) = self.skip_atom(bytes, i, Within::Plain) {
                i = end?;
                continue;
            }
            if bytes[i] == open {
                depth += 1;
            } else if bytes[i] == close {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            i += 1;
        }
        None
    }

    /// Returns the index of the `)` that closes the `(` at `open` around shell code.
    ///
    /// The code can have comments and `case` patterns, whose parentheses do not pair up.
    #[must_use]
    pub fn find_matching_paren_shell(self, bytes: &[u8], open: usize) -> Option<usize> {
        if bytes.get(open) != Some(&b'(') {
            return None;
        }
        let mut tracker = CaseParenTracker::new();
        let mut i = open + 1;
        while i < bytes.len() {
            if let Some(end) = self.skip_atom(bytes, i, Within::Plain) {
                tracker.on_opaque_part();
                i = end?;
                continue;
            }
            match bytes[i] {
                b'#' if tracker.is_between_words() => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'<' if bytes.get(i + 1) == Some(&b'<') => {
                    tracker.on_whitespace();
                    let rest = &bytes[i..];
                    i += tracker.heredocs.operator_len(|n| rest.get(n).copied());
                    continue;
                }
                b' ' | b'\t' | b'\r' => tracker.on_whitespace(),
                b'\n' => {
                    tracker.on_newline();
                    let rest = &bytes[i + 1..];
                    i += tracker
                        .heredocs
                        .bodies_len(self.zsh, |n| rest.get(n).copied());
                }
                b';' => {
                    if tracker.on_semi(bytes.get(i + 1).copied()) {
                        i += 1 + usize::from(bytes[i + 1..].starts_with(b";&"));
                    }
                }
                b'&' | b'|' => tracker.on_amp_or_pipe(),
                b'(' if tracker.is_at_command()
                    && bytes.get(i + 1) == Some(&b'(')
                    && let Some(end) = self.find_arith_end(bytes, i + 2) =>
                {
                    tracker.on_opaque_part();
                    i = end + 2;
                    continue;
                }
                b'(' => tracker.on_lparen(),
                b')' => {
                    if tracker.on_rparen(bytes.get(i + 1).copied()) {
                        return Some(i);
                    }
                }
                other => tracker.on_word_byte(other),
            }
            i += 1;
        }
        None
    }

    /// Returns the index after the `]` that ends the bracket expression at `open` in a pattern.
    ///
    /// A `]` that comes first, or after `!` or `^`, is a member.
    #[must_use]
    pub fn find_bracket_expr_end(self, bytes: &[u8], open: usize) -> Option<usize> {
        let mut i = open + 1;
        if matches!(bytes.get(i), Some(b'!' | b'^')) {
            i += 1;
        }
        if bytes.get(i) == Some(&b']') {
            i += 1;
        }
        while i < bytes.len() {
            if let Some(end) = self.skip_atom(bytes, i, Within::Plain) {
                i = end?;
                continue;
            }
            match bytes[i] {
                b']' => return Some(i + 1),
                b'[' if matches!(bytes.get(i + 1), Some(b':' | b'.' | b'=')) => {
                    let end = [bytes[i + 1], b']'];
                    let class = bytes[i + 2..].windows(2).position(|pair| pair == end);
                    i += class.map_or(1, |rel| rel + 4);
                }
                _ => i += 1,
            }
        }
        None
    }

    /// Splits `bytes` at each `separator` that is not in quotes, expansions, braces or parentheses.
    #[must_use]
    pub fn split_top_level(self, bytes: &[u8], separator: u8) -> Vec<&[u8]> {
        let (mut parts, mut start, mut depth, mut i) = (Vec::new(), 0usize, 0usize, 0usize);
        while i < bytes.len() {
            if let Some(end) = self.skip_atom(bytes, i, Within::Plain) {
                i = end.unwrap_or(bytes.len());
                continue;
            }
            match bytes[i] {
                b'{' | b'(' => depth += 1,
                b'}' | b')' => depth = depth.saturating_sub(1),
                b if b == separator && depth == 0 => {
                    parts.push(&bytes[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        parts.push(&bytes[start..]);
        parts
    }

    /// Splits `name[subscript]=value`, where `+=` can replace `=`, or returns `None` for other text.
    ///
    /// The name may be anything, even empty. Callers check it.
    #[must_use]
    pub fn split_assignment(self, bytes: &[u8]) -> Option<AssignText<'_>> {
        let name_end = bytes.iter().position(|b| matches!(b, b'[' | b'=' | b'+'))?;
        let (subscript, rest) = if bytes[name_end] == b'[' {
            let close = self.find_matching_bracket(bytes, name_end)?;
            (Some(&bytes[name_end + 1..close]), &bytes[close + 1..])
        } else {
            (None, &bytes[name_end..])
        };
        let appended = rest.strip_prefix(b"+=");
        Some(AssignText {
            name: &bytes[..name_end],
            subscript,
            append: appended.is_some(),
            value: appended.or_else(|| rest.strip_prefix(b"="))?,
        })
    }

    /// Splits `offset:length`. In Bash, a `:` that belongs to a `?` before it does not count.
    #[must_use]
    pub fn split_slice(self, bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
        let (mut depth, mut conditionals, mut i) = (0usize, 0usize, 0usize);
        while i < bytes.len() {
            if let Some(end) = self.skip_atom(bytes, i, Within::Plain) {
                i = end.unwrap_or(bytes.len());
                continue;
            }
            match bytes[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b'?' if depth == 0 && !self.zsh => conditionals += 1,
                b':' if depth == 0 && conditionals > 0 => conditionals -= 1,
                b':' if depth == 0 => return (&bytes[..i], Some(&bytes[i + 1..])),
                _ => {}
            }
            i += 1;
        }
        (bytes, None)
    }

    /// Splits `pattern/replacement` at the first `/` that is not quoted.
    #[must_use]
    pub fn split_replacement(self, bytes: &[u8], in_double: bool) -> (&[u8], &[u8]) {
        let within = self.param_context(in_double);
        let mut i = 0usize;
        while i < bytes.len() {
            if let Some(end) = self.skip_atom(bytes, i, within) {
                i = end.unwrap_or(bytes.len());
            } else if bytes[i] == b'/' {
                return (&bytes[..i], &bytes[i + 1..]);
            } else {
                i += 1;
            }
        }
        (bytes, b"")
    }
}

pub(crate) fn param_inner_within(
    zsh: bool,
    within: Within,
    posix: bool,
    peek: impl Fn(usize) -> Option<u8>,
) -> Within {
    let is_command = matches!(peek(0), Some(b' ' | b'\t' | b'\n' | b'\r' | b'|'));
    if is_command {
        return Within::Plain;
    }
    if within != Within::Double {
        return within;
    }
    if zsh {
        return Within::DoubleParam;
    }
    if !posix {
        return Within::Plain;
    }
    let is_param_start = |b: u8| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'$' | b'@' | b'*' | b'#' | b'?' | b'-' | b'!')
    };
    let mut pos = 0usize;
    if let Some(first @ (b'#' | b'!')) = peek(0)
        && let Some(second) = peek(1)
        && is_param_start(second)
    {
        let is_op_after = matches!(
            second,
            b'-' | b'+' | b'=' | b'?' | b':' | b'#' | b'%' | b'/'
        ) && !((first == b'#' && matches!(second, b'#' | b'?' | b'-')
            || first == b'!' && matches!(second, b'#' | b'?'))
            && peek(2) == Some(b'}'));
        if !is_op_after {
            pos = 1;
        }
    }
    match peek(pos) {
        Some(b) if is_ident_start(b) => {
            pos += 1;
            while peek(pos).is_some_and(is_ident_cont) {
                pos += 1;
            }
        }
        Some(b) if b.is_ascii_digit() => {
            pos += 1;
            while peek(pos).is_some_and(|c| c.is_ascii_digit()) {
                pos += 1;
            }
        }
        Some(b) if is_param_start(b) => pos += 1,
        _ => return Within::DoubleParam,
    }
    if peek(pos) == Some(b'[') {
        pos = skip_bracket_peek(&peek, pos);
    }
    if matches!(peek(pos), Some(b'#' | b'%' | b'/' | b'^' | b',')) {
        Within::Plain
    } else {
        Within::DoubleParam
    }
}

fn skip_bracket_peek(peek: &impl Fn(usize) -> Option<u8>, start: usize) -> usize {
    let mut i = start + 1;
    let mut depth = 1usize;
    while let Some(b) = peek(i) {
        match b {
            b'\\' => i += 2,
            b'\'' => {
                i += 1;
                while let Some(c) = peek(i) {
                    i += 1;
                    if c == b'\'' {
                        break;
                    }
                }
            }
            b'"' => {
                i += 1;
                while let Some(c) = peek(i) {
                    if c == b'\\' {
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
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    i
}
