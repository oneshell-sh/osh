//! Zsh `region_highlight` / `zle_highlight` parsing, `zsh/nearcolor` CIE L*a*b* RGB-to-256
//! quantization, `P<start> <end>` predisplay highlighting, and incremental SGR rendering.

use std::fmt::Write as _;
use std::sync::OnceLock;

use osh_core::SmallBytes;

use crate::render::{Color, HighlightSpan, HighlightStyle, emit_with_crlf};

/// Reset sequence emitted before the buffer (and on clear-screen) when custom `zle_highlight`
/// codes are configured, matching Zsh `Src/Zle/zle_refresh.c` (`\x1b[0m\x1b[27m\x1b[24m`).
pub(crate) const SGR_RESET_PREFIX: &[u8] = b"\x1b[0m\x1b[27m\x1b[24m";

/// Custom color wrapper codes parsed from Zsh `$zle_highlight`.
#[derive(Clone, Default, Eq, PartialEq, Debug)]
pub(crate) struct ZleHighlightConfig {
    pub fg_start_code: Option<Vec<u8>>,
    pub fg_end_code: Option<Vec<u8>>,
    pub bg_start_code: Option<Vec<u8>>,
    pub bg_end_code: Option<Vec<u8>>,
}

impl ZleHighlightConfig {
    /// Parses `fg_start_code`, `fg_end_code`, `bg_start_code`, and `bg_end_code` entries from
    /// `$zle_highlight`, splitting on the first `:` and stripping optional matching quotes.
    #[must_use]
    pub(crate) fn parse(entries: &[SmallBytes]) -> Self {
        let mut cfg = Self::default();
        for raw in entries {
            let bytes = raw.as_bytes();
            let Some(colon) = bytes.iter().position(|&b| b == b':') else {
                continue;
            };
            let key = &bytes[..colon];
            let val = strip_matching_quotes(&bytes[colon + 1..]);
            match key {
                b"fg_start_code" => cfg.fg_start_code = Some(val.to_vec()),
                b"fg_end_code" => cfg.fg_end_code = Some(val.to_vec()),
                b"bg_start_code" => cfg.bg_start_code = Some(val.to_vec()),
                b"bg_end_code" => cfg.bg_end_code = Some(val.to_vec()),
                _ => {}
            }
        }
        cfg
    }

    #[inline]
    #[must_use]
    pub(crate) const fn has_custom_codes(&self) -> bool {
        self.fg_start_code.is_some()
            || self.fg_end_code.is_some()
            || self.bg_start_code.is_some()
            || self.bg_end_code.is_some()
    }

    fn write_color(&self, color: Color, is_fg: bool, out: &mut Vec<u8>) {
        if let Color::Rgb(r, g, b) = color {
            let prefix = if is_fg { "38;2;" } else { "48;2;" };
            let _ = write!(ByteBuf(out), "\x1b[{prefix}{r};{g};{b}m");
            return;
        }
        let (start_opt, end_opt, reset_code) = if is_fg {
            (&self.fg_start_code, &self.fg_end_code, b"9")
        } else {
            (&self.bg_start_code, &self.bg_end_code, b"9")
        };
        if start_opt.is_some() || end_opt.is_some() {
            let default_start = if is_fg {
                b"\x1b[3".as_slice()
            } else {
                b"\x1b[4".as_slice()
            };
            let start = start_opt.as_deref().unwrap_or(default_start);
            let end = end_opt.as_deref().unwrap_or(b"m");
            out.extend_from_slice(start);
            match color {
                Color::Default => out.extend_from_slice(reset_code),
                Color::Named(n) | Color::Palette256(n) => {
                    let _ = write!(ByteBuf(out), "{n}");
                }
                Color::Rgb(_, _, _) => {}
            }
            out.extend_from_slice(end);
            return;
        }
        let mut sgr = String::from("\x1b[");
        let mut first = true;
        write_color_sgr(&mut sgr, &mut first, color, is_fg);
        sgr.push('m');
        out.extend_from_slice(sgr.as_bytes());
    }

