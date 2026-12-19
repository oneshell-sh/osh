//! Brace alternation, integer/character sequence, dynamic sequence, and BRACE_CCL expansion.

use osh_core::SmallBytes;
use osh_hir::{BraceExpr, HirUnit};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::param::slice_ops::locale_is_utf8;
use crate::expand::{Segment, WordFragment, combine_fragments, expand_part, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Cap on the words of one brace expansion, far above what scripts use, so that a mistyped bound
/// reports an error instead of using up the memory.
const MAX_BRACE_EXPANSION_ITEMS: usize = 1 << 24;

pub(crate) fn expand_brace<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    brace: &BraceExpr,
) -> Result<WordFragment, VmError> {
    if ctx.state.syntax.ignore_braces {
        let mut lit = Vec::new();
        lit.push(b'{');
        match brace {
            BraceExpr::Alternation(words) => {
                for (i, &wid) in words.iter().enumerate() {
                    if i > 0 {
                        lit.push(b',');
                    }
                    let s = expand_word_scalar(ctx, unit, wid)?;
                    lit.extend_from_slice(s.as_bytes());
                }
            }
            BraceExpr::IntSeq {
                start,
                end,
                step,
                pad_width,
            } => {
                let w = *pad_width as usize;
                if w > 0 {
                    lit.extend_from_slice(format!("{start:0w$}..{end:0w$}").as_bytes());
                } else {
                    lit.extend_from_slice(format!("{start}..{end}").as_bytes());
                }
                if let Some(st) = step {
                    lit.extend_from_slice(format!("..{st}").as_bytes());
                }
            }
            BraceExpr::CharSeq { start, end, step } => {
                lit.extend_from_slice(format!("{start}..{end}").as_bytes());
                if let Some(st) = step {
                    lit.extend_from_slice(format!("..{st}").as_bytes());
                }
            }
            BraceExpr::Ccl(wid) => {
                let s = expand_word_scalar(ctx, unit, *wid)?;
                lit.extend_from_slice(s.as_bytes());
            }
        }
        lit.push(b'}');
        return Ok(WordFragment::Single(vec![Segment {
            bytes: SmallBytes::from(lit),
            quoted: false,
            split_eligible: false,
            glob_eligible: false,
        }]));
    }
    let reverse_neg = ctx.state.policy.dialect != osh_core::DialectId::Bash;
    let mut items: Vec<Vec<Segment>> = Vec::new();
    match brace {
        BraceExpr::Alternation(words) => {
            for &word_id in words {
                let word = unit
                    .word(word_id)
                    .ok_or_else(|| VmError::Runtime(format!("invalid brace word {word_id}")))?
                    .0
                    .clone();
                let mut quals = Vec::new();
                let mut sub_frags = Vec::with_capacity(word.parts.len());
                for p in &word.parts {
                    sub_frags.push(expand_part(ctx, unit, p, false, &mut quals)?);
                }
                let combined = combine_fragments(sub_frags);
                if combined.is_empty() {
                    items.push(Vec::new());
                } else {
                    items.extend(combined);
                }
            }
        }
        BraceExpr::IntSeq {
            start,
            end,
            step,
            pad_width,
        } => {
            expand_int_seq(*start, *end, *step, *pad_width, reverse_neg, &mut items)?;
        }
        BraceExpr::CharSeq { start, end, step } => {
            expand_char_seq(*start, *end, *step, reverse_neg, &mut items)?;
        }
        BraceExpr::Ccl(word_id) => {
            let expanded = expand_word_scalar(ctx, unit, *word_id)?;
            if let Some(seq) = try_parse_dynamic_brace_seq(expanded.as_bytes()) {
                match seq {
                    BraceExpr::IntSeq {
                        start,
                        end,
                        step,
                        pad_width,
                    } => expand_int_seq(start, end, step, pad_width, reverse_neg, &mut items)?,
                    BraceExpr::CharSeq { start, end, step } => {
                        expand_char_seq(start, end, step, reverse_neg, &mut items)?;
                    }
                    _ => {}
                }
                return Ok(WordFragment::Cartesian {
                    items,
                    empty_annihilates: false,
                });
            }
            if !ctx.state.hot_opt(osh_state::HotOptions::MULTIBYTE)
                && let Some((b0, b1, step)) = try_parse_byte_brace_seq(expanded.as_bytes())
            {
                let utf8_loc = env_locale_is_utf8(ctx);
                expand_byte_seq(b0, b1, step, utf8_loc, &mut items)?;
                return Ok(WordFragment::Cartesian {
                    items,
                    empty_annihilates: false,
                });
            }
            if !ctx.state.hot_opt(osh_state::HotOptions::BRACE_CCL) {
                let mut lit = Vec::with_capacity(expanded.len() + 2);
                lit.push(b'{');
                lit.extend_from_slice(expanded.as_bytes());
                lit.push(b'}');
                return Ok(WordFragment::Single(vec![Segment {
                    bytes: SmallBytes::from(lit),
                    quoted: false,
                    split_eligible: false,
                    glob_eligible: false,
                }]));
            }
            let bytes = expanded.as_bytes();
            let mut chars = [false; 256];
            let mut i = 0usize;
            while i < bytes.len() {
                if i + 2 < bytes.len() && bytes[i + 1] == b'-' {
                    let lo = bytes[i].min(bytes[i + 2]);
                    let hi = bytes[i].max(bytes[i + 2]);
                    for b in lo..=hi {
                        chars[usize::from(b)] = true;
                    }
                    i += 3;
                } else {
                    chars[usize::from(bytes[i])] = true;
                    i += 1;
                }
            }
            for (b, present) in chars.iter().enumerate() {
                if *present {
                    items.push(vec![Segment {
                        bytes: SmallBytes::from_slice(&[b as u8]),
                        quoted: true,
                        split_eligible: false,
                        glob_eligible: false,
                    }]);
                }
            }
        }
    }
    Ok(WordFragment::Cartesian {
        items,
        empty_annihilates: false,
    })
}

