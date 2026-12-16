//! First-principles Zsh shell-word lexer for `${(z)...}` and `${(Z:opts:)...}` (`bufferwords`).

use osh_core::SmallBytes;

/// Controls comment handling during Zsh shell-word splitting.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[allow(
    dead_code,
    reason = "Keep/Strip modes are wired for Wave 5 (Z:opts:) parser support"
)]
pub(crate) enum ZCommentMode {
    /// Default `(z)`: `#` starts a comment only when `INTERACTIVE_COMMENTS` is active (discarded).
    Default,
    /// `(Z+c+)`: parse comments and preserve each comment as a word.
    Keep,
    /// `(Z+C+)`: parse comments and discard them.
    Strip,
}

/// Configuration for [`zsh_split_words`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct ZSplitOpts {
    pub(crate) comments: ZCommentMode,
    pub(crate) newline_as_ws: bool,
    pub(crate) csh_junkie_quotes: bool,
    pub(crate) interactive_comments: bool,
}

/// Grammatical position state of the Zsh word lexer.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum LexPhase {
    /// Command position: recognizes `((...))`, `name=(`, `for`, `repeat`, subshell `(`.
    CmdPos,
    /// Immediately after `for` in command position: recognizes `for (( init; cond; step ))`.
    AfterFor,
    /// Immediately after `repeat` in command position: next word is the count, then `CmdPos`.
    AfterRepeat,
    /// Inside `name=( ... )` array assignment until matching `)`.
    InArrayAssign,
    /// Ordinary command argument position.
    ArgPos,
}

/// Splits `input` into shell words using Zsh grammatical lexing rules (`${(z)...}` / `${(Z)...}`).
pub(crate) fn zsh_split_words(input: &[u8], opts: ZSplitOpts) -> Vec<SmallBytes> {
    let mut lex = ZshWordLexer {
        src: input,
        pos: 0,
        opts,
        phase: LexPhase::CmdPos,
        in_subshell: 0,
        out: Vec::new(),
    };
    lex.run();
    lex.out
}

struct ZshWordLexer<'a> {
    src: &'a [u8],
    pos: usize,
    opts: ZSplitOpts,
    phase: LexPhase,
    in_subshell: usize,
    out: Vec<SmallBytes>,
}

impl<'a> ZshWordLexer<'a> {
    fn run(&mut self) {
        while self.pos < self.src.len() {
            self.skip_hws();
            if self.pos >= self.src.len() {
                break;
            }
            let b = self.src[self.pos];

            if b == b'\n' {
                self.pos += 1;
                if !self.opts.newline_as_ws
                    && self.phase != LexPhase::InArrayAssign
                    && !self.out.is_empty()
                    && !self.last_was_separator()
                    && self.has_more_non_ws()
                {
                    self.out.push(SmallBytes::from(";"));
                    self.phase = LexPhase::CmdPos;
                }
                continue;
            }

            if b == b'#' && self.comments_enabled() {
                let start = self.pos;
                while self.pos < self.src.len() && self.src[self.pos] != b'\n' {
                    self.pos += 1;
                }
                if self.opts.comments == ZCommentMode::Keep {
                    self.out
                        .push(SmallBytes::from_slice(&self.src[start..self.pos]));
                }
                continue;
            }

            // `for (( init ; cond ; step ))` arithmetic loop header.
            if self.phase == LexPhase::AfterFor && self.src[self.pos..].starts_with(b"((") {
                self.lex_for_arith_header();
                self.phase = LexPhase::CmdPos;
                continue;
            }

            // `(( ... ))` arithmetic command in command position vs nested subshell `((...) ...)`.
            if self.phase == LexPhase::CmdPos && self.src[self.pos..].starts_with(b"((") {
                if let Some(end) = self.scan_math_command_end(self.pos) {
                    self.out
                        .push(SmallBytes::from_slice(&self.src[self.pos..end]));
                    self.pos = end;
                    self.phase = LexPhase::ArgPos;
                    continue;
                }
                if !self.has_matching_single_paren(self.pos + 1) {
                    // Incomplete math expression: consume to EOF as a single word.
                    self.out.push(SmallBytes::from_slice(&self.src[self.pos..]));
                    self.pos = self.src.len();
                    break;
                }
                // Nested subshell `((...) ...)`: emit first `(` and stay in CmdPos.
                self.out.push(SmallBytes::from("("));
                self.pos += 1;
                self.in_subshell += 1;
                self.phase = LexPhase::CmdPos;
                continue;
            }

            // Standalone `(` or `)` tokens.
            if b == b'(' {
                self.out.push(SmallBytes::from("("));
                self.pos += 1;
                self.in_subshell += 1;
                self.phase = LexPhase::CmdPos;
                continue;
            }
            if b == b')' {
                self.out.push(SmallBytes::from(")"));
                self.pos += 1;
                if self.phase == LexPhase::InArrayAssign {
                    self.phase = LexPhase::CmdPos;
                } else {
                    self.in_subshell = self.in_subshell.saturating_sub(1);
                    self.phase = LexPhase::ArgPos;
                }
                continue;
            }

            // Shell control and redirection operators.
            if let Some(op_len) = match_shell_operator(&self.src[self.pos..]) {
                let op = &self.src[self.pos..self.pos + op_len];
                self.out.push(SmallBytes::from_slice(op));
                self.pos += op_len;
                if is_command_separator_op(op) {
                    self.phase = LexPhase::CmdPos;
                }
                continue;
            }

            // Normal word (or `name=(` / `name+=(` array assignment start in CmdPos).
            let word = self.lex_word();
            if word.is_empty() {
                continue;
            }
            let next_phase = match self.phase {
                LexPhase::InArrayAssign => LexPhase::InArrayAssign,
                LexPhase::AfterRepeat => LexPhase::CmdPos,
                LexPhase::CmdPos => {
                    if word.as_bytes().ends_with(b"=(") && is_array_assign_prefix(word.as_bytes()) {
                        LexPhase::InArrayAssign
                    } else if word.as_bytes() == b"for" {
                        LexPhase::AfterFor
                    } else if word.as_bytes() == b"repeat" {
                        LexPhase::AfterRepeat
                    } else if is_cmd_prefix_resword(word.as_bytes())
                        || is_scalar_assign(word.as_bytes())
                    {
                        LexPhase::CmdPos
                    } else {
                        LexPhase::ArgPos
                    }
                }
                LexPhase::AfterFor | LexPhase::ArgPos => LexPhase::ArgPos,
            };
            self.out.push(word);
            self.phase = next_phase;
        }
    }

