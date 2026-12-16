//! Zsh subscript and slice assignment (`=`, `+=`) for arrays and scalars.

use osh_core::{ArrayBase, SmallBytes};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Applies `arr[key]=rhs`, `arr[key]=(rhs...)`, `arr[key]+=rhs`, or `arr[key]+=(rhs...)`.
#[expect(
    clippy::too_many_arguments,
    reason = "array slice assignment needs variable name, elements, subscript, RHS, and append flag"
)]
pub(super) fn apply_indexed_or_slice_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var_name: &str,
    elems: &mut Vec<SmallBytes>,
    key_bytes: &[u8],
    rhs_elems: &[SmallBytes],
    rhs_scalar: &SmallBytes,
    is_array_rhs: bool,
    append: bool,
) -> Result<(), VmError> {
    let base = ctx.state.policy.array_base;

    // `a[@]+=val` / `a[*]+=val` appends element(s) to the array.
    if matches!(key_bytes, b"@" | b"*") {
        if append {
            if is_array_rhs {
                elems.extend(rhs_elems.iter().cloned());
            } else {
                elems.push(rhs_scalar.clone());
            }
        } else if is_array_rhs {
            *elems = rhs_elems.to_vec();
        } else {
            *elems = vec![rhs_scalar.clone()];
        }
        return Ok(());
    }

    if let Some(comma) = find_top_level_comma(key_bytes) {
        let lhs_s = &key_bytes[..comma];
        let rhs_s = &key_bytes[comma + 1..];
        let start = resolve_array_sub_idx(ctx, elems, lhs_s, base)?;
        let end = if rhs_s.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            Some(resolve_array_sub_idx(ctx, elems, rhs_s, base)?)
        };
        let len = elems.len();

        if append {
            let end_idx = end.unwrap_or(if base == ArrayBase::OneBased {
                len as i64
            } else {
                (len as i64) - 1
            });
            if is_array_rhs {
                let insert_pos = resolve_after_pos(end_idx, len, base);
                if insert_pos > elems.len() {
                    elems.resize(insert_pos, SmallBytes::empty());
                }
                elems.splice(insert_pos..insert_pos, rhs_elems.iter().cloned());
            } else {
                // Scalar `a[i,j]+=val` appends to the last element in the slice.
                let target = resolve_elem_pos_clamped(end_idx, len, base);
                if let Some(pos) = target {
                    if pos >= elems.len() {
                        elems.resize(pos + 1, SmallBytes::empty());
                    }
                    let mut buf = elems[pos].as_bytes().to_vec();
                    buf.extend_from_slice(rhs_scalar.as_bytes());
                    elems[pos] = SmallBytes::from(buf);
                } else {
                    elems.push(rhs_scalar.clone());
                }
            }
            return Ok(());
        }

        // Non-append slice assignment `a[start,end]=(...)` (or scalar).
        let sp_unclamped = resolve_start_unclamped(start, len, base);
        if sp_unclamped > elems.len() {
            elems.resize(sp_unclamped, SmallBytes::empty());
        }
        let cur_len = elems.len();
        let ep = match end {
            Some(e) => resolve_slice_end(e, len, base).min(cur_len),
            None => cur_len,
        };
        let lo = sp_unclamped.min(cur_len);
        let hi = ep.max(lo).min(cur_len);
        let replacement: Vec<SmallBytes> = if is_array_rhs {
            rhs_elems.to_vec()
        } else {
            vec![rhs_scalar.clone()]
        };
        elems.splice(lo..hi, replacement);
        return Ok(());
    }

    let idx = resolve_array_sub_idx(ctx, elems, key_bytes, base)?;
    let len = elems.len();
    if !append
        && base == ArrayBase::OneBased
        && idx == 0
        && !ctx.state.hot_opt(osh_state::HotOptions::KSH_ZERO_SUBSCRIPT)
    {
        return Err(VmError::Runtime(format!(
            "{var_name}: assignment to invalid subscript range"
        )));
    }

    if append {
        if is_array_rhs {
            let insert_pos = resolve_after_pos(idx, len, base);
            if insert_pos > elems.len() {
                elems.resize(insert_pos, SmallBytes::empty());
            }
            elems.splice(insert_pos..insert_pos, rhs_elems.iter().cloned());
            return Ok(());
        }
        // Single-element scalar append `a[idx]+=val`.
        if idx < 0 && usize::try_from(idx.unsigned_abs()).unwrap_or(usize::MAX) > len {
            elems.insert(0, rhs_scalar.clone());
            return Ok(());
        }
        let pos = match base {
            ArrayBase::OneBased => {
                if idx < 0 {
                    len - (idx.unsigned_abs() as usize)
                } else if idx == 0 {
                    0
                } else {
                    (idx - 1) as usize
                }
            }
            ArrayBase::ZeroBased => {
                if idx < 0 {
                    len - (idx.unsigned_abs() as usize)
                } else {
                    idx as usize
                }
            }
        };
        if pos >= elems.len() {
            elems.resize(pos + 1, SmallBytes::empty());
        }
        let mut buf = elems[pos].as_bytes().to_vec();
        buf.extend_from_slice(rhs_scalar.as_bytes());
        elems[pos] = SmallBytes::from(buf);
        return Ok(());
    }

    // Non-append single-element assignment: negative index off start prepends without gaps.
    if idx < 0 && usize::try_from(idx.unsigned_abs()).unwrap_or(usize::MAX) > len {
        if is_array_rhs {
            elems.splice(0..0, rhs_elems.iter().cloned());
        } else {
            elems.insert(0, rhs_scalar.clone());
        }
        return Ok(());
    }

    let pos = match base {
        ArrayBase::OneBased => {
            if idx < 0 {
                len - (idx.unsigned_abs() as usize)
            } else if idx == 0 {
                0
            } else {
                (idx - 1) as usize
            }
        }
        ArrayBase::ZeroBased => {
            if idx < 0 {
                len - (idx.unsigned_abs() as usize)
            } else {
                idx as usize
            }
        }
    };

    if is_array_rhs {
        if pos < len {
            elems.splice(pos..pos + 1, rhs_elems.iter().cloned());
        } else {
            elems.resize(pos, SmallBytes::empty());
            elems.extend(rhs_elems.iter().cloned());
        }
    } else {
        if pos >= elems.len() {
            elems.resize(pos + 1, SmallBytes::empty());
        }
        elems[pos] = rhs_scalar.clone();
    }
    Ok(())
}

