//! Zsh subscript and slice assignment (`=`, `+=`) for arrays and scalars.

use osh_core::{ArrayBase, SmallBytes, Symbol};
use osh_state::{Value, check_dense_subscript};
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
    let base = ctx.state.core.options.array_base();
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
        check_dense_subscript(start)?;
        if append {
            end.map_or(Ok(()), check_dense_subscript)?;
        }
        return Ok(DenseSubscriptPlan::Slice { start, end });
    }
    let mut idx = resolve_array_sub_idx(ctx, var_sym, fallback_elems, key_bytes, base)?;
    if base == ArrayBase::OneBased && idx == 0 {
        if ctx
            .state
            .core
            .options
            .get(osh_core::OptId::KshZeroSubscript)
        {
            idx = 1;
        } else {
            let var_name = var_sym
                .and_then(|s| ctx.state.core.interner.try_resolve(s))
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_else(|| "argv".to_owned());
            return Err(VmError::Runtime(format!(
                "{var_name}: assignment to invalid subscript range"
            )));
        }
    }
    check_dense_subscript(idx)?;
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
                let end_idx = end.unwrap_or_else(|| default_end_idx(len, base));
                match rhs {
                    SubscriptRhs::Array(rhs_elems) => {
                        insert_array_after(elems, end_idx, len, base, rhs_elems);
                    }
                    SubscriptRhs::Scalar(rhs_scalar) => {
                        if let Some(pos) = resolve_elem_pos_clamped(end_idx, len, base) {
                            append_scalar_at(elems, pos, &rhs_scalar);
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
            let ep = end.map_or(cur_len, |e| resolve_slice_end(e, len, base).min(cur_len));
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
                        insert_array_after(elems, idx, len, base, rhs_elems);
                    }
                    SubscriptRhs::Scalar(rhs_scalar) => {
                        if is_neg_oob(idx, len) {
                            elems.insert(0, rhs_scalar);
                        } else {
                            let pos = resolve_single_pos(idx, len, base);
                            append_scalar_at(elems, pos, &rhs_scalar);
                        }
                    }
                }
                return;
            }
            if is_neg_oob(idx, len) {
                match rhs {
                    SubscriptRhs::Array(rhs_elems) => {
                        elems.splice(0..0, rhs_elems);
                    }
                    SubscriptRhs::Scalar(rhs_scalar) => elems.insert(0, rhs_scalar),
                }
                return;
            }
            let pos = resolve_single_pos(idx, len, base);
            match rhs {
                SubscriptRhs::Array(rhs_elems) if pos < len => {
                    elems.splice(pos..pos + 1, rhs_elems);
                }
                SubscriptRhs::Array(rhs_elems) => {
                    elems.resize(pos, SmallBytes::empty());
                    elems.extend(rhs_elems);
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

pub(super) fn concat_bytes(a: &[u8], b: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(a.len() + b.len());
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    SmallBytes::from(out)
}

fn splice_bytes(raw: &[u8], lo: usize, hi: usize, rhs: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(raw.len() + rhs.len());
    out.extend_from_slice(&raw[..lo]);
    out.extend_from_slice(rhs);
    out.extend_from_slice(&raw[hi..]);
    SmallBytes::from(out)
}

#[inline]
fn is_neg_oob(idx: i64, len: usize) -> bool {
    idx < 0 && usize::try_from(idx.unsigned_abs()).unwrap_or(usize::MAX) > len
}

#[inline]
fn default_end_idx(len: usize, base: ArrayBase) -> i64 {
    if base == ArrayBase::OneBased {
        len as i64
    } else {
        (len as i64) - 1
    }
}

fn insert_array_after(
    elems: &mut Vec<SmallBytes>,
    idx: i64,
    len: usize,
    base: ArrayBase,
    rhs_elems: Vec<SmallBytes>,
) {
    let insert_pos = resolve_slice_end(idx, len, base);
    if insert_pos > elems.len() {
        elems.resize(insert_pos, SmallBytes::empty());
    }
    elems.splice(insert_pos..insert_pos, rhs_elems);
}

fn append_scalar_at(elems: &mut Vec<SmallBytes>, pos: usize, rhs: &SmallBytes) {
    if pos >= elems.len() {
        elems.resize(pos + 1, SmallBytes::empty());
    }
    elems[pos] = concat_bytes(elems[pos].as_bytes(), rhs.as_bytes());
}

fn resolve_single_pos(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        len.saturating_sub(usize::try_from(idx.unsigned_abs()).unwrap_or(len))
    } else if base == ArrayBase::OneBased {
        usize::try_from(idx.saturating_sub(1)).unwrap_or(0)
    } else {
        usize::try_from(idx).unwrap_or(0)
    }
}

/// The part of a string or an array that a subscript names.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ElementSpan {
    One(i64),
    /// `[first,last]`, up to the end without `last`.
    Range(i64, Option<i64>),
}

