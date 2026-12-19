use std::collections::BTreeMap;

use bitflags::bitflags;
use osh_core::{ArrayBase, SmallBytes};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::scope::StateError;

/// Largest subscript that may grow a dense array (about 3 GiB of empty elements). Zsh exits with
/// "out of memory" for subscripts it cannot allocate; osh reports an error and keeps running.
pub const MAX_DENSE_SUBSCRIPT: i64 = 1 << 27;

/// Rejects a subscript that would grow a dense array past [`MAX_DENSE_SUBSCRIPT`].
///
/// # Errors
///
/// Returns [`StateError::SubscriptTooLarge`] when `index` is over the limit.
pub const fn check_dense_subscript(index: i64) -> Result<(), StateError> {
    if index > MAX_DENSE_SUBSCRIPT {
        return Err(StateError::SubscriptTooLarge { index });
    }
    Ok(())
}

/// Inline linear-scan cutoff before allocating a [`FxHashSet`] in [`Value::apply_unique`].
const UNIQUE_LINEAR_CUTOFF: usize = 16;

bitflags! {
    /// Per-variable attributes matching Zsh `typeset` / POSIX `export` / `readonly` flags.
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
    pub struct VarFlags: u32 {
        /// Variable is exported to child process environments (`export` / `typeset -x`).
        const EXPORT     = 1 << 0;
        /// Variable cannot be reassigned or unset (`readonly` / `typeset -r`).
        const READONLY   = 1 << 1;
        /// Coerce assignments to signed 64-bit integer (`integer` / `typeset -i`).
        const INTEGER    = 1 << 2;
        /// Coerce assignments to 64-bit IEEE-754 float (`float` / `typeset -F`/`-E`).
        const FLOAT      = 1 << 3;
        /// Lowercase scalar/element text on assignment (`typeset -l`).
        const LOWERCASE  = 1 << 4;
        /// Uppercase scalar/element text on assignment (`typeset -u`).
        const UPPERCASE  = 1 << 5;
        /// Keep only the first occurrence of each distinct element (`typeset -U`).
        const UNIQUE     = 1 << 6;
        /// Scalar side of a colon/delimiter-split path variable (`typeset -T PATH path :`).
        const PATH_SPLIT = 1 << 7;
        /// Variable is scoped to the current function or lexical block (`local`).
        const LOCAL      = 1 << 8;
        /// Hide value from `typeset -p` / `$parameters` inspection (`typeset -H`).
        const HIDE       = 1 << 9;
        /// Special shell parameter backed by runtime hooks (`PATH`, `IFS`, `SECONDS`, etc.).
        const SPECIAL    = 1 << 10;
        /// Left-justify scalar/numeric value on read (`typeset -L [n]`).
        const LEFT_JUSTIFY  = 1 << 11;
        /// Right-justify scalar/numeric value on read (`typeset -R [n]`).
        const RIGHT_JUSTIFY = 1 << 12;
        /// Zero-fill right-justify or strip leading zeros with `-L` (`typeset -Z [n]`).
        const ZERO_FILL     = 1 << 13;
        /// User-defined tag flag (`typeset -t`).
        const TAGGED        = 1 << 14;
        /// Hide specialness of a parameter in local scope (`typeset -h`).
        const HIDE_SPECIAL  = 1 << 15;
        // Note: bits 16..=28 are reserved for integer radix (`16..=21`), float fixed/sci (`22`),
        // and float precision (`23..=28`) in `osh-builtins::vars::format` and `osh-vm::arith`.
        /// Indexed array type flag (`typeset -a`), preserved even when unset.
        const ARRAY         = 1 << 29;
        /// Associative array type flag (`typeset -A`), preserved even when unset.
        const ASSOC         = 1 << 30;
        /// Function-private variable (`zsh/param/private`): visible only in its defining frame.
        const PRIVATE       = 1 << 31;
    }
}

/// Runtime value stored in a shell variable slot.
///
/// Supports Zsh binary-safe scalars (`SmallBytes`), unboxed integers and floats,
/// dense arrays (Zsh/Fish), sparse indexed arrays (Bash), and associative arrays
/// (`typeset -A` / `declare -A`).
#[derive(Clone, PartialEq, Debug)]
pub enum Value {
    Scalar(SmallBytes),
    Integer(i64),
    Float(f64),
    DenseArray(Vec<SmallBytes>),
    SparseArray(Box<BTreeMap<usize, SmallBytes>>),
    AssocArray(Box<FxHashMap<SmallBytes, SmallBytes>>),
}