    fn write_color_reset(&self, is_fg: bool, out: &mut Vec<u8>) {
        let (start_opt, end_opt) = if is_fg {
            (&self.fg_start_code, &self.fg_end_code)
        } else {
            (&self.bg_start_code, &self.bg_end_code)
        };
        if start_opt.is_some() || end_opt.is_some() {
            let default_start = if is_fg {
                b"\x1b[3".as_slice()
            } else {
                b"\x1b[4".as_slice()
            };
            let start = start_opt.as_deref().unwrap_or(default_start);
            let end = end_opt.as_deref().unwrap_or(b"m");
            out.extend_from_slice(start);
            out.push(b'9');
            out.extend_from_slice(end);
        } else {
            out.extend_from_slice(if is_fg { b"\x1b[39m" } else { b"\x1b[49m" });
        }
    }
}

fn strip_matching_quotes(bytes: &[u8]) -> &[u8] {
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        &bytes[1..bytes.len() - 1]
    } else {
        bytes
    }
}

/// Maps a 24-bit sRGB color to the nearest xterm 256-color palette index in `16..=255` using
/// CIE L*a*b* Euclidean distance (matching Zsh `Src/Modules/nearcolor.c`).
#[must_use]
pub fn rgb_to_nearcolor_256(r: u8, g: u8, b: u8) -> u8 {
    static PALETTE_LAB: OnceLock<[[f64; 3]; 240]> = OnceLock::new();
    let palette = PALETTE_LAB.get_or_init(|| {
        const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
        let mut table = [[0.0; 3]; 240];
        let mut idx = 0usize;
        for &cr in &CUBE {
            for &cg in &CUBE {
                for &cb in &CUBE {
                    table[idx] = srgb_to_lab(cr, cg, cb);
                    idx += 1;
                }
            }
        }
        for i in 0u8..24 {
            let v = 8 + 10 * i;
            table[idx] = srgb_to_lab(v, v, v);
            idx += 1;
        }
        table
    });

    let target = srgb_to_lab(r, g, b);
    let mut best_idx = 0usize;
    let mut best_dist = f64::INFINITY;
    for (i, &cand) in palette.iter().enumerate() {
        let dl = target[0] - cand[0];
        let da = target[1] - cand[1];
        let db = target[2] - cand[2];
        let dist = dl * dl + da * da + db * db;
        if dist < best_dist {
            best_dist = dist;
            best_idx = i;
        }
    }
    16 + (best_idx as u8)
}