impl ElementSpan {
    /// Returns the positions the span covers among `len` elements.
    pub(crate) fn resolve(self, len: usize, base: ArrayBase) -> std::ops::Range<usize> {
        match self {
            // Before the first element and after the last one there is nothing to replace.
            Self::One(idx) if is_neg_oob(idx, len) => 0..0,
            Self::One(idx) => {
                let pos = resolve_single_pos(idx, len, base).min(len);
                pos..(pos + 1).min(len)
            }
            Self::Range(first, last) => {
                let lo = resolve_start_unclamped(first, len, base).min(len);
                let hi = last.map_or(len, |last| resolve_slice_end(last, len, base).min(len));
                lo..hi.max(lo)
            }
        }
    }

    /// Returns the bytes of `text` the span covers, counting characters if `utf8` is set.
    pub(crate) fn resolve_in_text(
        self,
        text: &[u8],
        base: ArrayBase,
        utf8: bool,
    ) -> std::ops::Range<usize> {
        if !utf8 {
            return self.resolve(text.len(), base);
        }
        let bounds = crate::expand::locale::utf8_char_boundaries(text);
        let chars = self.resolve(bounds.len() - 1, base);
        bounds[chars.start]..bounds[chars.end]
    }

    /// Replaces what the span covers of `text`.
    pub(crate) fn replace_in_text(
        self,
        text: &[u8],
        rhs: &[u8],
        base: ArrayBase,
        utf8: bool,
    ) -> SmallBytes {
        let range = self.resolve_in_text(text, base, utf8);
        splice_bytes(text, range.start, range.end, rhs)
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
    let base = ctx.state.core.options.array_base();
    let raw = scalar.as_bytes();
    let mut span = match find_top_level_comma(key_bytes) {
        Some(comma) => {
            let first = coerce_scalar_to_arith(ctx, &key_bytes[..comma], 0)?.to_int();
            let last = &key_bytes[comma + 1..];
            let last = (!last.iter().all(u8::is_ascii_whitespace))
                .then(|| coerce_scalar_to_arith(ctx, last, 0).map(|v| v.to_int()))
                .transpose()?;
            ElementSpan::Range(first, last)
        }
        None => ElementSpan::One(coerce_scalar_to_arith(ctx, key_bytes, 0)?.to_int()),
    };
    let utf8 = crate::expand::locale::active_str_indexing(ctx).is_utf8();
    if append {
        let last = match span {
            ElementSpan::One(idx) => Some(idx),
            ElementSpan::Range(_, last) => last,
        };
        let end = ElementSpan::Range(i64::from(base == ArrayBase::OneBased), last)
            .resolve_in_text(raw, base, utf8)
            .end;
        return Ok(splice_bytes(raw, end, end, rhs.as_bytes()));
    }
    if base == ArrayBase::OneBased && span == ElementSpan::One(0) {
        if !ctx
            .state
            .core
            .options
            .get(osh_core::OptId::KshZeroSubscript)
        {
            return Err(VmError::Runtime(format!(
                "{var_name}: assignment to invalid subscript range"
            )));
        }
        span = ElementSpan::One(1);
    }
    Ok(span.replace_in_text(raw, rhs.as_bytes(), base, utf8))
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

/// Exclusive slice end (also position immediately after element `idx` for Zsh `+=`).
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
                    osh_pattern::PatternOpts::of(
                        &ctx.state.syntax_view(),
                        ctx.state.core.options.glob_nocase(),
                    ),
                )
            });
            let elems: &[SmallBytes] = if let Some(sym) = var_sym {
                match ctx
                    .state
                    .core
                    .scopes
                    .try_get(sym)?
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