const _: () = assert!(std::mem::size_of::<Value>() <= 32);

impl Default for Value {
    #[inline]
    fn default() -> Self {
        Self::Scalar(SmallBytes::empty())
    }
}

impl Value {
    /// Returns `true` for indexed (dense or sparse) or associative array variants.
    #[inline]
    #[must_use]
    pub const fn is_array(&self) -> bool {
        matches!(
            self,
            Self::DenseArray(_) | Self::SparseArray(_) | Self::AssocArray(_)
        )
    }

    /// Returns `true` for dense or sparse indexed array variants.
    #[inline]
    #[must_use]
    pub const fn is_indexed_array(&self) -> bool {
        matches!(self, Self::DenseArray(_) | Self::SparseArray(_))
    }

    /// Converts this value into a single scalar byte string, joining array elements
    /// with `ifs_sep`.
    ///
    /// Associative array values are joined in sorted key order so output is deterministic.
    #[must_use]
    pub fn to_scalar_bytes(&self, ifs_sep: u8) -> SmallBytes {
        match self {
            Self::Scalar(s) => s.clone(),
            Self::Integer(n) => SmallBytes::from(n.to_string()),
            Self::Float(f) => SmallBytes::from(format!("{f}")),
            Self::DenseArray(elems) => join_small_bytes(elems.iter(), ifs_sep),
            Self::SparseArray(map) => join_small_bytes(map.values(), ifs_sep),
            Self::AssocArray(map) => {
                let mut pairs: Vec<(&SmallBytes, &SmallBytes)> = map.iter().collect();
                pairs.sort_unstable_by_key(|(a, _)| *a);
                join_small_bytes(pairs.into_iter().map(|(_, v)| v), ifs_sep)
            }
        }
    }

    /// Coerces this value to a 64-bit signed integer using shell arithmetic parsing.
    ///
    /// Empty or non-numeric strings evaluate to `0`.
    #[must_use]
    pub fn to_int(&self) -> i64 {
        match self {
            Self::Integer(n) => *n,
            Self::Float(f) => *f as i64,
            Self::Scalar(s) => parse_shell_int(s.as_bytes()),
            Self::DenseArray(v) => v.first().map_or(0, |b| parse_shell_int(b.as_bytes())),
            Self::SparseArray(m) => m.get(&0).map_or(0, |b| parse_shell_int(b.as_bytes())),
            Self::AssocArray(_) => 0,
        }
    }

    /// Coerces this value to a 64-bit floating-point number.
    ///
    /// Empty or non-numeric strings evaluate to `0.0`.
    #[must_use]
    pub fn to_float(&self) -> f64 {
        match self {
            Self::Float(f) => *f,
            Self::Integer(n) => *n as f64,
            Self::Scalar(s) => parse_shell_float(s.as_bytes()),
            Self::DenseArray(v) => v.first().map_or(0.0, |b| parse_shell_float(b.as_bytes())),
            Self::SparseArray(m) => m.get(&0).map_or(0.0, |b| parse_shell_float(b.as_bytes())),
            Self::AssocArray(_) => 0.0,
        }
    }

    /// Returns the number of elements represented by this value.
    ///
    /// Matches `self.as_slice_elements().len()` for every variant: scalars, integers,
    /// and floats count as `1`, while arrays report their element count.
    #[inline]
    #[must_use]
    pub fn len_elements(&self) -> usize {
        match self {
            Self::Scalar(_) | Self::Integer(_) | Self::Float(_) => 1,
            Self::DenseArray(v) => v.len(),
            Self::SparseArray(m) => m.len(),
            Self::AssocArray(m) => m.len(),
        }
    }

    /// Reads an element by signed index according to `base` (Zsh 1-based or Bash 0-based).
    ///
    /// Negative indices count backward from the end (`-1` is the last element; for sparse
    /// arrays, relative to `max_key + 1`). Under [`ArrayBase::OneBased`], index `0` is out
    /// of bounds and returns `None`.
    #[must_use]
    pub fn get_indexed(&self, idx: i64, base: ArrayBase) -> Option<SmallBytes> {
        match self {
            Self::DenseArray(v) => {
                let pos = resolve_dense_read_index(idx, v.len(), base)?;
                v.get(pos).cloned()
            }
            Self::SparseArray(m) => {
                let key = resolve_sparse_index(idx, m, base)?;
                m.get(&key).cloned()
            }
            Self::Scalar(s) => {
                let pos = resolve_dense_read_index(idx, s.len(), base)?;
                s.try_slice(pos..pos + 1)
            }
            Self::Integer(_) | Self::Float(_) => {
                let bytes = self.to_scalar_bytes(b' ');
                let pos = resolve_dense_read_index(idx, bytes.len(), base)?;
                bytes.try_slice(pos..pos + 1)
            }
            Self::AssocArray(_) => None,
        }
    }

