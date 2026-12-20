//! Scalar pattern subscript matching (`$str[(i)pat]`, `[(I)pat]`, `[(r)pat]`, `[(R)pat]`),
//! pattern-bounded range slices (`$str[(r)p1,(R)p2]`), and index/slice helpers.

use osh_core::{ArrayBase, DialectId, SmallBytes};
use osh_hir::{HirUnit, Subscript, WordId, WordPart, ZshGlobQualifier};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::locale::utf8_char_boundaries;
use crate::expand::param::slice_ops::StrIndexing;
use crate::expand::subscript::{ParsedSubFlags, SubFlagMode};
use crate::expand::zsh_flags::ParamVal;
use crate::expand::{append_fragment_pattern, append_fragment_scalar, expand_part};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use osh_pattern::escape_pattern_bytes;

/// Normalizes index `0` to `1` when `KSH_ZERO_SUBSCRIPT` is active under 1-based indexing.
#[inline]
pub(crate) const fn normalize_ksh_zero_idx(idx: i64, base: ArrayBase, ksh_zero: bool) -> i64 {
    if ksh_zero && matches!(base, ArrayBase::OneBased) && idx == 0 {
        1
    } else {
        idx
    }
}

/// Finds `(start_char_idx, end_char_idx)` (0-based character indices, end exclusive) for a
/// scalar pattern subscript, honoring `b:N:` begin offset, `n:N:` match count, and UTF-8 indexing.
#[expect(
    clippy::too_many_arguments,
    reason = "scalar pattern lookup threads direction, exactness, pattern/scalar slices, options, begin, count, base, and indexing"
)]
pub(super) fn find_scalar_pattern_span(
    bytes: &[u8],
    forward: bool,
    exact: bool,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    begin: Option<i64>,
    count: usize,
    base: ArrayBase,
    indexing: StrIndexing,
) -> Option<(usize, usize)> {
    let bounds: Vec<usize> = if indexing.is_utf8() {
        utf8_char_boundaries(bytes)
    } else {
        (0..=bytes.len()).collect()
    };
    let char_len = bounds.len() - 1;
    let target = count.max(1);

    if exact {
        if scalar_rest.is_empty() {
            return None;
        }
        let mut seen = 0usize;
        if forward {
            let start_min = resolve_begin_forward(begin, char_len, base)?;
            for s in start_min..char_len {
                let sb = bounds[s];
                if bytes[sb..].starts_with(scalar_rest) {
                    let eb = sb + scalar_rest.len();
                    if let Ok(e) = bounds.binary_search(&eb) {
                        seen += 1;
                        if seen == target {
                            return Some((s, e));
                        }
                    }
                }
            }
            return None;
        }
        let max_start = resolve_begin_reverse(begin, char_len, base)?;
        for s in (0..=max_start.min(char_len.saturating_sub(1))).rev() {
            let sb = bounds[s];
            if bytes[sb..].starts_with(scalar_rest) {
                let eb = sb + scalar_rest.len();
                if let Ok(e) = bounds.binary_search(&eb) {
                    seen += 1;
                    if seen == target {
                        return Some((s, e));
                    }
                }
            }
        }
        return None;
    }

    if is_bad_pattern(pat_rest) {
        return None;
    }
    let compiled = compile_pattern_bytes(pat_rest, opts).with_multibyte(indexing.is_utf8());
    let mut seen = 0usize;
    if forward {
        let start_min = resolve_begin_forward(begin, char_len, base)?;
        for s in start_min..=char_len {
            let sb = bounds[s];
            if let Some(e) = (s..=char_len)
                .rev()
                .find(|&e| compiled.is_match(&bytes[sb..bounds[e]]))
            {
                seen += 1;
                if seen == target {
                    return Some((s, e));
                }
            }
        }
        None
    } else {
        let max_start = resolve_begin_reverse(begin, char_len, base)?;
        for s in (0..=max_start.min(char_len)).rev() {
            let sb = bounds[s];
            if let Some(e) = (s..=char_len)
                .rev()
                .find(|&e| compiled.is_match(&bytes[sb..bounds[e]]))
            {
                seen += 1;
                if seen == target {
                    return Some((s, e));
                }
            }
        }
        None
    }
}

