//! Single-frame ANSI terminal renderer with Zsh `region_highlight` styling,
//! `POSTDISPLAY` ghost text, right-aligned `RPROMPT`, and accurate escape-width tracking.

use std::fmt::Write as _;

use osh_core::{Fd, SmallBytes};
use osh_sys::OsWorld;

/// Terminal color parsed from a Zsh `region_highlight` style specification.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum Color {
    Default,
    Named(u8),
    Palette256(u8),
    Rgb(u8, u8, u8),
}

/// Visual attributes parsed from a Zsh `region_highlight` entry.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct HighlightStyle {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub standout: bool,
}

impl HighlightStyle {
    /// Returns `true` when no styling attributes are active.
    #[inline]
    #[must_use]
    pub const fn is_plain(self) -> bool {
        self.fg.is_none()
            && self.bg.is_none()
            && !self.bold
            && !self.dim
            && !self.italic
            && !self.underline
            && !self.standout
    }

    fn merge(&mut self, other: Self) {
        if let Some(fg) = other.fg {
            self.fg = Some(fg);
        }
        if let Some(bg) = other.bg {
            self.bg = Some(bg);
        }
        self.bold |= other.bold;
        self.dim |= other.dim;
        self.italic |= other.italic;
        self.underline |= other.underline;
        self.standout |= other.standout;
    }

    /// Appends the ANSI SGR escape sequence for this style to `out`.
    pub fn write_sgr(self, out: &mut Vec<u8>) {
        if self.is_plain() {
            return;
        }
        let mut sgr = String::from("\x1b[");
        let mut first = true;
        let mut push_code = |code: &str| {
            if !first {
                sgr.push(';');
            }
            sgr.push_str(code);
            first = false;
        };
        if self.bold {
            push_code("1");
        }
        if self.dim {
            push_code("2");
        }
        if self.italic {
            push_code("3");
        }
        if self.underline {
            push_code("4");
        }
        if self.standout {
            push_code("7");
        }
        if let Some(fg) = self.fg {
            write_color_sgr(&mut sgr, &mut first, fg, true);
        }
        if let Some(bg) = self.bg {
            write_color_sgr(&mut sgr, &mut first, bg, false);
        }
        sgr.push('m');
        out.extend_from_slice(sgr.as_bytes());
    }
}

/// Character-indexed highlight span parsed from Zsh `$region_highlight`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct HighlightSpan {
    /// Inclusive 0-based character start offset into `BUFFER`.
    pub start: usize,
    /// Exclusive 0-based character end offset into `BUFFER`.
    pub end: usize,
    pub style: HighlightStyle,
}

/// Parses Zsh `$region_highlight` entries (`"<start> <end> <style>[ memo=...]"`)
/// into typed [`HighlightSpan`] values.
#[must_use]
pub fn parse_region_highlight(specs: &[SmallBytes]) -> Vec<HighlightSpan> {
    let mut spans = Vec::with_capacity(specs.len());
    for raw in specs {
        let Ok(spec) = raw.as_str() else {
            continue;
        };
        let mut parts = spec.split_whitespace();
        let Some(start_tok) = parts.next() else {
            continue;
        };
        // Skip predisplay-targeted spans (`P0 4 ...`) when styling BUFFER.
        if start_tok.starts_with('P') {
            continue;
        }
        let Some(end_tok) = parts.next() else {
            continue;
        };
        let Some(style_tok) = parts.next() else {
            continue;
        };
        let (Ok(start), Ok(end)) = (start_tok.parse::<usize>(), end_tok.parse::<usize>()) else {
            continue;
        };
        if start >= end {
            continue;
        }
        let style = parse_style_list(style_tok);
        if !style.is_plain() {
            spans.push(HighlightSpan { start, end, style });
        }
    }
    spans
}