    /// Reads an entry from an associative array by raw byte key.
    #[must_use]
    pub fn get_assoc(&self, key: &[u8]) -> Option<SmallBytes> {
        match self {
            Self::AssocArray(m) => m.get(key).cloned(),
            _ => None,
        }
    }

    /// Builds an indexed array, sparse when the dialect's arrays can have holes (Bash).
    #[must_use]
    pub fn indexed(elems: Vec<SmallBytes>, sparse: bool) -> Self {
        if sparse {
            Self::SparseArray(Box::new(elems.into_iter().enumerate().collect()))
        } else {
            Self::DenseArray(elems)
        }
    }

    /// Writes `val` at signed index `idx` according to `base`.
    ///
    /// Positive out-of-range indices on a [`Self::DenseArray`] grow the array with empty
    /// elements; on a [`Self::SparseArray`] they insert directly at the target key. Invalid
    /// subscripts (`0` under [`ArrayBase::OneBased`], or negative indices underflowing past
    /// index `0`) leave the value unchanged. Scalars promote to an indexed array before writing.
    ///
    /// # Errors
    ///
    /// Returns [`StateError::SubscriptTooLarge`], leaving the value unchanged, when a dense array
    /// would have to grow past [`MAX_DENSE_SUBSCRIPT`].
    pub fn set_indexed(
        &mut self,
        idx: i64,
        base: ArrayBase,
        val: SmallBytes,
    ) -> Result<(), StateError> {
        match self {
            Self::DenseArray(v) => {
                let Some(pos) = resolve_dense_write_index(idx, v.len(), base) else {
                    return Ok(());
                };
                if pos >= v.len() {
                    check_dense_subscript(idx)?;
                    v.resize(pos + 1, SmallBytes::empty());
                }
                v[pos] = val;
            }
            Self::SparseArray(m) => {
                let Some(key) = resolve_sparse_index(idx, m, base) else {
                    return Ok(());
                };
                m.insert(key, val);
            }
            Self::AssocArray(m) => {
                m.insert(SmallBytes::from(idx.to_string()), val);
            }
            Self::Scalar(_) | Self::Integer(_) | Self::Float(_) => {
                let existing = self.to_scalar_bytes(b' ');
                if base == ArrayBase::ZeroBased {
                    let mut m = BTreeMap::new();
                    m.insert(0, existing);
                    if let Some(key) = resolve_sparse_index(idx, &m, base) {
                        m.insert(key, val);
                        *self = Self::SparseArray(Box::new(m));
                    }
                } else {
                    let mut arr = vec![existing];
                    if let Some(pos) = resolve_dense_write_index(idx, arr.len(), base) {
                        if pos >= arr.len() {
                            check_dense_subscript(idx)?;
                            arr.resize(pos + 1, SmallBytes::empty());
                        }
                        arr[pos] = val;
                        *self = Self::DenseArray(arr);
                    }
                }
            }
        }
        Ok(())
    }

    /// Removes the element at signed index `idx` from a sparse (or dense, promoted to sparse)
    /// indexed array. Returns `true` if an element existed and was removed.
    pub fn unset_indexed(&mut self, idx: i64, base: ArrayBase) -> bool {
        match self {
            Self::SparseArray(m) => {
                let Some(key) = resolve_sparse_index(idx, m, base) else {
                    return false;
                };
                m.remove(&key).is_some()
            }
            Self::DenseArray(v) => {
                let mut m: BTreeMap<usize, SmallBytes> =
                    std::mem::take(v).into_iter().enumerate().collect();
                let removed = resolve_sparse_index(idx, &m, base)
                    .and_then(|key| m.remove(&key))
                    .is_some();
                *self = Self::SparseArray(Box::new(m));
                removed
            }
            _ => false,
        }
    }

    /// Writes a key-value pair into an associative array, promoting non-assoc values.
    pub fn set_assoc(&mut self, key: SmallBytes, val: SmallBytes) {
        if let Self::AssocArray(m) = self {
            m.insert(key, val);
        } else {
            let mut m = FxHashMap::default();
            m.insert(key, val);
            *self = Self::AssocArray(Box::new(m));
        }
    }