pub(super) fn expand_int_seq(
    start: i64,
    end: i64,
    step: Option<i64>,
    pad_width: u8,
    reverse_neg: bool,
    items: &mut Vec<Vec<Segment>>,
) -> Result<(), VmError> {
    let raw_step = step.unwrap_or(if start <= end { 1 } else { -1 });
    if raw_step == 0 {
        return Err(VmError::Runtime(
            "brace sequence step cannot be 0".to_owned(),
        ));
    }
    let dir_step = if start <= end {
        raw_step.abs()
    } else {
        -raw_step.abs()
    };
    let reverse_order = reverse_neg && step.is_some_and(|s| s < 0);
    let mut cur = start;
    let width = usize::from(pad_width);
    while (dir_step > 0 && cur <= end) || (dir_step < 0 && cur >= end) {
        if items.len() >= MAX_BRACE_EXPANSION_ITEMS {
            return Err(VmError::Runtime(
                "brace expansion limit exceeded".to_owned(),
            ));
        }
        let formatted = if width > 0 {
            format!("{cur:0width$}")
        } else {
            cur.to_string()
        };
        items.push(vec![Segment {
            bytes: SmallBytes::from(formatted),
            quoted: false,
            split_eligible: false,
            glob_eligible: false,
        }]);
        let Some(next) = cur.checked_add(dir_step) else {
            break;
        };
        cur = next;
    }
    if reverse_order {
        items.reverse();
    }
    Ok(())
}

pub(super) fn expand_char_seq(
    start: char,
    end: char,
    step: Option<i64>,
    reverse_neg: bool,
    items: &mut Vec<Vec<Segment>>,
) -> Result<(), VmError> {
    let s = i64::from(u32::from(start));
    let e = i64::from(u32::from(end));
    let raw_step = step.unwrap_or(if s <= e { 1 } else { -1 });
    if raw_step == 0 {
        return Err(VmError::Runtime(
            "brace sequence step cannot be 0".to_owned(),
        ));
    }
    let dir_step = if s <= e {
        raw_step.abs()
    } else {
        -raw_step.abs()
    };
    let reverse_order = reverse_neg && step.is_some_and(|st| st < 0);
    let mut cur = s;
    while (dir_step > 0 && cur <= e) || (dir_step < 0 && cur >= e) {
        if items.len() >= MAX_BRACE_EXPANSION_ITEMS {
            return Err(VmError::Runtime(
                "brace expansion limit exceeded".to_owned(),
            ));
        }
        if let Some(ch) = u32::try_from(cur).ok().and_then(char::from_u32) {
            let bytes = if (cur as u32) < 0x20 || (cur as u32) == 0x7f {
                format_zsh_nicebyte(cur as u8, false)
            } else {
                let mut buf = [0u8; 4];
                SmallBytes::from_slice(ch.encode_utf8(&mut buf).as_bytes())
            };
            items.push(vec![Segment {
                bytes,
                quoted: true,
                split_eligible: false,
                glob_eligible: false,
            }]);
        }
        cur += dir_step;
    }
    if reverse_order {
        items.reverse();
    }
    Ok(())
}