/// Computes the terminal display column width of `bytes`, ignoring ANSI CSI/OSC
/// escape sequences, Zsh `%{...%}`, and Bash readline `\x01...\x02` zero-width wrappers.
#[must_use]
pub fn visible_width(bytes: &[u8]) -> usize {
    let mut width = 0usize;
    let mut i = 0usize;
    let mut in_zero_width = false;

    while i < bytes.len() {
        if bytes[i] == 0x01 {
            in_zero_width = true;
            i += 1;
            continue;
        }
        if bytes[i] == 0x02 {
            in_zero_width = false;
            i += 1;
            continue;
        }
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'{' {
                in_zero_width = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'}' {
                in_zero_width = false;
                i += 2;
                continue;
            }
        }
        if bytes[i] == 0x1b {
            i = skip_ansi_escape(bytes, i);
            continue;
        }
        let (ch, step) = decode_one_utf8(&bytes[i..]);
        i += step;
        if !in_zero_width {
            width += char_display_width(ch);
        }
    }
    width
}

/// Strips raw Zsh `%{`/`%}` and Bash readline `\x01`/`\x02` zero-width delimiters
/// while preserving the escape sequences inside them.
#[must_use]
pub(crate) fn strip_zsh_zero_width_markers(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if matches!(bytes[i], 0x01 | 0x02) {
            i += 1;
            continue;
        }
        if bytes[i] == b'%' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'{' | b'}') {
            i += 2;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Input snapshot rendered in a single buffered terminal frame.
#[derive(Clone, Debug)]
pub(crate) struct RenderFrame<'a> {
    pub prompt: &'a [u8],
    pub rprompt: &'a [u8],
    pub predisplay: &'a str,
    pub buffer: &'a str,
    pub cursor_byte: usize,
    pub postdisplay: &'a str,
    pub region_highlight: &'a [SmallBytes],
    pub status_line: Option<&'a str>,
    pub menu_rows: &'a [String],
    pub term_cols: usize,
    pub clear_screen: bool,
}

/// Stateful single-frame ANSI renderer tracking previous cursor and bottom row offsets.
#[derive(Clone, Default, Debug)]
pub(crate) struct ScreenRenderer {
    prev_cursor_row: usize,
    prev_end_row: usize,
    last_prompt: Option<Vec<u8>>,
    prev_had_overlay: bool,
}

impl ScreenRenderer {
    pub(crate) const fn had_overlay(&self) -> bool {
        self.prev_had_overlay
    }

    pub(crate) fn reset(&mut self) {
        self.prev_cursor_row = 0;
        self.prev_end_row = 0;
        self.last_prompt = None;
        self.prev_had_overlay = false;
    }

    /// Forces the next render frame to emit the full prompt text (used by `zle -R`).
    pub(crate) fn invalidate_prompt(&mut self) {
        self.last_prompt = None;
    }

    /// Clears display below the current line and resets tracked row offsets so the next
    /// frame cleanly redraws the prompt after external output or TUI exit (`zle -I`).
    pub(crate) fn invalidate<W: OsWorld>(&mut self, world: &mut W, out_fd: Fd) {
        write_all_fd(world, out_fd, b"\r\x1b[J");
        self.prev_cursor_row = 0;
        self.prev_end_row = 0;
        self.last_prompt = None;
        self.prev_had_overlay = false;
    }

    /// Moves the cursor to the bottom rendered row of the current frame, writes `suffix`
    /// (typically `\r\n` or `^C\r\n`), and resets row tracking for the next prompt.
    pub(crate) fn finish_line<W: OsWorld>(&mut self, world: &mut W, out_fd: Fd, suffix: &[u8]) {
        let down = self.prev_end_row.saturating_sub(self.prev_cursor_row);
        if down == 0 {
            write_all_fd(world, out_fd, suffix);
        } else {
            let mut out = Vec::with_capacity(16 + suffix.len());
            let _ = write!(ByteWriter(&mut out), "\x1b[{down}B");
            out.extend_from_slice(suffix);
            write_all_fd(world, out_fd, &out);
        }
        self.prev_cursor_row = 0;
        self.prev_end_row = 0;
        self.last_prompt = None;
        self.prev_had_overlay = false;
    }