    /// Writes the element a zero-based array's bare name stands for: index or key `0`.
    pub(crate) fn set_first(&mut self, val: SmallBytes) {
        match self {
            Self::DenseArray(v) if v.is_empty() => v.push(val),
            Self::DenseArray(v) => v[0] = val,
            Self::SparseArray(m) => {
                m.insert(0, val);
            }
            Self::AssocArray(m) => {
                m.insert(SmallBytes::from(b"0".as_slice()), val);
            }
            Self::Scalar(_) | Self::Integer(_) | Self::Float(_) => *self = Self::Scalar(val),
        }
    }

    /// Expands this value into a flat list of element byte strings.
    ///
    /// Sparse array values are emitted in ascending key order; associative array values are
    /// emitted in sorted key order for determinism.
    #[must_use]
    pub fn as_slice_elements(&self) -> Vec<SmallBytes> {
        match self {
            Self::Scalar(s) => vec![s.clone()],
            Self::Integer(_) | Self::Float(_) => vec![self.to_scalar_bytes(b' ')],
            Self::DenseArray(v) => v.clone(),
            Self::SparseArray(m) => m.values().cloned().collect(),
            Self::AssocArray(m) => {
                let mut pairs: Vec<(&SmallBytes, &SmallBytes)> = m.iter().collect();
                pairs.sort_unstable_by_key(|(a, _)| *a);
                pairs.into_iter().map(|(_, v)| v.clone()).collect()
            }
        }
    }

    /// Removes duplicate array elements while preserving first-occurrence order (`typeset -U`).
    pub fn apply_unique(&mut self) {
        match self {
            Self::DenseArray(v) => dedup_small_bytes_in_place(v),
            Self::SparseArray(m) => {
                let mut seen = FxHashSet::with_capacity_and_hasher(m.len(), Default::default());
                m.retain(|_, v| seen.insert(v.clone()));
            }
            Self::Scalar(_) | Self::Integer(_) | Self::Float(_) | Self::AssocArray(_) => {}
        }
    }

    /// Returns a copy of this value with [`VarFlags::LOWERCASE`] or [`VarFlags::UPPERCASE`]
    /// applied to scalar or array element text.
    #[must_use]
    pub fn apply_case_flags(&self, flags: VarFlags) -> Self {
        let to_lower = flags.contains(VarFlags::LOWERCASE);
        let to_upper = !to_lower && flags.contains(VarFlags::UPPERCASE);
        if !to_lower && !to_upper {
            return self.clone();
        }
        let transform = |b: &SmallBytes| transform_case(b, to_lower);
        match self {
            Self::Scalar(s) => Self::Scalar(transform(s)),
            Self::Integer(n) => Self::Integer(*n),
            Self::Float(f) => Self::Float(*f),
            Self::DenseArray(v) => Self::DenseArray(v.iter().map(transform).collect()),
            Self::SparseArray(m) => Self::SparseArray(Box::new(
                m.iter().map(|(&k, v)| (k, transform(v))).collect(),
            )),
            Self::AssocArray(m) => Self::AssocArray(Box::new(
                m.iter().map(|(k, v)| (k.clone(), transform(v))).collect(),
            )),
        }
    }

    /// Returns a copy of this value with embedded NUL bytes stripped from scalar data.
    #[must_use]
    pub(crate) fn strip_nuls(self) -> Self {
        match self {
            Self::Scalar(s) => Self::Scalar(strip_nul_bytes(s)),
            Self::DenseArray(v) => Self::DenseArray(v.into_iter().map(strip_nul_bytes).collect()),
            Self::SparseArray(m) => Self::SparseArray(Box::new(
                (*m).into_iter()
                    .map(|(k, v)| (k, strip_nul_bytes(v)))
                    .collect(),
            )),
            Self::AssocArray(m) => Self::AssocArray(Box::new(
                (*m).into_iter()
                    .map(|(k, v)| (strip_nul_bytes(k), strip_nul_bytes(v)))
                    .collect(),
            )),
            other @ (Self::Integer(_) | Self::Float(_)) => other,
        }
    }
}

/// Deduplicates a `Vec<SmallBytes>` in place, preserving the first occurrence of each element.
pub(crate) fn dedup_small_bytes_in_place(v: &mut Vec<SmallBytes>) {
    if v.len() <= 1 {
        return;
    }
    if v.len() <= UNIQUE_LINEAR_CUTOFF {
        let mut write = 0;
        for read in 0..v.len() {
            let duplicate = v[..write].iter().any(|prev| prev == &v[read]);
            if !duplicate {
                if write != read {
                    v.swap(write, read);
                }
                write += 1;
            }
        }
        v.truncate(write);
    } else {
        let mut seen = FxHashSet::with_capacity_and_hasher(v.len(), Default::default());
        v.retain(|item| seen.insert(item.clone()));
    }
}

