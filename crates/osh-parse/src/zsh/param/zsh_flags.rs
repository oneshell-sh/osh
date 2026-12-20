//! Parser for Zsh parameter-expansion flags: the `(...)` in `${(...)name}`.

use crate::scan::is_valid_ident;
use osh_core::{SmallBytes, Span};
use osh_hir::{
    ArithId, CaseFlag, CommentWords, FlagText, FlagTextSource, LengthUnit, PadFlag, PromptFlag,
    QuoteFlag, WordSplitFlag, ZshFlags,
};

use crate::zsh::arith::parse_arith_expr_deferred;
use crate::zsh::word::WordCtx;

/// Finds the closing `)` of a Zsh parameter-expansion or subscript flag group `(...)`,
/// respecting delimited arguments such as `(s:):)`, `(j:,:)`, and `(l:11:: :)`.
pub(crate) fn find_zsh_flag_end(body: &[u8], open: usize) -> Option<usize> {
    if body.get(open) != Some(&b'(') {
        return None;
    }
    let mut i = open + 1;
    while i < body.len() {
        let b = body[i];
        if b == b')' {
            return Some(i);
        }
        i += 1;
        match b {
            b's' | b'j' | b'I' | b'g' | b'Z' => {
                scan_delimited(body, &mut i)?;
            }
            b'l' | b'r' => {
                let (delim, _) = scan_delimited(body, &mut i)?;
                for _ in 0..2 {
                    if !body[i..].starts_with(delim) {
                        break;
                    }
                    scan_delimited(body, &mut i)?;
                }
            }
            _ => {}
        }
    }
    None
}

/// Reads one delimiter character and returns it with its closing counterpart.
pub(super) fn read_delimiter<'a>(raw: &'a [u8], pos: &mut usize) -> Option<(&'a [u8], &'a [u8])> {
    let &b = raw.get(*pos)?;
    let len = if b < 0x80 {
        1
    } else {
        crate::zsh::lexer::decode_utf8_char_at(raw, *pos).map_or(1, |(_, l)| l)
    };
    let open = &raw[*pos..*pos + len];
    *pos += len;
    let close: &[u8] = match b {
        b'(' => b")",
        b'[' => b"]",
        b'{' => b"}",
        b'<' => b">",
        _ => open,
    };
    Some((open, close))
}

/// Reads `:arg:` and returns the opening delimiter and the argument.
pub(super) fn scan_delimited<'a>(raw: &'a [u8], pos: &mut usize) -> Option<(&'a [u8], &'a [u8])> {
    let (open, close) = read_delimiter(raw, pos)?;
    let arg = scan_until(raw, pos, close)?;
    Some((open, arg))
}

/// Reads up to the next unescaped `close` and steps over it; `None` if there is none.
pub(super) fn scan_until<'a>(raw: &'a [u8], pos: &mut usize, close: &[u8]) -> Option<&'a [u8]> {
    let start = *pos;
    while *pos < raw.len() {
        if raw[*pos..].starts_with(close) {
            let arg = &raw[start..*pos];
            *pos += close.len();
            return Some(arg);
        }
        *pos += 1 + usize::from(raw[*pos] == b'\\' && *pos + 1 < raw.len());
    }
    None
}

/// Parses the flag group that starts at `body[0] == b'('`.
///
/// Returns the flags and the offset just past the closing `)`.
///
/// # Errors
///
/// Returns the message Zsh reports when the expansion is evaluated.
pub(super) fn parse_zsh_flags(
    body: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParsedFlags, SmallBytes> {
    let mut p = FlagParser {
        body,
        pos: 1,
        escapes: false,
        pattern: false,
        quote: QuoteLetters::default(),
        indirect: false,
        span,
        flags: ZshFlags::default(),
    };
    while let Some(&letter) = body.get(p.pos) {
        if letter == b')' {
            p.flags.quote = p.quote.resolve();
            return Ok(ParsedFlags {
                flags: p.flags,
                indirect: p.indirect,
                end: p.pos + 1,
            });
        }
        p.letter(letter, ctx)?;
    }
    Err(p.error(p.pos))
}

/// The flags of one expansion.
pub(super) struct ParsedFlags {
    pub(super) flags: ZshFlags,
    /// `(P)`: the value names the parameter to expand.
    pub(super) indirect: bool,
    /// Position after the closing parenthesis.
    pub(super) end: usize,
}

struct FlagParser<'a> {
    body: &'a [u8],
    pos: usize,
    /// `(p)` was seen: string arguments contain `print` escapes.
    escapes: bool,
    /// `(~)` is in effect: string arguments are patterns.
    pattern: bool,
    quote: QuoteLetters,
    indirect: bool,
    span: Span,
    flags: ZshFlags,
}

