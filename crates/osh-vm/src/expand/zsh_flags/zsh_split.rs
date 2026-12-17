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

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum LexPhase {
    CmdPos,
    AfterFor,
    AfterRepeat,
    InArrayAssign,
    ArgPos,
}

/// Splits `input` into shell words using Zsh grammatical lexing rules (`${(z)...}` / `${(Z)...}`).
pub(crate) fn zsh_split_words(input: &[u8], opts: ZSplitOpts) -> Vec<SmallBytes> {
    let mut lex = ZshWordLexer {
        src: input,
        pos: 0,
        opts,
        phase: LexPhase::CmdPos,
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
    out: Vec<SmallBytes>,
}

impl<'a> ZshWordLexer<'a> {
    fn run(&mut self) {
        let cj = self.opts.csh_junkie_quotes;
        while self.pos < self.src.len() {
            while self.pos < self.src.len() && matches!(self.src[self.pos], b' ' | b'\t' | b'\r') {
                self.pos += 1;
            }
            let Some(&b) = self.src.get(self.pos) else {
                break;
            };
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
            if b == b'#' && self.opts.comments != ZCommentMode::Default {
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
            if self.phase == LexPhase::AfterFor && self.src[self.pos..].starts_with(b"((") {
                self.lex_for_arith_header();
                self.phase = LexPhase::CmdPos;
                continue;
            }
            if self.phase == LexPhase::CmdPos && self.src[self.pos..].starts_with(b"((") {
                if let Some(end) = scan_math_command_end(self.src, self.pos, cj) {
                    self.out
                        .push(SmallBytes::from_slice(&self.src[self.pos..end]));
                    self.pos = end;
                    self.phase = LexPhase::ArgPos;
                    continue;
                }
                if scan_balanced(self.src, self.pos + 1, b'(', b')', cj, false).is_none() {
                    self.out.push(SmallBytes::from_slice(&self.src[self.pos..]));
                    self.pos = self.src.len();
                    break;
                }
                self.out.push(SmallBytes::from("("));
                self.pos += 1;
                continue;
            }
            if b == b'(' {
                self.out.push(SmallBytes::from("("));
                self.pos += 1;
                self.phase = LexPhase::CmdPos;
                continue;
            }
            if b == b')' {
                self.out.push(SmallBytes::from(")"));
                self.pos += 1;
                self.phase = if self.phase == LexPhase::InArrayAssign {
                    LexPhase::CmdPos
                } else {
                    LexPhase::ArgPos
                };
                continue;
            }
            if let Some(op_len) = match_shell_operator(&self.src[self.pos..]) {
                let op = &self.src[self.pos..self.pos + op_len];
                self.out.push(SmallBytes::from_slice(op));
                self.pos += op_len;
                if is_cmd_sep(op) {
                    self.phase = LexPhase::CmdPos;
                }
                continue;
            }
            let word = self.lex_word();
            if word.is_empty() {
                continue;
            }
            let w = word.as_bytes();
            self.phase = match self.phase {
                LexPhase::InArrayAssign => LexPhase::InArrayAssign,
                LexPhase::AfterRepeat => LexPhase::CmdPos,
                LexPhase::CmdPos => {
                    if is_array_assign_prefix(w) {
                        LexPhase::InArrayAssign
                    } else if w == b"for" {
                        LexPhase::AfterFor
                    } else if w == b"repeat" {
                        LexPhase::AfterRepeat
                    } else if is_cmd_prefix_resword(w) || is_scalar_assign(w) {
                        LexPhase::CmdPos
                    } else {
                        LexPhase::ArgPos
                    }
                }
                LexPhase::AfterFor | LexPhase::ArgPos => LexPhase::ArgPos,
            };
            self.out.push(word);
        }
    }

    fn last_was_separator(&self) -> bool {
        self.out
            .last()
            .is_some_and(|w| is_cmd_sep(w.as_bytes()) || w.as_bytes() == b"(")
    }

    fn has_more_non_ws(&self) -> bool {
        let mut p = self.pos;
        let strip_comments = self.opts.comments == ZCommentMode::Strip;
        while p < self.src.len() {
            match self.src[p] {
                b' ' | b'\t' | b'\r' | b'\n' => p += 1,
                b'#' if strip_comments => {
                    while p < self.src.len() && self.src[p] != b'\n' {
                        p += 1;
                    }
                }
                _ => return true,
            }
        }
        false
    }

    fn lex_for_arith_header(&mut self) {
        let cj = self.opts.csh_junkie_quotes;
        self.out.push(SmallBytes::from("(("));
        self.pos += 2;
        let mut seg_start = self.pos;
        let mut depth = 0usize;
        while self.pos < self.src.len() {
            match self.src[self.pos] {
                b'\\' | b'\'' | b'"' => self.pos = step_quote(self.src, self.pos, cj, false),
                b'(' => {
                    depth += 1;
                    self.pos += 1;
                }
                b')' if depth > 0 => {
                    depth -= 1;
                    self.pos += 1;
                }
                b')' if self.src.get(self.pos + 1) == Some(&b')') => {
                    push_trimmed(&mut self.out, &self.src[seg_start..self.pos]);
                    self.out.push(SmallBytes::from("))"));
                    self.pos += 2;
                    return;
                }
                b';' if depth == 0 => {
                    self.pos += 1;
                    push_trimmed(&mut self.out, &self.src[seg_start..self.pos]);
                    seg_start = self.pos;
                }
                _ => self.pos += 1,
            }
        }
        push_trimmed(&mut self.out, &self.src[seg_start..self.pos]);
    }

    fn lex_word(&mut self) -> SmallBytes {
        let cj = self.opts.csh_junkie_quotes;
        let start = self.pos;
        let mut paren_depth = 0usize;
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if paren_depth == 0 {
                if matches!(
                    b,
                    b' ' | b'\t' | b'\r' | b'\n' | b')' | b';' | b'|' | b'&' | b'<' | b'>'
                ) {
                    break;
                }
                if b == b'('
                    && self.phase == LexPhase::CmdPos
                    && is_array_assign_prefix(&self.src[start..=self.pos])
                {
                    self.pos += 1;
                    return SmallBytes::from_slice(&self.src[start..self.pos]);
                }
            }
            match b {
                b'\\' | b'\'' | b'"' | b'`' => self.pos = step_quote(self.src, self.pos, cj, true),
                b'$' => match self.src.get(self.pos + 1) {
                    Some(b'\'') => self.pos = scan_ansi_c_quote(self.src, self.pos + 1),
                    Some(b'{') => {
                        self.pos = scan_balanced(self.src, self.pos + 1, b'{', b'}', cj, true)
                            .unwrap_or(self.src.len());
                    }
                    Some(b'(') => match scan_dollar_paren(self.src, self.pos, cj) {
                        Some(next) => self.pos = next,
                        None => {
                            self.pos = self.src.len();
                            break;
                        }
                    },
                    _ => self.pos += 1,
                },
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
}

fn step_quote(src: &[u8], i: usize, cj: bool, allow_bt: bool) -> usize {
    match src[i] {
        b'\\' => (i + 2).min(src.len()),
        b'\'' => scan_single_quote(src, i, cj),
        b'"' => scan_double_quote(src, i, cj),
        b'`' if allow_bt => scan_backtick(src, i, cj),
        _ => i + 1,
    }
}

fn scan_math_command_end(src: &[u8], start: usize, cj: bool) -> Option<usize> {
    let mut i = start + 2;
    let mut depth = 0usize;
    while i < src.len() {
        match src[i] {
            b'\\' | b'\'' | b'"' => i = step_quote(src, i, cj, false),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' if depth == 0 => return (src.get(i + 1) == Some(&b')')).then_some(i + 2),
            b')' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Scans a balanced `open_ch..close_ch` span starting at `open`, returning the exclusive end
/// offset on a match or `None` if unclosed.
fn scan_balanced(
    src: &[u8],
    open: usize,
    open_ch: u8,
    close_ch: u8,
    cj: bool,
    allow_bt: bool,
) -> Option<usize> {
    let mut i = open + 1;
    let mut depth = 1usize;
    while i < src.len() {
        let b = src[i];
        if matches!(b, b'\\' | b'\'' | b'"') || (allow_bt && b == b'`') {
            i = step_quote(src, i, cj, allow_bt);
        } else if b == open_ch {
            depth += 1;
            i += 1;
        } else if b == close_ch {
            depth -= 1;
            i += 1;
            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn scan_dollar_paren(src: &[u8], dollar_pos: usize, cj: bool) -> Option<usize> {
    if src[dollar_pos..].starts_with(b"$((")
        && let Some(end) = scan_math_command_end(src, dollar_pos + 1, cj)
    {
        return Some(end);
    }
    let mut i = dollar_pos + 2;
    let mut depth = 1usize;
    let mut prev_pipe = false;
    while i < src.len() {
        let b = src[i];
        if b == b'|' {
            if prev_pipe && src.get(i + 1) == Some(&b'|') {
                return None;
            }
            prev_pipe = true;
            i += 1;
            continue;
        }
        prev_pipe = false;
        match b {
            b'\\' | b'\'' | b'"' | b'`' => i = step_quote(src, i, cj, true),
            b'$' if src.get(i + 1) == Some(&b'{') => {
                i = scan_balanced(src, i + 1, b'{', b'}', cj, true).unwrap_or(src.len());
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

fn scan_single_quote(src: &[u8], open: usize, cj: bool) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        if src[i] == b'\'' {
            return i + 1;
        }
        if cj && src[i] == b'\n' {
            return i;
        }
        i += 1;
    }
    src.len()
}

fn scan_ansi_c_quote(src: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            b'\\' => i = (i + 2).min(src.len()),
            b'\'' => return i + 1,
            _ => i += 1,
        }
    }
    src.len()
}

fn scan_double_quote(src: &[u8], open: usize, cj: bool) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            b'\\' => i = (i + 2).min(src.len()),
            b'"' => return i + 1,
            b'\n' if cj => return i,
            b'`' => i = scan_backtick(src, i, cj),
            b'$' if src.get(i + 1) == Some(&b'{') => {
                i = scan_balanced(src, i + 1, b'{', b'}', cj, true).unwrap_or(src.len());
            }
            b'$' if src.get(i + 1) == Some(&b'(') => {
                i = scan_balanced(src, i + 1, b'(', b')', cj, false).unwrap_or(src.len());
            }
            _ => i += 1,
        }
    }
    src.len()
}

fn scan_backtick(src: &[u8], open: usize, cj: bool) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            b'\\' => i = (i + 2).min(src.len()),
            b'`' => return i + 1,
            b'\n' if cj => return i,
            _ => i += 1,
        }
    }
    src.len()
}

fn match_shell_operator(rest: &[u8]) -> Option<usize> {
    const OPS: &[&[u8]] = &[
        b"<<-", b"<<<", b"&>>", b">>&", b">>|", b">&|", b";;", b";&", b";|", b"&&", b"||", b"|&",
        b"<<", b">>", b">&", b"<&", b"<>", b">|", b">!", b"&>",
    ];
    if let Some(op) = OPS.iter().find(|op| rest.starts_with(op)) {
        return Some(op.len());
    }
    matches!(rest.first(), Some(b';' | b'|' | b'&' | b'<' | b'>')).then_some(1)
}

fn is_cmd_sep(op: &[u8]) -> bool {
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

fn is_ident(name: &[u8]) -> bool {
    name.first()
        .is_some_and(|&f| f.is_ascii_alphabetic() || f == b'_')
        && name[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_array_assign_prefix(word: &[u8]) -> bool {
    word.strip_suffix(b"=(")
        .is_some_and(|s| is_ident(s.strip_suffix(b"+").unwrap_or(s)))
}

fn is_scalar_assign(word: &[u8]) -> bool {
    word.iter()
        .position(|&b| b == b'=')
        .is_some_and(|eq| is_ident(word[..eq].strip_suffix(b"+").unwrap_or(&word[..eq])))
}

fn push_trimmed(out: &mut Vec<SmallBytes>, slice: &[u8]) {
    let start = slice
        .iter()
        .position(|&b| !matches!(b, b' ' | b'\t'))
        .unwrap_or(slice.len());
    if start < slice.len() {
        out.push(SmallBytes::from_slice(&slice[start..]));
    }
}
