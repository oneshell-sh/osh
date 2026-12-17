//! Zsh subscript and slice assignment (`=`, `+=`) for arrays and scalars.

use osh_core::{ArrayBase, SmallBytes, Symbol};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Resolved, validated target positions for a dense-array subscript or slice write.
///
/// Resolving this plan before mutating the variable slot guarantees that arithmetic
/// evaluation and subscript-range validation leave the slot untouched on error and allows
/// in-place mutation without cloning the array.
#[derive(Copy, Clone, Debug)]
pub(super) enum DenseSubscriptPlan {
    All,
    Slice { start: i64, end: Option<i64> },
    Single { idx: i64 },
}

/// Owned right-hand side for a subscript or slice assignment.
pub(super) enum SubscriptRhs {
    Scalar(SmallBytes),
    Array(Vec<SmallBytes>),
}

impl SubscriptRhs {
    #[inline]
    pub(super) const fn is_array(&self) -> bool {
        matches!(self, Self::Array(_))
    }

    pub(super) fn into_scalar(self) -> SmallBytes {
        match self {
            Self::Scalar(s) => s,
            Self::Array(elems) => Value::DenseArray(elems).to_scalar_bytes(b' '),
        }
    }

    pub(super) fn to_scalar(&self) -> SmallBytes {
        match self {
            Self::Scalar(s) => s.clone(),
            Self::Array(elems) => {
                let mut iter = elems.iter();
                let Some(first) = iter.next() else {
                    return SmallBytes::empty();
                };
                let Some(second) = iter.next() else {
                    return first.clone();
                };
                let mut out = Vec::with_capacity(first.len() + second.len() + 1);
                out.extend_from_slice(first.as_bytes());
                out.push(b' ');
                out.extend_from_slice(second.as_bytes());
                for item in iter {
                    out.push(b' ');
                    out.extend_from_slice(item.as_bytes());
                }
                SmallBytes::from(out)
            }
        }
    }

    pub(super) fn strip_nuls(self) -> Self {
        match self {
            Self::Scalar(s) => Self::Scalar(osh_state::strip_nul_bytes(s)),
            Self::Array(elems) => {
                Self::Array(elems.into_iter().map(osh_state::strip_nul_bytes).collect())
            }
        }
    }
}

/// Resolves and validates a dense-array subscript/slice plan before mutating the array.
///
/// When `var_sym` is `Some`, `(r)`/`(i)`/`(R)`/`(I)` pattern subscripts read the variable's
/// current `DenseArray` directly from `ctx.state.scopes` without cloning; otherwise
/// `fallback_elems` is searched (used for `argv`).
pub(super) fn resolve_dense_subscript_plan<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var_sym: Option<Symbol>,
    fallback_elems: &[SmallBytes],
    key_bytes: &[u8],
    append: bool,
) -> Result<DenseSubscriptPlan, VmError> {
    let base = ctx.state.policy.array_base;
    if matches!(key_bytes, b"@" | b"*") {
        return Ok(DenseSubscriptPlan::All);
    }
    if let Some(comma) = find_top_level_comma(key_bytes) {
        let lhs_s = &key_bytes[..comma];
        let rhs_s = &key_bytes[comma + 1..];
        let start = resolve_array_sub_idx(ctx, var_sym, fallback_elems, lhs_s, base)?;
        let end = if rhs_s.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            Some(resolve_array_sub_idx(
                ctx,
                var_sym,
                fallback_elems,
                rhs_s,
                base,
            )?)
        };
        return Ok(DenseSubscriptPlan::Slice { start, end });
    }
    let idx = resolve_array_sub_idx(ctx, var_sym, fallback_elems, key_bytes, base)?;
    if !append
        && base == ArrayBase::OneBased
        && idx == 0
        && !ctx.state.hot_opt(osh_state::HotOptions::KSH_ZERO_SUBSCRIPT)
    {
        let var_name = var_sym
            .and_then(|s| ctx.state.interner.try_resolve(s))
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_else(|| "argv".to_owned());
        return Err(VmError::Runtime(format!(
            "{var_name}: assignment to invalid subscript range"
        )));
    }
    Ok(DenseSubscriptPlan::Single { idx })
}