    /// Renders `frame` into a single byte buffer and flushes it via one `write_fd` call.
    pub(crate) fn render<W: OsWorld>(
        &mut self,
        world: &mut W,
        out_fd: Fd,
        frame: &RenderFrame<'_>,
    ) {
        let cols = frame.term_cols.max(1);
        let prompt_clean = strip_zsh_zero_width_markers(frame.prompt);
        let rprompt_clean = strip_zsh_zero_width_markers(frame.rprompt);
        let (prompt_rows, prompt_tail_cols) = measure_ansi_text(frame.prompt, cols);

        let mut out = Vec::with_capacity(
            prompt_clean.len() + frame.buffer.len() * 2 + frame.postdisplay.len() + 128,
        );

        let reuse_prompt = !frame.clear_screen
            && prompt_rows == 0
            && prompt_tail_cols < cols
            && self.last_prompt.as_deref() == Some(prompt_clean.as_slice());

        if frame.clear_screen {
            out.extend_from_slice(b"\x1b[2J\x1b[H");
            self.prev_cursor_row = 0;
            self.prev_end_row = 0;
        } else {
            if self.prev_cursor_row > 0 {
                let _ = write!(ByteWriter(&mut out), "\x1b[{}A", self.prev_cursor_row);
            }
            out.push(b'\r');
            if reuse_prompt {
                if prompt_tail_cols > 0 {
                    let _ = write!(ByteWriter(&mut out), "\x1b[{prompt_tail_cols}C");
                }
                out.extend_from_slice(b"\x1b[J");
            } else {
                out.extend_from_slice(b"\x1b[J");
            }
        }

        if !reuse_prompt {
            emit_with_crlf(&prompt_clean, &mut out);
            self.last_prompt = Some(prompt_clean);
        }
        emit_with_crlf(frame.predisplay.as_bytes(), &mut out);

        let spans = parse_region_highlight(frame.region_highlight);
        emit_highlighted_buffer(frame.buffer, &spans, &mut out);

        if !frame.postdisplay.is_empty() {
            out.extend_from_slice(b"\x1b[90m");
            emit_with_crlf(frame.postdisplay.as_bytes(), &mut out);
            out.extend_from_slice(b"\x1b[0m");
        }

        let (mut end_row, mut end_col) = (prompt_rows, prompt_tail_cols);
        advance_position(frame.predisplay, cols, &mut end_row, &mut end_col);
        advance_position(frame.buffer, cols, &mut end_row, &mut end_col);
        advance_position(frame.postdisplay, cols, &mut end_row, &mut end_col);

        if !rprompt_clean.is_empty() && end_row == prompt_rows {
            let rprompt_cols = visible_width(frame.rprompt);
            if rprompt_cols > 0 && end_col + 1 + rprompt_cols <= cols {
                let pad = cols - end_col - rprompt_cols;
                out.resize(out.len() + pad, b' ');
                out.extend_from_slice(&rprompt_clean);
                end_col = cols;
            }
        }

        if let Some(status) = frame.status_line {
            out.extend_from_slice(b"\r\n");
            emit_with_crlf(status.as_bytes(), &mut out);
            let (extra_rows, tail_col) = measure_ansi_text(status.as_bytes(), cols);
            end_row += 1 + extra_rows;
            end_col = tail_col;
        }

        for row in frame.menu_rows {
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(row.as_bytes());
            let w = visible_width(row.as_bytes());
            let extra_wraps = if w > 0 { (w - 1) / cols } else { 0 };
            end_row += 1 + extra_wraps;
            end_col = w % cols;
        }

        let (mut cursor_row, mut cursor_col) = (prompt_rows, prompt_tail_cols);
        advance_position(frame.predisplay, cols, &mut cursor_row, &mut cursor_col);
        let lbuf = &frame.buffer[..frame.cursor_byte.min(frame.buffer.len())];
        advance_position(lbuf, cols, &mut cursor_row, &mut cursor_col);

        let up = end_row.saturating_sub(cursor_row);
        if up > 0 {
            let _ = write!(ByteWriter(&mut out), "\x1b[{up}A");
        }
        out.push(b'\r');
        let move_col = cursor_col.min(cols.saturating_sub(1));
        if move_col > 0 {
            let _ = write!(ByteWriter(&mut out), "\x1b[{move_col}C");
        }

        let _ = end_col;
        self.prev_cursor_row = cursor_row;
        self.prev_end_row = end_row;
        self.prev_had_overlay = !frame.postdisplay.is_empty()
            || frame.status_line.is_some()
            || !frame.menu_rows.is_empty();
        write_all_fd(world, out_fd, &out);
    }
}