fn srgb_to_linear(v: u8) -> f64 {
    let c = f64::from(v) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn lab_f(t: f64) -> f64 {
    if t > 0.008_856 {
        t.cbrt()
    } else {
        7.787 * t + 16.0 / 116.0
    }
}

fn srgb_to_lab(r: u8, g: u8, b: u8) -> [f64; 3] {
    let lr = srgb_to_linear(r);
    let lg = srgb_to_linear(g);
    let lb = srgb_to_linear(b);
    let x = (lr * 0.4124 + lg * 0.3576 + lb * 0.1805) / 0.95047;
    let y = lr * 0.2126 + lg * 0.7152 + lb * 0.0722;
    let z = (lr * 0.0193 + lg * 0.1192 + lb * 0.9505) / 1.08883;
    let fx = lab_f(x);
    let fy = lab_f(y);
    let fz = lab_f(z);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

fn apply_nearcolor(style: HighlightStyle, nearcolor: bool) -> HighlightStyle {
    if !nearcolor {
        return style;
    }
    let map_color = |c: Color| match c {
        Color::Rgb(r, g, b) => Color::Palette256(rgb_to_nearcolor_256(r, g, b)),
        other => other,
    };
    HighlightStyle {
        fg: style.fg.map(map_color),
        bg: style.bg.map(map_color),
        ..style
    }
}

/// Parses predisplay-targeted `P<start> <end> <style>` spans from Zsh `$region_highlight`.
#[must_use]
pub(crate) fn parse_predisplay_highlight(specs: &[SmallBytes]) -> Vec<HighlightSpan> {
    parse_highlight_spans(specs, true)
}

/// Parses either buffer spans (`predisplay = false`) or `P<start>` predisplay spans.
pub(crate) fn parse_highlight_spans(specs: &[SmallBytes], predisplay: bool) -> Vec<HighlightSpan> {
    let mut spans = Vec::with_capacity(specs.len());
    for raw in specs {
        let Ok(spec) = raw.as_str() else {
            continue;
        };
        let mut parts = spec.split_whitespace();
        let Some(start_tok) = parts.next() else {
            continue;
        };
        let start_str = if predisplay {
            let Some(rest) = start_tok.strip_prefix('P') else {
                continue;
            };
            rest
        } else {
            if start_tok.starts_with('P') {
                continue;
            }
            start_tok
        };
        let Some(end_tok) = parts.next() else {
            continue;
        };
        let Some(style_tok) = parts.next() else {
            continue;
        };
        let (Ok(start), Ok(end)) = (start_str.parse::<usize>(), end_tok.parse::<usize>()) else {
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

/// Renders `text` with either incremental Zsh `zle_highlight` codes or compact default SGR.
pub(crate) fn emit_styled_text(
    text: &str,
    spans: &[HighlightSpan],
    cfg: &ZleHighlightConfig,
    nearcolor: bool,
    out: &mut Vec<u8>,
) {
    if spans.is_empty() {
        emit_with_crlf(text.as_bytes(), out);
        return;
    }
    if cfg.has_custom_codes() {
        emit_highlighted_incremental(text, spans, cfg, nearcolor, out);
    } else {
        emit_highlighted_compact(text, spans, nearcolor, out);
    }
}

fn emit_highlighted_compact(
    buffer: &str,
    spans: &[HighlightSpan],
    nearcolor: bool,
    out: &mut Vec<u8>,
) {
    let chars: Vec<char> = buffer.chars().collect();
    let mut styles = vec![HighlightStyle::default(); chars.len()];
    for span in spans {
        let start = span.start.min(chars.len());
        let end = span.end.min(chars.len());
        let style = apply_nearcolor(span.style, nearcolor);
        for slot in &mut styles[start..end] {
            slot.merge(style);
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

fn emit_highlighted_incremental(
    text: &str,
    raw_spans: &[HighlightSpan],
    cfg: &ZleHighlightConfig,
    nearcolor: bool,
    out: &mut Vec<u8>,
) {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let spans: Vec<HighlightSpan> = raw_spans
        .iter()
        .copied()
        .filter_map(|sp| {
            let start = sp.start.min(len);
            let end = sp.end.min(len);
            (start < end).then_some(HighlightSpan {
                start,
                end,
                style: apply_nearcolor(sp.style, nearcolor),
            })
        })
        .collect();

    let mut styles = vec![HighlightStyle::default(); len];
    for sp in &spans {
        for slot in &mut styles[sp.start..sp.end] {
            slot.merge(sp.style);
        }
    }

    let mut cur = HighlightStyle::default();
    let mut enc = [0u8; 4];
    for i in 0..=len {
        let next = if i < len {
            styles[i]
        } else {
            HighlightStyle::default()
        };
        let mut ended_fg = false;
        let mut ended_bg = false;
        for sp in &spans {
            if sp.end == i {
                ended_fg |= sp.style.fg.is_some();
                ended_bg |= sp.style.bg.is_some();
            }
        }

        // Phase 1: emit off sequences for attributes ending at index `i`.
        if (cur.bold && !next.bold) || (cur.dim && !next.dim) {
            out.extend_from_slice(b"\x1b[22m");
            cur.bold = false;
            cur.dim = false;
        }
        if cur.italic && !next.italic {
            out.extend_from_slice(b"\x1b[23m");
            cur.italic = false;
        }
        if cur.underline && !next.underline {
            out.extend_from_slice(b"\x1b[24m");
            cur.underline = false;
        }
        if cur.standout && !next.standout {
            out.extend_from_slice(b"\x1b[27m");
            cur.standout = false;
        }
        if cur.fg.is_some() && (next.fg.is_none() || (ended_fg && cur.fg != next.fg)) {
            cfg.write_color_reset(true, out);
            cur.fg = None;
        }
        if cur.bg.is_some() && (next.bg.is_none() || (ended_bg && cur.bg != next.bg)) {
            cfg.write_color_reset(false, out);
            cur.bg = None;
        }

        // Phase 2: emit on sequences for attributes active at index `i` that are not yet set.
        if next.bold && !cur.bold {
            out.extend_from_slice(b"\x1b[1m");
        }
        if next.dim && !cur.dim {
            out.extend_from_slice(b"\x1b[2m");
        }
        if next.italic && !cur.italic {
            out.extend_from_slice(b"\x1b[3m");
        }
        if next.underline && !cur.underline {
            out.extend_from_slice(b"\x1b[4m");
        }
        if next.standout && !cur.standout {
            out.extend_from_slice(b"\x1b[7m");
        }
        if let Some(fg) = next.fg
            && cur.fg != Some(fg)
        {
            cfg.write_color(fg, true, out);
        }
        if let Some(bg) = next.bg
            && cur.bg != Some(bg)
        {
            cfg.write_color(bg, false, out);
        }
        cur = next;

        if i < len {
            let ch = chars[i];
            if ch == '\n' {
                out.extend_from_slice(b"\r\n");
            } else {
                out.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
            }
        }
    }
}

pub(crate) fn write_color_sgr(sgr: &mut String, first: &mut bool, color: Color, is_fg: bool) {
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

struct ByteBuf<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for ByteBuf<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ZleHighlightConfig, emit_styled_text, parse_highlight_spans, parse_predisplay_highlight,
        rgb_to_nearcolor_256,
    };
    use osh_core::SmallBytes;

    fn test_cfg() -> ZleHighlightConfig {
        ZleHighlightConfig::parse(&[
            SmallBytes::from(r#"fg_start_code:"CDE|3""#),
            SmallBytes::from(r#"fg_end_code:"|""#),
            SmallBytes::from(r#"bg_start_code:"BCDE|4""#),
            SmallBytes::from(r#"bg_end_code:"|""#),
        ])
    }

    #[test]
    fn nearcolor_matches_zsh_x04_vectors() {
        assert_eq!(rgb_to_nearcolor_256(0x04, 0x08, 0x10), 232);
        assert_eq!(rgb_to_nearcolor_256(0x00, 0xcc, 0x00), 40);
        assert_eq!(rgb_to_nearcolor_256(0xcc, 0x00, 0x00), 160);
    }

    #[test]
    fn custom_codes_emit_zsh_incremental_transitions() {
        let cfg = test_cfg();

        // Overlapping fg=green (0..4) + fg=red (1..2).
        let spans = parse_highlight_spans(
            &[
                SmallBytes::from("0 4 fg=green"),
                SmallBytes::from("1 2 fg=red"),
            ],
            false,
        );
        let mut out = Vec::new();
        emit_styled_text("true", &spans, &cfg, false, &mut out);
        assert_eq!(
            String::from_utf8_lossy(&out),
            "CDE|32|tCDE|31|rCDE|39|CDE|32|ueCDE|39|"
        );

        // True-color overlapping spans without nearcolor.
        let tc_spans = parse_highlight_spans(
            &[
                SmallBytes::from("0 4 fg=#00cc00"),
                SmallBytes::from("1 2 fg=#cc0000"),
            ],
            false,
        );
        let mut tc_out = Vec::new();
        emit_styled_text("true", &tc_spans, &cfg, false, &mut tc_out);
        assert_eq!(
            String::from_utf8_lossy(&tc_out),
            "\x1b[38;2;0;204;0mt\x1b[38;2;204;0;0mrCDE|39|\x1b[38;2;0;204;0mueCDE|39|"
        );

        // True-color overlapping spans with nearcolor.
        let mut nc_out = Vec::new();
        emit_styled_text("true", &tc_spans, &cfg, true, &mut nc_out);
        assert_eq!(
            String::from_utf8_lossy(&nc_out),
            "CDE|340|tCDE|3160|rCDE|39|CDE|340|ueCDE|39|"
        );
    }

    #[test]
    fn predisplay_span_parsing_selects_only_p_prefixed_entries() {
        let spans = parse_predisplay_highlight(&[
            SmallBytes::from("0 4 fg=blue"),
            SmallBytes::from("P0 4 fg=green"),
        ]);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start, 0);
        assert_eq!(spans[0].end, 4);
    }
}
