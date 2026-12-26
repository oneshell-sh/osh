//! Finds where quotes, expansions and brackets end, for every dialect.
//!
//! These functions read source text without parsing it. They return `None` when the construct does
//! not end in the text.

mod case_paren;
mod heredoc;
mod multibyte;
mod param_within;

pub use case_paren::CaseParenTracker;
#[cfg(test)]
pub(crate) use heredoc::HereDocScan;
pub(crate) use multibyte::MultibyteEncoding;
pub use osh_core::{is_ident_cont, is_ident_start, is_valid_ident};
pub(crate) use param_within::param_inner_within;

/// Returns `true` if `b` ends a word when it is not quoted.
#[inline]
#[must_use]
pub const fn is_meta(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
    )
}

const PLAIN_LUT: [bool; 256] = {
    let mut t = [false; 256];
    let mut i = 0usize;
    while i < 256 {
        let b = i as u8;
        t[i] = b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'.' | b'/' | b'-' | b',' | b':')
            || b >= 0x80;
        i += 1;
    }
    t
};

/// Returns `true` if `b` is an ordinary character in every place of every dialect.
#[inline]
#[must_use]
pub const fn is_plain(b: u8) -> bool {
    PLAIN_LUT[b as usize]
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
    skip_escaped_delim_mb(bytes, dollar + 2, b'\'', &mut None)
}

/// Returns the index after the `` ` `` that closes the one at `open`.
#[must_use]
pub fn skip_backtick(bytes: &[u8], open: usize) -> Option<usize> {
    skip_escaped_delim_mb(bytes, open + 1, b'`', &mut None)
}

