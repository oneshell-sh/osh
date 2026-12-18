//! Callback-based pattern substitution (`${var/pat/rep}`) for Bash 5.2+ `patsub_replacement`.

use osh_core::SmallBytes;
use osh_hir::ReplaceMode;

use crate::compiled::{GlobProgram, Pattern};

use super::{find_subslice, rfind_subslice};

impl Pattern {
    /// Performs shell parameter substitution (`${var/pat/rep}`, `//`, `/#`, `/%`), invoking
    /// `emit(matched_slice, out)` for each match so callers can expand `&` (`patsub_replacement`).
    #[must_use]
    pub fn replace_with<F>(&self, text: &[u8], mode: ReplaceMode, mut emit: F) -> SmallBytes
    where
        F: FnMut(&[u8], &mut Vec<u8>),
    {
        if matches!(mode, ReplaceMode::Whole) {
            return if self.is_match(text) {
                let mut out = Vec::with_capacity(text.len());
                emit(text, &mut out);
                SmallBytes::from(out)
            } else {
                SmallBytes::from_slice(text)
            };
        }
        match self {
            Self::Literal(lit) => replace_literal_with(text, lit.as_bytes(), mode, &mut emit),
            Self::PrefixWildcard { suffix } => {
                let sfx = suffix.as_bytes();
                let span = if sfx.is_empty() {
                    Some((0, text.len()))
                } else {
                    match mode {
                        ReplaceMode::Suffix | ReplaceMode::Whole => {
                            text.ends_with(sfx).then_some((0, text.len()))
                        }
                        ReplaceMode::Prefix | ReplaceMode::First | ReplaceMode::All => {
                            rfind_subslice(text, sfx).map(|idx| (0, idx + sfx.len()))
                        }
                    }
                };
                splice_span_with(text, span, &mut emit)
            }
            Self::SuffixWildcard { prefix } => {
                let pfx = prefix.as_bytes();
                let span = if pfx.is_empty() {
                    Some((0, text.len()))
                } else {
                    match mode {
                        ReplaceMode::Prefix | ReplaceMode::Whole => {
                            text.starts_with(pfx).then_some((0, text.len()))
                        }
                        ReplaceMode::Suffix | ReplaceMode::First | ReplaceMode::All => {
                            find_subslice(text, pfx).map(|idx| (idx, text.len()))
                        }
                    }
                };
                splice_span_with(text, span, &mut emit)
            }
            Self::Contains(mid) => {
                let span = find_subslice(text, mid.as_bytes()).map(|_| (0, text.len()));
                splice_span_with(text, span, &mut emit)
            }
            Self::Glob(prog) => prog.replace_with(text, mode, &mut emit),
        }
    }
}

impl GlobProgram {
    pub(super) fn replace_with<F>(&self, text: &[u8], mode: ReplaceMode, emit: &mut F) -> SmallBytes
    where
        F: FnMut(&[u8], &mut Vec<u8>),
    {
        match mode {
            ReplaceMode::Whole => {
                splice_span_with(text, self.is_match(text).then_some((0, text.len())), emit)
            }
            ReplaceMode::Prefix => {
                splice_span_with(text, self.find_prefix_end(text, true).map(|e| (0, e)), emit)
            }
            ReplaceMode::Suffix => splice_span_with(
                text,
                self.find_suffix_start(text, true).map(|s| (s, text.len())),
                emit,
            ),
            ReplaceMode::First => {
                if text.len() < self.anchors.min_len {
                    return SmallBytes::from_slice(text);
                }
                let max_start = text.len() - self.anchors.min_len;
                let mut pos = 0usize;
                while let Some(cand) = self.next_candidate(text, pos, max_start) {
                    if self.valid_boundary(text, cand)
                        && let Some(end) = self.longest_match_at(text, cand)
                    {
                        return splice_span_with(text, Some((cand, end)), emit);
                    }
                    pos = cand + 1;
                }
                SmallBytes::from_slice(text)
            }
            ReplaceMode::All => {
                if text.is_empty() {
                    return splice_span_with(text, self.is_match(b"").then_some((0, 0)), emit);
                }
                if text.len() < self.anchors.min_len {
                    return SmallBytes::from_slice(text);
                }
                let max_start = text.len() - self.anchors.min_len.max(1);
                let mut out: Option<Vec<u8>> = None;
                let mut copied_until = 0usize;
                let mut pos = 0usize;
                while let Some(cand) = self.next_candidate(text, pos, max_start) {
                    if !self.valid_boundary(text, cand) {
                        pos = cand + 1;
                        continue;
                    }
                    if let Some(end) = self.longest_match_at(text, cand) {
                        let buf = out.get_or_insert_with(|| Vec::with_capacity(text.len()));
                        buf.extend_from_slice(&text[copied_until..cand]);
                        emit(&text[cand..end], buf);
                        if end > cand {
                            copied_until = end;
                            pos = end;
                        } else if cand < text.len() {
                            let step = self.char_step(&text[cand..]);
                            buf.extend_from_slice(&text[cand..cand + step]);
                            copied_until = cand + step;
                            pos = cand + step;
                        } else {
                            copied_until = cand;
                            break;
                        }
                    } else {
                        pos = cand + self.char_step(&text[cand..]);
                    }
                }
                match out {
                    Some(mut buf) => {
                        buf.extend_from_slice(&text[copied_until..]);
                        SmallBytes::from(buf)
                    }
                    None => SmallBytes::from_slice(text),
                }
            }
        }
    }
}

fn splice_span_with<F>(text: &[u8], span: Option<(usize, usize)>, emit: &mut F) -> SmallBytes
where
    F: FnMut(&[u8], &mut Vec<u8>),
{
    let Some((start, end)) = span else {
        return SmallBytes::from_slice(text);
    };
    let mut out = Vec::with_capacity(text.len());
    out.extend_from_slice(&text[..start]);
    emit(&text[start..end], &mut out);
    out.extend_from_slice(&text[end..]);
    SmallBytes::from(out)
}

fn replace_literal_with<F>(text: &[u8], lit: &[u8], mode: ReplaceMode, emit: &mut F) -> SmallBytes
where
    F: FnMut(&[u8], &mut Vec<u8>),
{
    match mode {
        ReplaceMode::Whole => {
            splice_span_with(text, (text == lit).then_some((0, text.len())), emit)
        }
        ReplaceMode::Prefix => {
            splice_span_with(text, text.starts_with(lit).then_some((0, lit.len())), emit)
        }
        ReplaceMode::Suffix => splice_span_with(
            text,
            text.ends_with(lit)
                .then_some((text.len() - lit.len(), text.len())),
            emit,
        ),
        ReplaceMode::First => splice_span_with(
            text,
            find_subslice(text, lit).map(|i| (i, i + lit.len())),
            emit,
        ),
        ReplaceMode::All => {
            if lit.is_empty() {
                return splice_span_with(text, Some((0, 0)), emit);
            }
            let Some(first) = find_subslice(text, lit) else {
                return SmallBytes::from_slice(text);
            };
            let mut out = Vec::with_capacity(text.len());
            out.extend_from_slice(&text[..first]);
            emit(&text[first..first + lit.len()], &mut out);
            let mut pos = first + lit.len();
            while let Some(rel) = find_subslice(&text[pos..], lit) {
                out.extend_from_slice(&text[pos..pos + rel]);
                emit(&text[pos + rel..pos + rel + lit.len()], &mut out);
                pos += rel + lit.len();
            }
            out.extend_from_slice(&text[pos..]);
            SmallBytes::from(out)
        }
    }
}