pub(super) fn try_parse_dynamic_brace_seq(raw: &[u8]) -> Option<BraceExpr> {
    let text = std::str::from_utf8(raw).ok()?;
    let parts: Vec<&str> = text.split("..").collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let step = if parts.len() == 3 {
        Some(parts[2].parse::<i64>().ok()?)
    } else {
        None
    };
    if let (Ok(start), Ok(end)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) {
        let pad_width = if (parts[0].starts_with('0') && parts[0].len() > 1)
            || (parts[1].starts_with('0') && parts[1].len() > 1)
        {
            parts[0].len().max(parts[1].len()).min(255) as u8
        } else {
            0
        };
        return Some(BraceExpr::IntSeq {
            start,
            end,
            step,
            pad_width,
        });
    }
    let mut c0 = parts[0].chars();
    let mut c1 = parts[1].chars();
    if let (Some(a), None, Some(b), None) = (c0.next(), c0.next(), c1.next(), c1.next())
        && a.is_ascii()
        && b.is_ascii()
    {
        return Some(BraceExpr::CharSeq {
            start: a,
            end: b,
            step,
        });
    }
    None
}

fn try_parse_byte_brace_seq(raw: &[u8]) -> Option<(u8, u8, Option<i64>)> {
    if raw.len() == 4 && &raw[1..3] == b".." {
        return Some((raw[0], raw[3], None));
    }
    if raw.len() >= 7 && &raw[1..3] == b".." && &raw[4..6] == b".." {
        let step = std::str::from_utf8(&raw[6..]).ok()?.parse::<i64>().ok()?;
        return Some((raw[0], raw[3], Some(step)));
    }
    None
}

fn expand_byte_seq(
    start: u8,
    end: u8,
    step: Option<i64>,
    utf8_loc: bool,
    items: &mut Vec<Vec<Segment>>,
) -> Result<(), VmError> {
    let s = i64::from(start);
    let e = i64::from(end);
    let raw_step = step.unwrap_or(if s <= e { 1 } else { -1 });
    if raw_step == 0 {
        return Err(VmError::Runtime(
            "brace sequence step cannot be 0".to_owned(),
        ));
    }
    let dir_step = if s <= e {
        raw_step.abs()
    } else {
        -raw_step.abs()
    };
    let reverse_order = step.is_some_and(|st| st < 0);
    let mut cur = s;
    while (dir_step > 0 && cur <= e) || (dir_step < 0 && cur >= e) {
        if items.len() >= MAX_BRACE_EXPANSION_ITEMS {
            return Err(VmError::Runtime(
                "brace expansion limit exceeded".to_owned(),
            ));
        }
        items.push(vec![Segment {
            bytes: format_zsh_nicebyte(cur as u8, utf8_loc),
            quoted: true,
            split_eligible: false,
            glob_eligible: false,
        }]);
        cur += dir_step;
    }
    if reverse_order {
        items.reverse();
    }
    Ok(())
}

fn format_zsh_nicebyte(b: u8, utf8_loc: bool) -> SmallBytes {
    match b {
        b'\t' => SmallBytes::from_slice(b"\\t"),
        b'\n' => SmallBytes::from_slice(b"\\n"),
        0x00..=0x1f => SmallBytes::from_slice(&[b'^', b + 0x40]),
        0x20..=0x7e => SmallBytes::from_slice(&[b]),
        0x7f => SmallBytes::from_slice(b"^?"),
        0x80..=0x9f => SmallBytes::from_slice(&[b'\\', b'M', b'-', b'^', (b & 0x7f) + 0x40]),
        0xa0..=0xff if utf8_loc => {
            let mut buf = [0u8; 4];
            SmallBytes::from_slice(char::from(b).encode_utf8(&mut buf).as_bytes())
        }
        0xa0..=0xfe => SmallBytes::from_slice(&[b'\\', b'M', b'-', b & 0x7f]),
        0xff => SmallBytes::from_slice(b"\\M-^?"),
    }
}

fn env_locale_is_utf8<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &ExecCtx<'_, W, B>) -> bool {
    for name in [b"LC_ALL".as_slice(), b"LC_CTYPE", b"LANG"] {
        if let Some(sym) = ctx.state.interner.lookup(name)
            && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
            && let Some(ref val) = slot.value
        {
            let s = val.to_scalar_bytes(b' ');
            if !s.is_empty() {
                return locale_is_utf8(s.as_bytes());
            }
        }
    }
    true
}