/// Joins an iterator of `&SmallBytes` with a single delimiter byte.
pub(crate) fn join_small_bytes<'a>(
    mut iter: impl Iterator<Item = &'a SmallBytes>,
    sep: u8,
) -> SmallBytes {
    let Some(first) = iter.next() else {
        return SmallBytes::empty();
    };
    let Some(second) = iter.next() else {
        return first.clone();
    };
    let mut out = Vec::with_capacity(first.len() + second.len() + 1);
    out.extend_from_slice(first.as_bytes());
    out.push(sep);
    out.extend_from_slice(second.as_bytes());
    for item in iter {
        out.push(sep);
        out.extend_from_slice(item.as_bytes());
    }
    SmallBytes::from(out)
}

/// Splits a byte slice on a single separator byte into `SmallBytes` elements.
///
/// Mirrors Zsh `typeset -T`: an empty scalar splits into one empty element `[""]`.
pub(crate) fn split_small_bytes(bytes: &[u8], sep: u8) -> Vec<SmallBytes> {
    bytes
        .split(|&b| b == sep)
        .map(SmallBytes::from_slice)
        .collect()
}

/// Resolves a signed index against a sparse indexed array's `max_key + 1` bound.
#[must_use]
pub fn resolve_sparse_index(
    idx: i64,
    map: &BTreeMap<usize, SmallBytes>,
    base: ArrayBase,
) -> Option<usize> {
    if idx < 0 {
        let max_plus_1 = map.keys().next_back().map_or(0, |&k| k + 1);
        let dist = usize::try_from(idx.unsigned_abs()).ok()?;
        max_plus_1.checked_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).ok(),
            ArrayBase::OneBased => {
                if idx == 0 {
                    None
                } else {
                    usize::try_from(idx - 1).ok()
                }
            }
        }
    }
}

fn resolve_dense_read_index(idx: i64, len: usize, base: ArrayBase) -> Option<usize> {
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

fn resolve_dense_write_index(idx: i64, len: usize, base: ArrayBase) -> Option<usize> {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).ok()?;
        len.checked_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).ok(),
            ArrayBase::OneBased => {
                if idx == 0 {
                    None
                } else {
                    usize::try_from(idx - 1).ok()
                }
            }
        }
    }
}

fn transform_case(input: &SmallBytes, to_lower: bool) -> SmallBytes {
    if let Ok(s) = input.as_str() {
        let converted = if to_lower {
            s.to_lowercase()
        } else {
            s.to_uppercase()
        };
        SmallBytes::from(converted)
    } else {
        let mut bytes = input.as_bytes().to_vec();
        if to_lower {
            bytes.make_ascii_lowercase();
        } else {
            bytes.make_ascii_uppercase();
        }
        SmallBytes::from(bytes)
    }
}

/// Strips embedded NUL bytes from a scalar byte string, returning `input` unchanged if none exist.
#[must_use]
pub fn strip_nul_bytes(input: SmallBytes) -> SmallBytes {
    let bytes = input.as_bytes();
    if !bytes.contains(&0) {
        return input;
    }
    let filtered: Vec<u8> = bytes.iter().copied().filter(|&b| b != 0).collect();
    SmallBytes::from(filtered)
}

fn parse_shell_int(raw: &[u8]) -> i64 {
    let Ok(text) = std::str::from_utf8(raw) else {
        return 0;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let (neg, rest) = if let Some(r) = trimmed.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix('+') {
        (false, r)
    } else {
        (false, trimmed)
    };
    let parsed = if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if let Some((radix_str, digits)) = rest.split_once('#') {
        radix_str
            .parse::<u32>()
            .ok()
            .filter(|&r| (2..=36).contains(&r))
            .and_then(|r| u64::from_str_radix(digits, r).ok())
    } else {
        rest.parse::<u64>().ok()
    };
    match parsed {
        Some(mag) if neg => (mag as i64).wrapping_neg(),
        Some(mag) => mag as i64,
        None => trimmed.parse::<f64>().map_or(0, |f| f as i64),
    }
}

fn parse_shell_float(raw: &[u8]) -> f64 {
    let Ok(text) = std::str::from_utf8(raw) else {
        return 0.0;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    trimmed
        .parse::<f64>()
        .unwrap_or_else(|_| parse_shell_int(raw) as f64)
}