/// Evaluates a single-pattern subscript `[(i)/(I)/(r)/(R)pat]` on a scalar string.
#[expect(
    clippy::too_many_arguments,
    reason = "scalar pattern subscript takes mode, exact flag, pattern/scalar slices, options, begin, count, base, indexing, and ksh_zero"
)]
pub(super) fn apply_scalar_pattern_sub(
    s: &SmallBytes,
    mode: SubFlagMode,
    exact: bool,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    begin: Option<i64>,
    count: usize,
    base: ArrayBase,
    indexing: StrIndexing,
    ksh_zero: bool,
) -> ParamVal {
    let bytes = s.as_bytes();
    let bounds: Vec<usize> = if indexing.is_utf8() {
        utf8_char_boundaries(bytes)
    } else {
        (0..=bytes.len()).collect()
    };
    let char_len = bounds.len() - 1;
    let offset = usize::from(base == ArrayBase::OneBased);
    let forward = matches!(
        mode,
        SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat
    );
    let span = find_scalar_pattern_span(
        bytes,
        forward,
        exact,
        pat_rest,
        scalar_rest,
        opts,
        begin,
        count,
        base,
        indexing,
    );

    match mode {
        SubFlagMode::FirstKey => {
            let idx = span.map_or(char_len + offset, |(pos, _)| pos + offset);
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::AllKey => {
            let idx: isize = span.map_or(
                if base == ArrayBase::OneBased { 0 } else { -1 },
                |(pos, _)| (pos + offset) as isize,
            );
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat | SubFlagMode::AllKeyPat => match span {
            Some((pos, _)) if pos < char_len => {
                ParamVal::Scalar(s.slice(bounds[pos]..bounds[pos + 1]))
            }
            _ => ParamVal::Scalar(SmallBytes::empty()),
        },
        SubFlagMode::AllVal => match span {
            Some((pos, _)) if pos < char_len => {
                ParamVal::Scalar(s.slice(bounds[pos]..bounds[pos + 1]))
            }
            _ if ksh_zero && base == ArrayBase::OneBased && char_len > 0 => {
                ParamVal::Scalar(s.slice(bounds[0]..bounds[1]))
            }
            _ => ParamVal::Scalar(SmallBytes::empty()),
        },
    }
}

/// Resolves the 0-based inclusive start index for forward `(b:N:)` search.
/// Returns `None` if the start index is beyond the end of the slice.
pub(super) fn resolve_begin_forward(
    begin: Option<i64>,
    len: usize,
    base: ArrayBase,
) -> Option<usize> {
    let Some(b) = begin else {
        return Some(0);
    };
    let pos = if b < 0 {
        let dist = b.unsigned_abs() as usize;
        len.saturating_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => b as usize,
            ArrayBase::OneBased => (b.saturating_sub(1)) as usize,
        }
    };
    (pos < len).then_some(pos)
}

/// Resolves the 0-based inclusive upper-bound index for reverse `(b:N:)` search.
/// Returns `None` if the bound is before index 0.
pub(super) fn resolve_begin_reverse(
    begin: Option<i64>,
    len: usize,
    base: ArrayBase,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let Some(b) = begin else {
        return Some(len - 1);
    };
    if b < 0 {
        let dist = b.unsigned_abs() as usize;
        len.checked_sub(dist)
    } else {
        let pos = match base {
            ArrayBase::ZeroBased => b as usize,
            ArrayBase::OneBased => {
                if b == 0 {
                    return None;
                }
                (b - 1) as usize
            }
        };
        Some(pos.min(len - 1))
    }
}

/// Returns `true` when `pat` contains an unclosed `[` bracket expression (bad pattern in Zsh).
pub(super) fn is_bad_pattern(pat: &[u8]) -> bool {
    let mut i = 0usize;
    while i < pat.len() {
        if pat[i] == b'\\' {
            i += 2;
            continue;
        }
        if pat[i] == b'[' {
            let mut j = i + 1;
            if j < pat.len() && matches!(pat[j], b'^' | b'!') {
                j += 1;
            }
            if j < pat.len() && pat[j] == b']' {
                j += 1;
            }
            let mut closed = false;
            while j < pat.len() {
                if pat[j] == b'[' && pat.get(j + 1) == Some(&b':') {
                    if let Some(rel) = pat[j + 2..].windows(2).position(|w| w == b":]") {
                        j += 2 + rel + 2;
                        continue;
                    }
                    return true;
                }
                if pat[j] == b']' {
                    closed = true;
                    i = j + 1;
                    break;
                }
                j += 1;
            }
            if !closed {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

pub(super) fn append_subscript_pattern_part<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    part: &WordPart,
    out: &mut Vec<u8>,
    quals: &mut Vec<ZshGlobQualifier>,
) -> Result<(), VmError> {
    match part {
        WordPart::Param(_) | WordPart::CmdSubst { .. } | WordPart::Arith(_) => {
            let frag = expand_part(ctx, unit, part, false, quals)?;
            append_fragment_scalar(&frag, b" ", out);
        }
        WordPart::Literal {
            bytes,
            quoted: true,
        } => {
            escape_pattern_bytes(bytes.as_bytes(), out);
        }
        WordPart::DoubleQuoted(_) => {
            let frag = expand_part(ctx, unit, part, false, quals)?;
            let mut raw = Vec::new();
            append_fragment_scalar(&frag, b" ", &mut raw);
            escape_pattern_bytes(&raw, out);
        }
        other => {
            let frag = expand_part(ctx, unit, other, false, quals)?;
            append_fragment_pattern(&frag, out);
        }
    }
    Ok(())
}

pub(crate) fn index_param_val(
    val: ParamVal,
    idx: i64,
    base: ArrayBase,
    indexing: StrIndexing,
) -> ParamVal {
    match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(s) => {
            // Past the ends of a string there is no text; only `[0]` selects nothing at all.
            let outside = if base == ArrayBase::OneBased && idx == 0 {
                ParamVal::Unset
            } else {
                ParamVal::Scalar(SmallBytes::empty())
            };
            if indexing.is_utf8()
                && let Ok(text) = s.as_str()
            {
                let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                let Some(pos) = resolve_pos(idx, offsets.len(), base) else {
                    return outside;
                };
                let b_start = offsets[pos];
                let b_end = offsets.get(pos + 1).copied().unwrap_or(text.len());
                return ParamVal::Scalar(s.slice(b_start..b_end));
            }
            resolve_pos(idx, s.len(), base)
                .and_then(|pos| s.try_slice(pos..pos + 1))
                .map_or(outside, ParamVal::Scalar)
        }
        ParamVal::Array(v) => resolve_pos(idx, v.len(), base)
            .and_then(|pos| v.get(pos).cloned())
            .map_or(ParamVal::Unset, ParamVal::Scalar),
        ParamVal::Assoc(pairs) => {
            let key = SmallBytes::from(idx.to_string());
            pairs
                .into_iter()
                .find(|(k, _)| *k == key)
                .map_or(ParamVal::Unset, |(_, v)| ParamVal::Scalar(v))
        }
    }
}

pub(crate) fn resolve_pos(idx: i64, len: usize, base: ArrayBase) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).ok()?;
        len.checked_sub(dist)
    } else {
        let pos = match base {
            ArrayBase::ZeroBased => usize::try_from(idx).ok()?,
            ArrayBase::OneBased => {
                if idx == 0 {
                    return None;
                }
                usize::try_from(idx - 1).ok()?
            }
        };
        (pos < len).then_some(pos)
    }
}