/// Writes `bytes` completely to `fd`, retrying on `EINTR` and short writes.
pub(crate) fn write_all_fd<W: OsWorld>(world: &mut W, fd: Fd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match world.write_fd(fd, bytes) {
            Ok(0) => break,
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.is_interrupted() => {}
            Err(_) => break,
        }
    }
}

struct ByteWriter<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for ByteWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

fn emit_highlighted_buffer(buffer: &str, spans: &[HighlightSpan], out: &mut Vec<u8>) {
    if spans.is_empty() {
        emit_with_crlf(buffer.as_bytes(), out);
        return;
    }

    let chars: Vec<char> = buffer.chars().collect();
    let mut styles = vec![HighlightStyle::default(); chars.len()];
    for span in spans {
        let start = span.start.min(chars.len());
        let end = span.end.min(chars.len());
        for slot in &mut styles[start..end] {
            slot.merge(span.style);
        }
    }

    let mut active = HighlightStyle::default();
    let mut enc = [0u8; 4];
    for (&ch, &style) in chars.iter().zip(&styles) {
        if style != active {
            if !active.is_plain() {
                out.extend_from_slice(b"\x1b[0m");
            }
            if !style.is_plain() {
                style.write_sgr(out);
            }
            active = style;
        }
        if ch == '\n' {
            out.extend_from_slice(b"\r\n");
        } else {
            out.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
        }
    }
    if !active.is_plain() {
        out.extend_from_slice(b"\x1b[0m");
    }
}

fn emit_with_crlf(bytes: &[u8], out: &mut Vec<u8>) {
    let mut prev = 0u8;
    for &b in bytes {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
}

/// Measures the `(rows_down, final_col)` cursor offset after printing ANSI/Zsh prompt bytes
/// on a terminal of width `cols` (`>= 1`), ignoring ANSI CSI/OSC escapes and `%{...%}` wrappers.
pub(crate) fn measure_ansi_text(bytes: &[u8], cols: usize) -> (usize, usize) {
    let cols = cols.max(1);
    let mut row = 0usize;
    let mut col = 0usize;
    let mut i = 0usize;
    let mut in_zero_width = false;

    while i < bytes.len() {
        if bytes[i] == 0x01 {
            in_zero_width = true;
            i += 1;
            continue;
        }
        if bytes[i] == 0x02 {
            in_zero_width = false;
            i += 1;
            continue;
        }
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'{' {
                in_zero_width = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'}' {
                in_zero_width = false;
                i += 2;
                continue;
            }
        }
        if bytes[i] == 0x1b {
            i = skip_ansi_escape(bytes, i);
            continue;
        }
        if bytes[i] == b'\n' {
            row += 1;
            col = 0;
            i += 1;
            continue;
        }
        if bytes[i] == b'\r' {
            col = 0;
            i += 1;
            continue;
        }
        let (ch, step) = decode_one_utf8(&bytes[i..]);
        i += step;
        if !in_zero_width {
            advance_cell_width(char_display_width(ch), cols, &mut row, &mut col);
        }
    }
    (row, col)
}

#[inline]
fn advance_cell_width(w: usize, cols: usize, row: &mut usize, col: &mut usize) {
    if w == 0 {
        return;
    }
    if *col >= cols || (*col > 0 && *col + w > cols) {
        *row += 1;
        *col = 0;
    }
    *col += w;
    if *col > cols {
        *row += (*col - 1) / cols;
        *col = ((*col - 1) % cols) + 1;
    }
}

fn advance_position(text: &str, cols: usize, row: &mut usize, col: &mut usize) {
    let cols = cols.max(1);
    for ch in text.chars() {
        if ch == '\n' {
            *row += 1;
            *col = 0;
            continue;
        }
        if ch == '\r' {
            *col = 0;
            continue;
        }
        advance_cell_width(char_display_width(ch), cols, row, col);
    }
}

fn parse_style_list(spec: &str) -> HighlightStyle {
    let mut style = HighlightStyle::default();
    for raw_tok in spec.split(',') {
        let tok = raw_tok.trim();
        if tok.is_empty() {
            continue;
        }
        if let Some(color_spec) = tok.strip_prefix("fg=") {
            style.fg = parse_color(color_spec);
        } else if let Some(color_spec) = tok.strip_prefix("bg=") {
            style.bg = parse_color(color_spec);
        } else {
            match tok {
                "none" => style = HighlightStyle::default(),
                "bold" => style.bold = true,
                "dim" | "faint" => style.dim = true,
                "italic" => style.italic = true,
                "underline" => style.underline = true,
                "standout" | "reverse" => style.standout = true,
                _ => {}
            }
        }
    }
    style
}

fn parse_color(spec: &str) -> Option<Color> {
    if let Some(hex) = spec.strip_prefix('#') {
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(Color::Rgb(r, g, b));
        }
        if hex.len() == 3 {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            return Some(Color::Rgb(r, g, b));
        }
        return None;
    }
    if let Ok(idx) = spec.parse::<u8>() {
        return Some(Color::Palette256(idx));
    }
    match spec.to_ascii_lowercase().as_str() {
        "default" | "none" => Some(Color::Default),
        "black" => Some(Color::Named(0)),
        "red" => Some(Color::Named(1)),
        "green" => Some(Color::Named(2)),
        "yellow" => Some(Color::Named(3)),
        "blue" => Some(Color::Named(4)),
        "magenta" => Some(Color::Named(5)),
        "cyan" => Some(Color::Named(6)),
        "white" => Some(Color::Named(7)),
        "brightblack" | "gray" | "grey" => Some(Color::Named(8)),
        "brightred" => Some(Color::Named(9)),
        "brightgreen" => Some(Color::Named(10)),
        "brightyellow" => Some(Color::Named(11)),
        "brightblue" => Some(Color::Named(12)),
        "brightmagenta" => Some(Color::Named(13)),
        "brightcyan" => Some(Color::Named(14)),
        "brightwhite" => Some(Color::Named(15)),
        _ => None,
    }
}

