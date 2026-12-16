//! Brace alternation, integer/character sequence, dynamic sequence, and BRACE_CCL expansion.

use osh_core::SmallBytes;
use osh_hir::{BraceExpr, HirUnit};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::{Segment, WordFragment, combine_fragments, expand_part, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Hard safety cap on generated brace sequence elements to prevent OOM DoS.
const MAX_BRACE_EXPANSION_ITEMS: usize = 65_536;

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
            expand_int_seq(*start, *end, *step, *pad_width, &mut items)?;
        }
        BraceExpr::CharSeq { start, end, step } => {
            expand_char_seq(*start, *end, *step, &mut items)?;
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
                    } => expand_int_seq(start, end, step, pad_width, &mut items)?,
                    BraceExpr::CharSeq { start, end, step } => {
                        expand_char_seq(start, end, step, &mut items)?;
                    }
                    _ => {}
                }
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

fn expand_int_seq(
    start: i64,
    end: i64,
    step: Option<i64>,
    pad_width: u8,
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
    let reverse_order = step.is_some_and(|s| s < 0);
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

fn expand_char_seq(
    start: char,
    end: char,
    step: Option<i64>,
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
    let reverse_order = step.is_some_and(|st| st < 0);
    let mut cur = s;
    while (dir_step > 0 && cur <= e) || (dir_step < 0 && cur >= e) {
        if items.len() >= MAX_BRACE_EXPANSION_ITEMS {
            return Err(VmError::Runtime(
                "brace expansion limit exceeded".to_owned(),
            ));
        }
        if let Some(ch) = u32::try_from(cur).ok().and_then(char::from_u32) {
            let mut buf = [0u8; 4];
            let encoded = ch.encode_utf8(&mut buf);
            items.push(vec![Segment {
                bytes: SmallBytes::from_slice(encoded.as_bytes()),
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

fn try_parse_dynamic_brace_seq(raw: &[u8]) -> Option<BraceExpr> {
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
        && a.is_ascii_alphabetic()
        && b.is_ascii_alphabetic()
    {
        return Some(BraceExpr::CharSeq {
            start: a,
            end: b,
            step,
        });
    }
    None
}