pub(crate) fn slice_param_val(
    val: ParamVal,
    start: i64,
    end: Option<i64>,
    base: ArrayBase,
    indexing: StrIndexing,
) -> ParamVal {
    match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(s) => {
            if indexing.is_utf8()
                && let Ok(text) = s.as_str()
            {
                let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                let len = offsets.len();
                if len == 0 {
                    return ParamVal::Scalar(SmallBytes::empty());
                }
                let sp = resolve_slice_start(start, len, base);
                let ep = match end {
                    Some(e) => resolve_slice_end_inclusive(e, len, base),
                    None => len,
                };
                if sp < ep && ep <= len {
                    let b_start = offsets[sp];
                    let b_end = if ep >= len { text.len() } else { offsets[ep] };
                    return ParamVal::Scalar(s.slice(b_start..b_end));
                }
                return ParamVal::Scalar(SmallBytes::empty());
            }
            let len = s.len();
            if len == 0 {
                return ParamVal::Scalar(SmallBytes::empty());
            }
            let sp = resolve_slice_start(start, len, base);
            let ep = match end {
                Some(e) => resolve_slice_end_inclusive(e, len, base),
                None => len,
            };
            if sp < ep && ep <= len {
                ParamVal::Scalar(s.slice(sp..ep))
            } else {
                ParamVal::Scalar(SmallBytes::empty())
            }
        }
        ParamVal::Array(v) => {
            let len = v.len();
            if len == 0 {
                return ParamVal::Array(Vec::new());
            }
            let sp = resolve_slice_start(start, len, base);
            let ep = match end {
                Some(e) => resolve_slice_end_inclusive(e, len, base),
                None => len,
            };
            if sp < ep && ep <= len {
                ParamVal::Array(v[sp..ep].to_vec())
            } else {
                ParamVal::Array(Vec::new())
            }
        }
        ParamVal::Assoc(_) => ParamVal::Array(Vec::new()),
    }
}

pub(super) fn resolve_slice_start(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len);
        len.saturating_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).unwrap_or(len).min(len),
            ArrayBase::OneBased => usize::try_from(idx.saturating_sub(1)).unwrap_or(0).min(len),
        }
    }
}