/// Applies `s[idx]=val`, `s[i,j]=val`, `s[idx]+=val`, or `s[i,j]+=val` on a scalar string.
pub(super) fn apply_scalar_subscript_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var_name: &str,
    scalar: &SmallBytes,
    key_bytes: &[u8],
    rhs: &SmallBytes,
    append: bool,
) -> Result<SmallBytes, VmError> {
    let base = ctx.state.policy.array_base;
    let raw = scalar.as_bytes();
    let len = raw.len();

    if let Some(comma) = find_top_level_comma(key_bytes) {
        let start = coerce_scalar_to_arith(ctx, &key_bytes[..comma], 0)?.to_int();
        let rhs_s = &key_bytes[comma + 1..];
        let end = if rhs_s.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            Some(coerce_scalar_to_arith(ctx, rhs_s, 0)?.to_int())
        };
        if append {
            let end_idx = end.unwrap_or(if base == ArrayBase::OneBased {
                len as i64
            } else {
                (len as i64) - 1
            });
            let pos = resolve_after_pos(end_idx, len, base).min(len);
            let mut out = Vec::with_capacity(len + rhs.len());
            out.extend_from_slice(&raw[..pos]);
            out.extend_from_slice(rhs.as_bytes());
            out.extend_from_slice(&raw[pos..]);
            return Ok(SmallBytes::from(out));
        }
        let lo = resolve_start_unclamped(start, len, base).min(len);
        let hi = match end {
            Some(e) => resolve_slice_end(e, len, base).min(len),
            None => len,
        };
        let hi = hi.max(lo);
        let mut out = Vec::with_capacity(len + rhs.len());
        out.extend_from_slice(&raw[..lo]);
        out.extend_from_slice(rhs.as_bytes());
        out.extend_from_slice(&raw[hi..]);
        return Ok(SmallBytes::from(out));
    }

    let idx = coerce_scalar_to_arith(ctx, key_bytes, 0)?.to_int();
    if append {
        let pos = resolve_after_pos(idx, len, base).min(len);
        let mut out = Vec::with_capacity(len + rhs.len());
        out.extend_from_slice(&raw[..pos]);
        out.extend_from_slice(rhs.as_bytes());
        out.extend_from_slice(&raw[pos..]);
        return Ok(SmallBytes::from(out));
    }

    // Non-append single char replacement.
    if base == ArrayBase::OneBased
        && idx == 0
        && !ctx.state.hot_opt(osh_state::HotOptions::KSH_ZERO_SUBSCRIPT)
    {
        return Err(VmError::Runtime(format!(
            "{var_name}: assignment to invalid subscript range"
        )));
    }
    if (idx < 0 && usize::try_from(idx.unsigned_abs()).unwrap_or(usize::MAX) > len)
        || (base == ArrayBase::OneBased && idx == 0)
    {
        let mut out = Vec::with_capacity(len + rhs.len());
        out.extend_from_slice(rhs.as_bytes());
        out.extend_from_slice(raw);
        return Ok(SmallBytes::from(out));
    }
    let pos = match base {
        ArrayBase::OneBased => {
            if idx < 0 {
                len - (idx.unsigned_abs() as usize)
            } else {
                (idx - 1) as usize
            }
        }
        ArrayBase::ZeroBased => {
            if idx < 0 {
                len - (idx.unsigned_abs() as usize)
            } else {
                idx as usize
            }
        }
    };
    let mut out = Vec::with_capacity(len + rhs.len());
    if pos >= len {
        out.extend_from_slice(raw);
        out.extend_from_slice(rhs.as_bytes());
    } else {
        out.extend_from_slice(&raw[..pos]);
        out.extend_from_slice(rhs.as_bytes());
        out.extend_from_slice(&raw[pos + 1..]);
    }
    Ok(SmallBytes::from(out))
}