    fn comments_enabled(&self) -> bool {
        match self.opts.comments {
            ZCommentMode::Default => self.opts.interactive_comments,
            ZCommentMode::Keep | ZCommentMode::Strip => true,
        }
    }

    fn skip_hws(&mut self) {
        while self.pos < self.src.len() && matches!(self.src[self.pos], b' ' | b'\t' | b'\r') {
            self.pos += 1;
        }
    }

    fn last_was_separator(&self) -> bool {
        self.out.last().is_some_and(|w| {
            matches!(
                w.as_bytes(),
                b";" | b";;" | b";&" | b";|" | b"|" | b"||" | b"&&" | b"|&" | b"&" | b"("
            )
        })
    }

    fn has_more_non_ws(&self) -> bool {
        let mut p = self.pos;
        while p < self.src.len() {
            match self.src[p] {
                b' ' | b'\t' | b'\r' | b'\n' => p += 1,
                b'#' if self.comments_enabled() && self.opts.comments != ZCommentMode::Keep => {
                    while p < self.src.len() && self.src[p] != b'\n' {
                        p += 1;
                    }
                }
                _ => return true,
            }
        }
        false
    }

    /// Scans a `(( ... ))` arithmetic command starting at `start`, returning its exclusive end
    /// offset only when the opening `((` is closed by a matching `))`.
    fn scan_math_command_end(&self, start: usize) -> Option<usize> {
        let mut i = start + 2;
        let mut depth = 0usize;
        while i < self.src.len() {
            match self.src[i] {
                b'\\' => i = (i + 2).min(self.src.len()),
                b'\'' => i = scan_single_quote(self.src, i, self.opts.csh_junkie_quotes),
                b'"' => i = scan_double_quote(self.src, i, self.opts.csh_junkie_quotes),
                b'(' => {
                    depth += 1;
                    i += 1;
                }
                b')' => {
                    if depth == 0 {
                        if self.src.get(i + 1) == Some(&b')') {
                            return Some(i + 2);
                        }
                        return None;
                    }
                    depth -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        None
    }

    fn has_matching_single_paren(&self, open_idx: usize) -> bool {
        let mut i = open_idx + 1;
        let mut depth = 1usize;
        while i < self.src.len() {
            match self.src[i] {
                b'\\' => i = (i + 2).min(self.src.len()),
                b'\'' => i = scan_single_quote(self.src, i, self.opts.csh_junkie_quotes),
                b'"' => i = scan_double_quote(self.src, i, self.opts.csh_junkie_quotes),
                b'(' => {
                    depth += 1;
                    i += 1;
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return true;
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        false
    }

    fn lex_for_arith_header(&mut self) {
        self.out.push(SmallBytes::from("(("));
        self.pos += 2;
        let mut seg_start = self.pos;
        let mut depth = 0usize;
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            match b {
                b'\\' => self.pos = (self.pos + 2).min(self.src.len()),
                b'\'' => {
                    self.pos = scan_single_quote(self.src, self.pos, self.opts.csh_junkie_quotes);
                }
                b'"' => {
                    self.pos = scan_double_quote(self.src, self.pos, self.opts.csh_junkie_quotes);
                }
                b'(' => {
                    depth += 1;
                    self.pos += 1;
                }
                b')' if depth > 0 => {
                    depth -= 1;
                    self.pos += 1;
                }
                b')' if self.src.get(self.pos + 1) == Some(&b')') => {
                    let piece = trim_leading_hws(&self.src[seg_start..self.pos]);
                    if !piece.is_empty() {
                        self.out.push(SmallBytes::from_slice(piece));
                    }
                    self.out.push(SmallBytes::from("))"));
                    self.pos += 2;
                    return;
                }
                b';' if depth == 0 => {
                    self.pos += 1;
                    let piece = trim_leading_hws(&self.src[seg_start..self.pos]);
                    if !piece.is_empty() {
                        self.out.push(SmallBytes::from_slice(piece));
                    }
                    seg_start = self.pos;
                }
                _ => self.pos += 1,
            }
        }
        let tail = trim_leading_hws(&self.src[seg_start..self.pos]);
        if !tail.is_empty() {
            self.out.push(SmallBytes::from_slice(tail));
        }
    }

    fn lex_word(&mut self) -> SmallBytes {
        let start = self.pos;
        let mut paren_depth = 0usize;
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if paren_depth == 0 {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                if b == b')' {
                    break;
                }
                if matches!(b, b';' | b'|' | b'&' | b'<' | b'>') {
                    break;
                }
                // Check for array assignment `name=(` or `name+=(` in command position.
                if b == b'(' && self.phase == LexPhase::CmdPos {
                    let candidate = &self.src[start..=self.pos];
                    if is_array_assign_prefix(candidate) {
                        self.pos += 1;
                        return SmallBytes::from_slice(&self.src[start..self.pos]);
                    }
                }
            }

            match b {
                b'\\' => self.pos = (self.pos + 2).min(self.src.len()),
                b'\'' => {
                    self.pos = scan_single_quote(self.src, self.pos, self.opts.csh_junkie_quotes);
                }
                b'"' => {
                    self.pos = scan_double_quote(self.src, self.pos, self.opts.csh_junkie_quotes);
                }
                b'`' => {
                    self.pos = scan_backtick(self.src, self.pos, self.opts.csh_junkie_quotes);
                }
                b'$' => {
                    if self.src.get(self.pos + 1) == Some(&b'\'') {
                        self.pos = scan_ansi_c_quote(self.src, self.pos + 1);
                    } else if self.src.get(self.pos + 1) == Some(&b'{') {
                        self.pos =
                            scan_brace_param(self.src, self.pos + 1, self.opts.csh_junkie_quotes);
                    } else if self.src.get(self.pos + 1) == Some(&b'(') {
                        if let Some(next) = self.scan_dollar_paren(self.pos) {
                            self.pos = next;
                        } else {
                            // Unclosed or syntactically invalid `$(...)`: consume rest of input.
                            self.pos = self.src.len();
                            break;
                        }
                    } else {
                        self.pos += 1;
                    }
                }
                b'(' => {
                    paren_depth += 1;
                    self.pos += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    self.pos += 1;
                }
                _ => self.pos += 1,
            }
        }
        SmallBytes::from_slice(&self.src[start..self.pos])
    }

    /// Scans `$((...))` or `$(...)` starting at `$`. Returns `None` on unclosed or invalid
    /// command substitution syntax (e.g. `$(|||)`), matching Zsh's `bufferwords` fallback.
    fn scan_dollar_paren(&self, dollar_pos: usize) -> Option<usize> {
        if self.src[dollar_pos..].starts_with(b"$((")
            && let Some(end) = self.scan_math_command_end(dollar_pos + 1)
        {
            return Some(end);
        }
        let open = dollar_pos + 1;
        let mut i = open + 1;
        let mut depth = 1usize;
        let mut prev_pipe = false;
        while i < self.src.len() {
            let b = self.src[i];
            if b == b'|' {
                if prev_pipe && self.src.get(i + 1) == Some(&b'|') {
                    // `|||` is an invalid token sequence in command substitution.
                    return None;
                }
                prev_pipe = true;
                i += 1;
                continue;
            }
            prev_pipe = false;
            match b {
                b'\\' => i = (i + 2).min(self.src.len()),
                b'\'' => i = scan_single_quote(self.src, i, self.opts.csh_junkie_quotes),
                b'"' => i = scan_double_quote(self.src, i, self.opts.csh_junkie_quotes),
                b'`' => i = scan_backtick(self.src, i, self.opts.csh_junkie_quotes),
                b'$' if self.src.get(i + 1) == Some(&b'{') => {
                    i = scan_brace_param(self.src, i + 1, self.opts.csh_junkie_quotes);
                }
                b'(' => {
                    depth += 1;
                    i += 1;
                }
                b')' => {
                    depth -= 1;
                    i += 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => i += 1,
            }
        }
        None
    }
}

fn scan_single_quote(src: &[u8], open: usize, csh_junkie: bool) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        if src[i] == b'\'' {
            return i + 1;
        }
        if csh_junkie && src[i] == b'\n' {
            return i;
        }
        i += 1;
    }
    src.len()
}

fn scan_ansi_c_quote(src: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        if src[i] == b'\\' {
            i = (i + 2).min(src.len());
        } else if src[i] == b'\'' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    src.len()
}

fn scan_double_quote(src: &[u8], open: usize, csh_junkie: bool) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            b'\\' => i = (i + 2).min(src.len()),
            b'"' => return i + 1,
            b'\n' if csh_junkie => return i,
            b'`' => i = scan_backtick(src, i, csh_junkie),
            b'$' if src.get(i + 1) == Some(&b'{') => i = scan_brace_param(src, i + 1, csh_junkie),
            b'$' if src.get(i + 1) == Some(&b'(') => {
                let mut d = 1usize;
                i += 2;
                while i < src.len() && d > 0 {
                    match src[i] {
                        b'\\' => i = (i + 2).min(src.len()),
                        b'\'' => i = scan_single_quote(src, i, csh_junkie),
                        b'"' => i = scan_double_quote(src, i, csh_junkie),
                        b'(' => {
                            d += 1;
                            i += 1;
                        }
                        b')' => {
                            d -= 1;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
            }
            _ => i += 1,
        }
    }
    src.len()
}

fn scan_backtick(src: &[u8], open: usize, csh_junkie: bool) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            b'\\' => i = (i + 2).min(src.len()),
            b'`' => return i + 1,
            b'\n' if csh_junkie => return i,
            _ => i += 1,
        }
    }
    src.len()
}