fn skip_escaped_delim_mb(
    bytes: &[u8],
    mut i: usize,
    delim: u8,
    mb: &mut Option<MultibyteEncoding>,
) -> Option<usize> {
    while i < bytes.len() {
        let step = MultibyteEncoding::step_bytes(mb, bytes, i);
        if step > 1 {
            i += step;
            continue;
        }
        match bytes[i] {
            b'\\' => i += 1 + MultibyteEncoding::step_bytes(mb, bytes, i + 1).max(1),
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
        self.skip_atom_in_mb(bytes, i, within, false, &mut None)
    }

    #[inline]
    fn skip_atom_in_mb(
        self,
        bytes: &[u8],
        i: usize,
        within: Within,
        posix: bool,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<Option<usize>> {
        let after = |end: Option<usize>| Some(end.map(|end| end + 1));
        match bytes[i] {
            b'\\' => {
                let esc = MultibyteEncoding::step_bytes(mb, bytes, i + 1).max(1);
                Some(Some((i + 1 + esc).min(bytes.len())))
            }
            b'\'' if within == Within::Plain => Some(skip_single_quoted(bytes, i)),
            b'"' => Some(self.skip_double_quoted_in_mb(bytes, i, posix, mb)),
            b'`' => Some(skip_escaped_delim_mb(bytes, i + 1, b'`', mb)),
            b'$' => match bytes.get(i + 1)? {
                b'\'' if within != Within::Double => {
                    Some(skip_escaped_delim_mb(bytes, i + 2, b'\'', mb))
                }
                b'{' => after(self.find_matching_param_brace_in_mb(
                    bytes,
                    i + 1,
                    within != Within::Plain,
                    posix,
                    mb,
                )),
                b'[' => after(self.find_bracket_arith_end_mb(bytes, i + 2, mb)),
                b'(' => {
                    if bytes.get(i + 2) == Some(&b'(')
                        && let Some(end) = self.find_arith_end_mb(bytes, i + 3, mb)
                    {
                        return Some(Some(end + 2));
                    }
                    after(self.find_matching_paren_shell_mb(bytes, i + 1, mb))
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
        self.skip_double_quoted_in_mb(bytes, open, false, &mut None)
    }

    pub(crate) fn skip_double_quoted_in_mb(
        self,
        bytes: &[u8],
        open: usize,
        posix: bool,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        let mut i = open + 1;
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(mb, bytes, i);
            if step > 1 {
                i += step;
                continue;
            }
            if bytes[i] == b'"' {
                return Some(i + 1);
            }
            i = match self.skip_atom_in_mb(bytes, i, Within::Double, posix, mb) {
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
        self.find_matching_param_brace_in_mb(bytes, open, in_double, posix, &mut None)
    }

    pub(crate) fn find_matching_param_brace_in_mb(
        self,
        bytes: &[u8],
        open: usize,
        in_double: bool,
        posix: bool,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        let is_command = matches!(
            bytes.get(open + 1),
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'|')
        );
        if !self.zsh && is_command {
            return self.find_matching_command_brace_mb(bytes, open, mb);
        }
        let outer = if in_double {
            Within::Double
        } else {
            Within::Plain
        };
        let within =
            param_inner_within(self.zsh, outer, posix, |n| bytes.get(open + 1 + n).copied());
        let nested = is_command || (self.zsh && !in_double);
        self.find_close_in_mb(bytes, open, *b"{}", within, nested, posix, mb)
    }

    fn find_matching_command_brace_mb(
        self,
        bytes: &[u8],
        open: usize,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        if bytes.get(open) != Some(&b'{') {
            return None;
        }
        let mut tracker = CaseParenTracker::new();
        let mut i = open + 1;
        if bytes.get(i) == Some(&b'|') {
            i += 1;
        }
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(mb, bytes, i);
            if step > 1 {
                tracker.on_word_byte(bytes[i]);
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, Within::Plain, false, mb) {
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
                    && let Some(end) = self.find_arith_end_mb(bytes, i + 2, mb) =>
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
        self.find_close_in_mb(bytes, open, delims, within, nested, false, &mut None)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal scanner helper threading mb state"
    )]
    fn find_close_in_mb(
        self,
        bytes: &[u8],
        open: usize,
        [opener, closer]: [u8; 2],
        within: Within,
        nested: bool,
        posix: bool,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        if bytes.get(open) != Some(&opener) {
            return None;
        }
        let mut depth = 1usize;
        let mut i = open + 1;
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(mb, bytes, i);
            if step > 1 {
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, within, posix, mb) {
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
        self.find_arith_end_mb(bytes, start, &mut None)
    }

    fn find_arith_end_mb(
        self,
        bytes: &[u8],
        start: usize,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        let end = self.find_unmatched_mb(bytes, start, b'(', b')', mb)?;
        (bytes.get(end + 1) == Some(&b')')).then_some(end)
    }

    /// Returns the index of the `]` that ends the `$[...]` whose expression starts at `start`.
    #[must_use]
    pub fn find_bracket_arith_end(self, bytes: &[u8], start: usize) -> Option<usize> {
        self.find_bracket_arith_end_mb(bytes, start, &mut None)
    }

    fn find_bracket_arith_end_mb(
        self,
        bytes: &[u8],
        start: usize,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        self.find_unmatched_mb(bytes, start, b'[', b']', mb)
    }

    fn find_unmatched_mb(
        self,
        bytes: &[u8],
        start: usize,
        open: u8,
        close: u8,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        let (mut depth, mut i) = (0usize, start);
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(mb, bytes, i);
            if step > 1 {
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, Within::Plain, false, mb) {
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
        self.find_matching_paren_shell_mb(bytes, open, &mut None)
    }

    pub(crate) fn find_matching_paren_shell_mb(
        self,
        bytes: &[u8],
        open: usize,
        mb: &mut Option<MultibyteEncoding>,
    ) -> Option<usize> {
        if bytes.get(open) != Some(&b'(') {
            return None;
        }
        let mut tracker = CaseParenTracker::new();
        let mut i = open + 1;
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(mb, bytes, i);
            if step > 1 {
                tracker.on_word_byte(bytes[i]);
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, Within::Plain, false, mb) {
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
                    && let Some(end) = self.find_arith_end_mb(bytes, i + 2, mb) =>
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
        let mut mb = None;
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(&mut mb, bytes, i);
            if step > 1 {
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, Within::Plain, false, &mut mb) {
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
        let (mut parts, mut start, mut depth, mut i, mut mb) =
            (Vec::new(), 0usize, 0usize, 0usize, None);
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(&mut mb, bytes, i);
            if step > 1 {
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, Within::Plain, false, &mut mb) {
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
        let mut mb = None;
        let mut name_end = 0usize;
        while name_end < bytes.len() {
            let step = MultibyteEncoding::step_bytes(&mut mb, bytes, name_end);
            if step > 1 {
                name_end += step;
                continue;
            }
            if matches!(bytes[name_end], b'[' | b'=' | b'+') {
                break;
            }
            name_end += 1;
        }
        if name_end >= bytes.len() {
            return None;
        }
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
        let (mut depth, mut conditionals, mut i, mut mb) = (0usize, 0usize, 0usize, None);
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(&mut mb, bytes, i);
            if step > 1 {
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, Within::Plain, false, &mut mb) {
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
        let (mut i, mut mb) = (0usize, None);
        while i < bytes.len() {
            let step = MultibyteEncoding::step_bytes(&mut mb, bytes, i);
            if step > 1 {
                i += step;
                continue;
            }
            if let Some(end) = self.skip_atom_in_mb(bytes, i, within, false, &mut mb) {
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

#[cfg(test)]
mod tests {
    use super::is_plain;

    #[test]
    fn is_plain_lut_matches_reference_for_all_bytes() {
        for b in 0u8..=255 {
            let expected = b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'.' | b'/' | b'-' | b',' | b':')
                || b >= 0x80;
            assert_eq!(is_plain(b), expected, "mismatch for byte {b:#04x}");
        }
    }
}
