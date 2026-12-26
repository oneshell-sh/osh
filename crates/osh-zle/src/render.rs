//! Single-frame ANSI terminal renderer with Zsh `region_highlight` styling,
//! `POSTDISPLAY` ghost text, right-aligned `RPROMPT`, and accurate escape-width tracking.

use std::fmt::Write as _;

#[path = "render_highlight.rs"]
mod render_highlight;

use osh_core::{Fd, SmallBytes};
use osh_sys::OsWorld;

pub use render_highlight::rgb_to_nearcolor_256;
use render_highlight::{
    SGR_RESET_PREFIX, ZleHighlightConfig, emit_styled_text, parse_highlight_spans,
    parse_predisplay_highlight, write_color_sgr,
};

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

    pub(crate) fn merge(&mut self, other: Self) {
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
    parse_highlight_spans(specs, false)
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
    pub zle_highlight: &'a [SmallBytes],
    pub nearcolor: bool,
    pub status_line: Option<&'a str>,
    pub menu_rows: &'a [String],
    pub term_cols: usize,
    pub clear_screen: bool,
    pub suppress_termcap: bool,
    pub modern_tty: bool,
}

/// Returns `true` when `TERM` represents a terminal supporting DEC 2026 and OSC 133.
#[must_use]
pub fn term_supports_modern_ux(term: &[u8]) -> bool {
    if term.is_empty() {
        return false;
    }
    let starts_screen_ci =
        |pfx: &[u8]| term.len() >= pfx.len() && term[..pfx.len()].eq_ignore_ascii_case(pfx);
    !term.eq_ignore_ascii_case(b"dumb")
        && !term.eq_ignore_ascii_case(b"vt100")
        && !term.eq_ignore_ascii_case(b"vt220")
        && !term.eq_ignore_ascii_case(b"vt52")
        && !term.eq_ignore_ascii_case(b"linux")
        && !term.eq_ignore_ascii_case(b"ansi")
        && !term.eq_ignore_ascii_case(b"screen")
        && !starts_screen_ci(b"screen.")
        && !starts_screen_ci(b"screen-")
}

/// Returns `true` when modern terminal UX (`DEC 2026` / `OSC 133`) is enabled for `state`.
#[must_use]
pub fn modern_tty_enabled(state: &osh_state::ShellState) -> bool {
    if crate::sync::read_scalar_bytes(state, "OSH_TERM_INTEGRATION")
        .is_some_and(|v| v.as_bytes() == b"0")
    {
        return false;
    }
    let term = crate::sync::read_scalar_bytes(state, "TERM");
    term_supports_modern_ux(term.as_ref().map_or(&[], SmallBytes::as_bytes))
}

/// Emits `OSC 133;C` (command execution start) when modern TTY UX is active on `out_fd`.
pub fn emit_osc133_cmd_start<W: OsWorld>(state: &osh_state::ShellState, world: &mut W, out_fd: Fd) {
    if world.isatty(out_fd)
        && modern_tty_enabled(state)
        && !state.zle_ref().is_some_and(|z| z.tc_transform.is_some())
    {
        write_all_fd(world, out_fd, b"\x1b]133;C\x07");
    }
}

/// Emits `OSC 133;D;<exit_code>` (command execution end) when modern TTY UX is active on `out_fd`.
pub fn emit_osc133_cmd_end<W: OsWorld>(
    state: &osh_state::ShellState,
    world: &mut W,
    out_fd: Fd,
    exit_code: i32,
) {
    if world.isatty(out_fd)
        && modern_tty_enabled(state)
        && !state.zle_ref().is_some_and(|z| z.tc_transform.is_some())
    {
        let seq = format!("\x1b]133;D;{exit_code}\x07");
        write_all_fd(world, out_fd, seq.as_bytes());
    }
}