fn scan_brace_param(src: &[u8], open: usize, csh_junkie: bool) -> usize {
    let mut i = open + 1;
    let mut depth = 1usize;
    while i < src.len() && depth > 0 {
        match src[i] {
            b'\\' => i = (i + 2).min(src.len()),
            b'\'' => i = scan_single_quote(src, i, csh_junkie),
            b'"' => i = scan_double_quote(src, i, csh_junkie),
            b'`' => i = scan_backtick(src, i, csh_junkie),
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    i
}

fn match_shell_operator(rest: &[u8]) -> Option<usize> {
    for op in [
        b"<<-".as_slice(),
        b"<<<",
        b"&>>",
        b">>&",
        b">>|",
        b">&|",
        b";;",
        b";&",
        b";|",
        b"&&",
        b"||",
        b"|&",
        b"<<",
        b">>",
        b">&",
        b"<&",
        b"<>",
        b">|",
        b">!",
        b"&>",
    ] {
        if rest.starts_with(op) {
            return Some(op.len());
        }
    }
    if matches!(rest.first(), Some(b';' | b'|' | b'&' | b'<' | b'>')) {
        return Some(1);
    }
    None
}

fn is_command_separator_op(op: &[u8]) -> bool {
    matches!(
        op,
        b";" | b";;" | b";&" | b";|" | b"|" | b"||" | b"&&" | b"|&" | b"&"
    )
}

fn is_cmd_prefix_resword(w: &[u8]) -> bool {
    matches!(
        w,
        b"if"
            | b"then"
            | b"elif"
            | b"else"
            | b"do"
            | b"while"
            | b"until"
            | b"!"
            | b"{"
            | b"time"
            | b"coproc"
            | b"nocorrect"
            | b"noglob"
            | b"exec"
            | b"command"
            | b"builtin"
    )
}

fn is_array_assign_prefix(word: &[u8]) -> bool {
    let Some(stem) = word.strip_suffix(b"=(") else {
        return false;
    };
    let name = stem.strip_suffix(b"+").unwrap_or(stem);
    let Some(&first) = name.first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && name[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_scalar_assign(word: &[u8]) -> bool {
    let Some(eq) = word.iter().position(|&b| b == b'=') else {
        return false;
    };
    let name = word[..eq].strip_suffix(b"+").unwrap_or(&word[..eq]);
    let Some(&first) = name.first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && name[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn trim_leading_hws(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if matches!(first, b' ' | b'\t') {
            b = &b[1..];
        } else {
            break;
        }
    }
    b
}