fn write_color_sgr(sgr: &mut String, first: &mut bool, color: Color, is_fg: bool) {
    if !*first {
        sgr.push(';');
    }
    *first = false;
    match color {
        Color::Default => sgr.push_str(if is_fg { "39" } else { "49" }),
        Color::Named(n) if n < 8 => {
            let base = if is_fg { 30 } else { 40 };
            let _ = write!(sgr, "{}", base + n);
        }
        Color::Named(n) => {
            let base = if is_fg { 90 } else { 100 };
            let _ = write!(sgr, "{}", base + (n - 8));
        }
        Color::Palette256(idx) => {
            let prefix = if is_fg { "38;5;" } else { "48;5;" };
            let _ = write!(sgr, "{prefix}{idx}");
        }
        Color::Rgb(r, g, b) => {
            let prefix = if is_fg { "38;2;" } else { "48;2;" };
            let _ = write!(sgr, "{prefix}{r};{g};{b}");
        }
    }
}

fn skip_ansi_escape(bytes: &[u8], start: usize) -> usize {
    if start + 1 >= bytes.len() {
        return bytes.len();
    }
    match bytes[start + 1] {
        b'[' => {
            let mut i = start + 2;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
            }
            i
        }
        b']' => {
            let mut i = start + 2;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    return i + 1;
                }
                if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                    return i + 2;
                }
                i += 1;
            }
            i
        }
        _ => (start + 2).min(bytes.len()),
    }
}

fn decode_one_utf8(bytes: &[u8]) -> (char, usize) {
    let max_len = bytes.len().min(4);
    for len in 1..=max_len {
        if let Ok(s) = std::str::from_utf8(&bytes[..len])
            && let Some(ch) = s.chars().next()
        {
            return (ch, len);
        }
    }
    ('\u{FFFD}', 1)
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if ch.is_control() || (0x0300..=0x036f).contains(&cp) || matches!(cp, 0x200b..=0x200d | 0xfeff)
    {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115f
            | 0x2e80..=0x303e
            | 0x3041..=0x33bf
            | 0x3400..=0x4dbf
            | 0x4e00..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6b
            | 0xff01..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1f9ff
    ) {
        2
    } else {
        1
    }
}