/// Quoting letters accumulate: each `q` raises the level and each `Q` lowers it.
#[derive(Default)]
struct QuoteLetters {
    quotes: u8,
    removals: u8,
    modifier: Option<QuoteFlag>,
}

impl QuoteLetters {
    fn resolve(&self) -> Option<QuoteFlag> {
        let added = self.quotes + u8::from(self.modifier.is_some());
        match added.cmp(&self.removals) {
            std::cmp::Ordering::Less => Some(QuoteFlag::Remove),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(self.modifier.unwrap_or(match self.quotes {
                1 => QuoteFlag::Backslash,
                2 => QuoteFlag::Single,
                3 => QuoteFlag::Double,
                _ => QuoteFlag::AnsiC,
            })),
        }
    }
}

impl<'a> FlagParser<'a> {
    /// The error for the letter or argument at `at`, numbered like Zsh's message.
    fn error(&self, at: usize) -> SmallBytes {
        SmallBytes::from(format!(
            "error in flags near position {} in '${{{}}}'",
            3 + at,
            String::from_utf8_lossy(self.body)
        ))
    }

    fn arg(&mut self) -> Result<&'a [u8], SmallBytes> {
        let start = self.pos;
        match scan_delimited(self.body, &mut self.pos) {
            Some((_, arg)) => Ok(arg),
            None => Err(self.error(start)),
        }
    }

    fn letter(&mut self, letter: u8, ctx: &mut WordCtx<'_, '_>) -> Result<(), SmallBytes> {
        let at = self.pos;
        self.pos += 1;
        match letter {
            b'@' => self.flags.keep_array = true,
            b'A' => self.flags.assign_array = true,
            b'k' => self.flags.keys = true,
            b'v' => self.flags.values = true,
            b't' => self.flags.type_name = true,
            b'P' => self.indirect = true,
            b'X' => self.flags.strict = true,
            b'*' => self.flags.extended_glob = true,
            b'S' => self.flags.substring = true,
            b'M' => self.flags.report.matched = true,
            b'R' => self.flags.report.rest = true,
            b'B' => self.flags.report.begin = true,
            b'E' => self.flags.report.end = true,
            b'N' => self.flags.report.length = true,
            b'#' => self.flags.char_codes = true,
            b'D' => self.flags.named_dirs = true,
            b'V' => self.flags.visible = true,
            b'u' => self.flags.unique = true,
            b'm' => self.flags.display_width = true,
            b'e' => self.flags.eval = true,
            b'c' => self.flags.length_unit = Some(LengthUnit::Chars),
            b'w' => self.flags.length_unit = Some(LengthUnit::Words),
            b'W' => self.flags.length_unit = Some(LengthUnit::AllWords),
            b'U' => self.flags.case = Some(CaseFlag::Upper),
            b'L' => self.flags.case = Some(CaseFlag::Lower),
            b'C' => self.flags.case = Some(CaseFlag::Capitalize),
            b'p' => self.escapes = true,
            b'~' => self.pattern = !self.pattern,
            b'F' => self.flags.join = Some(FlagText::literal("\n")),
            b'f' => self.flags.split = Some(FlagText::literal("\n")),
            b'0' => self.flags.split = Some(FlagText::literal("\0")),
            b'o' => {
                self.flags.sort.get_or_insert_default();
            }
            b'O' => self.flags.sort.get_or_insert_default().descending = true,
            b'a' => self.flags.sort.get_or_insert_default().by_index = true,
            b'i' => self.flags.sort.get_or_insert_default().ignore_case = true,
            b'n' => self.flags.sort.get_or_insert_default().numeric = true,
            b'-' => self.flags.sort.get_or_insert_default().signed = true,
            b'%' => {
                self.flags.prompt = Some(match self.flags.prompt {
                    None => PromptFlag::Percent,
                    Some(_) => PromptFlag::Full,
                });
            }
            b'q' | b'b' | b'Q' => return self.quote_letter(letter, at),
            b'j' => {
                let arg = self.arg()?;
                self.flags.join = Some(self.text(arg, ctx));
            }
            b's' => {
                let arg = self.arg()?;
                self.flags.split = Some(self.text(arg, ctx));
            }
            b'I' => {
                let arg = self.arg()?;
                self.flags.match_index = Some(self.number(arg, ctx));
            }
            b'g' => self.escape_options()?,
            b'z' => self.flags.words = Some(WordSplitFlag::default()),
            b'Z' => self.word_options()?,
            b'l' => self.flags.pad_left = Some(self.padding(ctx)?),
            b'r' => self.flags.pad_right = Some(self.padding(ctx)?),
            _ => return Err(self.error(at)),
        }
        Ok(())
    }

    /// `q`, `qq`, `qqq`, `qqqq`, `q-`, `q+`, `b` and `Q`.
    fn quote_letter(&mut self, letter: u8, at: usize) -> Result<(), SmallBytes> {
        if letter == b'Q' {
            self.quote.removals = self.quote.removals.saturating_add(1);
            return Ok(());
        }
        if self.quote.modifier.is_some() {
            return Err(self.error(at));
        }
        let modifier = match (letter, self.body.get(self.pos)) {
            (b'b', _) => Some(QuoteFlag::Pattern),
            (_, Some(b'-')) => Some(QuoteFlag::Minimal),
            (_, Some(b'+')) => Some(QuoteFlag::Extended),
            _ => None,
        };
        match modifier {
            Some(_) if self.quote.quotes > 0 => return Err(self.error(at)),
            Some(m) => {
                self.quote.modifier = Some(m);
                self.pos += usize::from(letter == b'q');
            }
            None if self.quote.quotes == 4 => return Err(self.error(at)),
            None => self.quote.quotes += 1,
        }
        Ok(())
    }

    fn escape_options(&mut self) -> Result<(), SmallBytes> {
        let start = self.pos + 1;
        let arg = self.arg()?;
        let opts = self.flags.escapes.get_or_insert_default();
        for (i, &ch) in arg.iter().enumerate() {
            match ch {
                b'c' => opts.control = true,
                b'e' => opts.emacs = true,
                b'o' => opts.octal = true,
                _ => return Err(self.error(start + i)),
            }
        }
        Ok(())
    }

    fn word_options(&mut self) -> Result<(), SmallBytes> {
        let start = self.pos + 1;
        let arg = self.arg()?;
        let opts = self.flags.words.get_or_insert_default();
        for (i, &ch) in arg.iter().enumerate() {
            match ch {
                b'c' => opts.comments = CommentWords::Keep,
                b'C' => opts.comments = CommentWords::Strip,
                b'n' => opts.newlines_as_space = true,
                _ => return Err(self.error(start + i)),
            }
        }
        Ok(())
    }

    /// `:width:`, optionally followed by `:fill:` and `:once:` with the same delimiter.
    fn padding(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<PadFlag, SmallBytes> {
        let start = self.pos;
        let (delim, width) =
            scan_delimited(self.body, &mut self.pos).ok_or_else(|| self.error(start))?;
        let width = self.number(width, ctx);
        let mut texts = [None, None];
        for text in &mut texts {
            if !self.body[self.pos..].starts_with(delim) {
                break;
            }
            let arg = self.arg()?;
            *text = Some(self.text(arg, ctx));
        }
        let [fill, once] = texts;
        Ok(PadFlag { width, fill, once })
    }

    /// A numeric argument; a malformed expression is reported when it is evaluated.
    fn number(&self, arg: &[u8], ctx: &mut WordCtx<'_, '_>) -> ArithId {
        parse_arith_expr_deferred(arg, self.span, ctx)
    }

    fn text(&self, arg: &[u8], ctx: &mut WordCtx<'_, '_>) -> FlagText {
        let source = match arg.strip_prefix(b"$") {
            Some(name) if self.escapes && is_valid_ident(name) => {
                FlagTextSource::Param(ctx.interner.intern(name))
            }
            _ if self.escapes => FlagTextSource::Escaped(SmallBytes::from_slice(arg)),
            _ => FlagTextSource::Literal(SmallBytes::from_slice(arg)),
        };
        FlagText {
            source,
            pattern: self.pattern,
        }
    }
}