pub(super) fn resolve_slice_end_inclusive(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len + 1);
        len.saturating_add(1).saturating_sub(dist).min(len)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx.saturating_add(1))
                .unwrap_or(len)
                .min(len),
            ArrayBase::OneBased => usize::try_from(idx).unwrap_or(0).min(len),
        }
    }
}

pub(super) fn split_scalar_sub_words<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    input: &[u8],
    flags: &ParsedSubFlags,
) -> Vec<SmallBytes> {
    if let Some(raw_sep) = &flags.sep {
        let sep_sb = if flags.print_escapes {
            crate::expand::param::quote_ops::zsh_decode_escapes(
                raw_sep.as_bytes(),
                osh_hir::EscapeFlag::default(),
            )
        } else {
            raw_sep.clone()
        };
        let sep = sep_sb.as_bytes();
        if sep.is_empty() {
            return if input.is_empty() {
                Vec::new()
            } else {
                vec![SmallBytes::from_slice(input)]
            };
        }
        let mut out = Vec::new();
        let mut start = 0usize;
        while start <= input.len() {
            if let Some(rel) = input[start..].windows(sep.len()).position(|w| w == sep) {
                if rel > 0 {
                    out.push(SmallBytes::from_slice(&input[start..start + rel]));
                }
                start += rel + sep.len();
            } else {
                if start < input.len() {
                    out.push(SmallBytes::from_slice(&input[start..]));
                }
                break;
            }
        }
        return out;
    }
    let ifs = crate::expand::glob_ifs::read_ifs(ctx);
    let ifs_bytes = ifs.as_bytes();
    if ifs_bytes.is_empty() {
        return if input.is_empty() {
            Vec::new()
        } else {
            vec![SmallBytes::from_slice(input)]
        };
    }
    input
        .split(|b| ifs_bytes.contains(b))
        .filter(|piece| !piece.is_empty())
        .map(SmallBytes::from_slice)
        .collect()
}

/// Expands a leading unquoted `~` / `~/...` in a Bash associative-array subscript key.
pub(crate) fn maybe_expand_bash_tilde_key<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: Option<WordId>,
    raw_source: Option<&[u8]>,
    expanded: SmallBytes,
) -> SmallBytes {
    if ctx.state.policy.dialect != DialectId::Bash {
        return expanded;
    }
    let unquoted_tilde = if let Some(src) = raw_source {
        src.starts_with(b"~")
    } else if let Some(wid) = word_id {
        let written = unit.written_text(wid);
        if !written.is_empty() {
            written.starts_with(b"~")
        } else {
            unit.word(wid).is_some_and(|(w, _)| match w.parts.first() {
                Some(WordPart::Tilde(_)) => true,
                Some(WordPart::Literal {
                    bytes,
                    quoted: false,
                }) => bytes.as_bytes().starts_with(b"~"),
                _ => false,
            })
        }
    } else {
        false
    };
    if !unquoted_tilde {
        return expanded;
    }
    let raw = expanded.as_bytes();
    let prefix_end = raw.iter().position(|&b| b == b'/').unwrap_or(raw.len());
    if prefix_end == 1
        && let Some(home) = ctx
            .state
            .interner
            .lookup(b"HOME")
            .and_then(|sym| ctx.state.scopes.get(sym, ctx.state.policy.scope_mode))
            .and_then(|s| s.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' '))
    {
        let mut out = home.as_bytes().to_vec();
        out.extend_from_slice(&raw[1..]);
        return SmallBytes::from(out);
    }
    expanded
}

/// Returns `true` when `sub` is an unquoted subscript (e.g. `$unset`) rather than `""`/`''`.
pub(crate) fn is_unquoted_subscript(unit: &HirUnit, sub: &Subscript) -> bool {
    let check_word = |wid: WordId| -> bool {
        let written = unit.written_text(wid);
        if !written.is_empty() {
            return !written.contains(&b'"') && !written.contains(&b'\'');
        }
        unit.word(wid).is_some_and(|(w, _)| {
            w.parts.iter().all(|p| match p {
                WordPart::DoubleQuoted(_) => false,
                WordPart::Literal { quoted, .. } => !*quoted,
                _ => true,
            })
        })
    };
    match sub {
        Subscript::Key(w)
        | Subscript::IndexOrKey { key: w, .. }
        | Subscript::Slice {
            raw_key: Some(w), ..
        } => check_word(*w),
        Subscript::Index(a) => unit.arith_text(*a).is_some_and(|s| {
            !s.text.as_bytes().contains(&b'"') && !s.text.as_bytes().contains(&b'\'')
        }),
        _ => false,
    }
}