/// Applies a validated [`DenseSubscriptPlan`] directly to `elems` in place.
pub(super) fn apply_dense_subscript_plan(
    elems: &mut Vec<SmallBytes>,
    base: ArrayBase,
    plan: DenseSubscriptPlan,
    rhs: SubscriptRhs,
    append: bool,
) {
    match plan {
        DenseSubscriptPlan::All => match (append, rhs) {
            (true, SubscriptRhs::Array(rhs_elems)) => elems.extend(rhs_elems),
            (true, SubscriptRhs::Scalar(rhs_scalar)) => elems.push(rhs_scalar),
            (false, SubscriptRhs::Array(rhs_elems)) => *elems = rhs_elems,
            (false, SubscriptRhs::Scalar(rhs_scalar)) => *elems = vec![rhs_scalar],
        },
        DenseSubscriptPlan::Slice { start, end } => {
            let len = elems.len();
            if append {
                let end_idx = end.unwrap_or(if base == ArrayBase::OneBased {
                    len as i64
                } else {
                    (len as i64) - 1
                });
                match rhs {
                    SubscriptRhs::Array(rhs_elems) => {
                        let insert_pos = resolve_after_pos(end_idx, len, base);
                        if insert_pos > elems.len() {
                            elems.resize(insert_pos, SmallBytes::empty());
                        }
                        elems.splice(insert_pos..insert_pos, rhs_elems);
                    }
                    SubscriptRhs::Scalar(rhs_scalar) => {
                        let target = resolve_elem_pos_clamped(end_idx, len, base);
                        if let Some(pos) = target {
                            if pos >= elems.len() {
                                elems.resize(pos + 1, SmallBytes::empty());
                            }
                            let mut buf = elems[pos].as_bytes().to_vec();
                            buf.extend_from_slice(rhs_scalar.as_bytes());
                            elems[pos] = SmallBytes::from(buf);
                        } else {
                            elems.push(rhs_scalar);
                        }
                    }
                }
                return;
            }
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
            let replacement = match rhs {
                SubscriptRhs::Array(rhs_elems) => rhs_elems,
                SubscriptRhs::Scalar(rhs_scalar) => vec![rhs_scalar],
            };
            elems.splice(lo..hi, replacement);
        }
        DenseSubscriptPlan::Single { idx } => {
            let len = elems.len();
            if append {
                match rhs {
                    SubscriptRhs::Array(rhs_elems) => {
                        let insert_pos = resolve_after_pos(idx, len, base);
                        if insert_pos > elems.len() {
                            elems.resize(insert_pos, SmallBytes::empty());
                        }
                        elems.splice(insert_pos..insert_pos, rhs_elems);
                    }
                    SubscriptRhs::Scalar(rhs_scalar) => {
                        if idx < 0
                            && usize::try_from(idx.unsigned_abs()).unwrap_or(usize::MAX) > len
                        {
                            elems.insert(0, rhs_scalar);
                            return;
                        }
                        let pos = resolve_single_pos(idx, len, base);
                        if pos >= elems.len() {
                            elems.resize(pos + 1, SmallBytes::empty());
                        }
                        let mut buf = elems[pos].as_bytes().to_vec();
                        buf.extend_from_slice(rhs_scalar.as_bytes());
                        elems[pos] = SmallBytes::from(buf);
                    }
                }
                return;
            }
            if idx < 0 && usize::try_from(idx.unsigned_abs()).unwrap_or(usize::MAX) > len {
                match rhs {
                    SubscriptRhs::Array(rhs_elems) => {
                        elems.splice(0..0, rhs_elems);
                    }
                    SubscriptRhs::Scalar(rhs_scalar) => {
                        elems.insert(0, rhs_scalar);
                    }
                }
                return;
            }
            let pos = resolve_single_pos(idx, len, base);
            match rhs {
                SubscriptRhs::Array(rhs_elems) => {
                    if pos < len {
                        elems.splice(pos..pos + 1, rhs_elems);
                    } else {
                        elems.resize(pos, SmallBytes::empty());
                        elems.extend(rhs_elems);
                    }
                }
                SubscriptRhs::Scalar(rhs_scalar) => {
                    if pos >= elems.len() {
                        elems.resize(pos + 1, SmallBytes::empty());
                    }
                    elems[pos] = rhs_scalar;
                }
            }
        }
    }
}

fn resolve_single_pos(idx: i64, len: usize, base: ArrayBase) -> usize {
    match base {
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
    }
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
    var_sym: Option<Symbol>,
    fallback_elems: &[SmallBytes],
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
            let elems: &[SmallBytes] = if let Some(sym) = var_sym {
                match ctx
                    .state
                    .scopes
                    .try_get(sym, ctx.state.policy.scope_mode)?
                    .and_then(|s| s.value.as_ref())
                {
                    Some(Value::DenseArray(v)) => v.as_slice(),
                    _ => fallback_elems,
                }
            } else {
                fallback_elems
            };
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