/// Stateful single-frame ANSI renderer tracking previous cursor and bottom row offsets.
#[derive(Clone, Default, Debug)]
pub(crate) struct ScreenRenderer {
    prev_cursor_row: usize,
    prev_end_row: usize,
    last_prompt: Option<Vec<u8>>,
    prev_had_overlay: bool,
    trashed_rows: Option<usize>,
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
        self.trashed_rows = None;
    }

    /// Forces the next render frame to emit the full prompt text (used by `zle -R`).
    pub(crate) fn invalidate_prompt(&mut self) {
        self.last_prompt = None;
    }

    /// Moves below the current rendered frame immediately on `zle -I` and records the
    /// row distance so a subsequent `zle reset-prompt` can reclaim those rows.
    pub(crate) fn trash_display(&mut self) -> Option<Vec<u8>> {
        if self.trashed_rows.is_some() {
            return None;
        }
        let down = self.prev_end_row.saturating_sub(self.prev_cursor_row);
        let mut out = Vec::with_capacity(16);
        if down > 0 {
            let _ = write!(ByteWriter(&mut out), "\x1b[{down}B");
        }
        out.extend_from_slice(b"\r\n");
        self.trashed_rows = Some(self.prev_end_row + 1);
        self.prev_cursor_row = 0;
        self.prev_end_row = 0;
        self.last_prompt = None;
        self.prev_had_overlay = false;
        Some(out)
    }

    /// Restores row tracking saved by [`Self::trash_display`] so `zle reset-prompt`
    /// redraws over the original prompt instead of duplicating it.
    pub(crate) fn reclaim_trashed_for_reset(&mut self) {
        if let Some(rows) = self.trashed_rows.take() {
            self.prev_cursor_row = rows;
            self.prev_end_row = rows;
        }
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
        self.trashed_rows = None;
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
        self.trashed_rows = None;
    }

    /// Renders `frame` into a single byte buffer and flushes it via one `write_fd` call.
    pub(crate) fn render<W: OsWorld>(
        &mut self,
        world: &mut W,
        out_fd: Fd,
        frame: &RenderFrame<'_>,
    ) {
        self.trashed_rows = None;
        let cols = frame.term_cols.max(1);
        let prompt_clean = strip_zsh_zero_width_markers(frame.prompt);
        let rprompt_clean = strip_zsh_zero_width_markers(frame.rprompt);
        if prompt_clean.is_empty()
            && rprompt_clean.is_empty()
            && frame.predisplay.is_empty()
            && frame.buffer.is_empty()
            && frame.postdisplay.is_empty()
            && frame.status_line.is_none()
            && frame.menu_rows.is_empty()
            && !frame.clear_screen
            && self.prev_cursor_row == 0
            && self.prev_end_row == 0
            && !self.prev_had_overlay
        {
            self.last_prompt = Some(prompt_clean);
            return;
        }
        let (prompt_rows, prompt_tail_cols) = measure_ansi_text(frame.prompt, cols);

        let mut out = Vec::with_capacity(
            prompt_clean.len() + frame.buffer.len() * 2 + frame.postdisplay.len() + 160,
        );
        if frame.modern_tty {
            out.extend_from_slice(b"\x1b[?2026h");
        }

        let reuse_prompt = !frame.clear_screen
            && prompt_rows == 0
            && prompt_tail_cols < cols
            && self.last_prompt.as_deref() == Some(prompt_clean.as_slice());

        let zle_hl = ZleHighlightConfig::parse(frame.zle_highlight);
        let has_custom = zle_hl.has_custom_codes();

        if frame.clear_screen {
            if has_custom {
                out.extend_from_slice(SGR_RESET_PREFIX);
            }
            if !frame.suppress_termcap {
                out.extend_from_slice(b"\x1b[2J\x1b[H");
            }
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
                if !frame.suppress_termcap {
                    out.extend_from_slice(b"\x1b[J");
                }
            } else if !frame.suppress_termcap {
                out.extend_from_slice(b"\x1b[J");
            }
        }

        if !reuse_prompt {
            let emit_osc = frame.modern_tty && !prompt_clean.windows(6).any(|w| w == b"\x1b]133;");
            if emit_osc {
                out.extend_from_slice(b"\x1b]133;A\x07");
            }
            emit_with_crlf(&prompt_clean, &mut out);
            if emit_osc {
                out.extend_from_slice(b"\x1b]133;B\x07");
            }
            self.last_prompt = Some(prompt_clean);
        }
        if has_custom {
            out.extend_from_slice(SGR_RESET_PREFIX);
        }
        let pre_spans = parse_predisplay_highlight(frame.region_highlight);
        let buf_spans = parse_region_highlight(frame.region_highlight);
        emit_styled_text(
            frame.predisplay,
            &pre_spans,
            &zle_hl,
            frame.nearcolor,
            &mut out,
        );
        emit_styled_text(frame.buffer, &buf_spans, &zle_hl, frame.nearcolor, &mut out);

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
        if frame.modern_tty {
            out.extend_from_slice(b"\x1b[?2026l");
        }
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

pub(crate) fn emit_with_crlf(bytes: &[u8], out: &mut Vec<u8>) {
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

#[cfg(test)]
mod tests {
    use super::term_supports_modern_ux;

    #[test]
    fn term_supports_modern_ux_excludes_legacy_and_screen() {
        for legacy in [
            b"".as_slice(),
            b"dumb",
            b"DUMB",
            b"vt100",
            b"vt220",
            b"vt52",
            b"linux",
            b"ansi",
            b"screen",
            b"screen-256color",
            b"screen.xterm-256color",
            b"SCREEN.xterm",
        ] {
            assert!(!term_supports_modern_ux(legacy), "should reject {legacy:?}");
        }
        for modern in [
            b"xterm-256color".as_slice(),
            b"tmux-256color",
            b"xterm-kitty",
        ] {
            assert!(term_supports_modern_ux(modern), "should allow {modern:?}");
        }
    }
}