fn resolve_start_unclamped(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len + 1);
        len.saturating_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).unwrap_or(0),
            ArrayBase::OneBased => usize::try_from(idx.saturating_sub(1)).unwrap_or(0),
        }
    }
}

fn resolve_slice_end(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len + 1);
        len.saturating_add(1).saturating_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).unwrap_or(0).saturating_add(1),
            ArrayBase::OneBased => usize::try_from(idx).unwrap_or(0),
        }
    }
}

/// Position immediately AFTER element `idx` (for Zsh `+=` insertion).
fn resolve_after_pos(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len + 1);
        len.saturating_add(1).saturating_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).unwrap_or(0).saturating_add(1),
            ArrayBase::OneBased => usize::try_from(idx).unwrap_or(0),
        }
    }
}

fn resolve_elem_pos_clamped(idx: i64, len: usize, base: ArrayBase) -> Option<usize> {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).ok()?;
        len.checked_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).ok(),
            ArrayBase::OneBased => {
                if idx <= 0 {
                    None
                } else {
                    usize::try_from(idx - 1).ok()
                }
            }
        }
    }
}

fn find_top_level_comma(bytes: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn resolve_array_sub_idx<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    elems: &[SmallBytes],
    raw: &[u8],
    base: ArrayBase,
) -> Result<i64, VmError> {
    let trimmed = raw
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(b"".as_slice(), |s| &raw[s..]);
    if trimmed.starts_with(b"(")
        && let Some(close) = trimmed[1..].iter().position(|&b| b == b')')
    {
        let flags = &trimmed[1..1 + close];
        let is_forward = flags.contains(&b'r') || flags.contains(&b'i');
        let is_reverse = flags.contains(&b'R') || flags.contains(&b'I');
        if is_forward || is_reverse {
            let exact = flags.contains(&b'e');
            let pat_bytes = &trimmed[2 + close..];
            let pat = (!exact).then(|| {
                osh_pattern::compile_pattern_bytes(
                    pat_bytes,
                    osh_pattern::PatternOpts {
                        extended_glob: ctx.state.syntax.extended_glob,
                        ksh_glob: ctx.state.syntax.ksh_glob,
                        nocase: ctx.state.policy.glob_nocase,
                    },
                )
            });
            let matches_elem = |e: &SmallBytes| -> bool {
                if let Some(ref compiled) = pat {
                    compiled.is_match(e.as_bytes())
                } else {
                    e.as_bytes() == pat_bytes
                }
            };
            let found = if is_reverse {
                elems.iter().rposition(matches_elem)
            } else {
                elems.iter().position(matches_elem)
            };
            return Ok(match found {
                Some(pos) => {
                    if base == ArrayBase::OneBased {
                        (pos + 1) as i64
                    } else {
                        pos as i64
                    }
                }
                None => {
                    if is_reverse {
                        if base == ArrayBase::OneBased { 0 } else { -1 }
                    } else if base == ArrayBase::OneBased {
                        (elems.len() + 1) as i64
                    } else {
                        elems.len() as i64
                    }
                }
            });
        }
    }
    Ok(coerce_scalar_to_arith(ctx, raw, 0)?.to_int())
}
