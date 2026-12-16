use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

pub use crate::nul_free::{NulByteError, NulFreeBytes};

/// Maximum byte length stored inline on the stack inside [`SmallBytes`].
pub const SMALL_BYTES_INLINE_CAP: usize = 22;

const _: () = assert!(std::mem::size_of::<SmallBytes>() == 24);

/// 24-byte binary-safe byte string: inline up to 22 bytes, or O(1) copy-on-write
/// slice over a shared heap buffer (`Arc<Box<[u8]>>`).
///
/// Preserves embedded NUL bytes and arbitrary non-UTF-8 byte sequences for Zsh
/// scalars and Unix filenames.
///
/// # Examples
///
/// ```
/// use osh_core::SmallBytes;
///
/// let long = SmallBytes::from("prefix_value_with_more_than_22_bytes_suffix");
/// let trimmed = long
///     .strip_prefix_bytes(b"prefix_")
///     .and_then(|s| s.strip_suffix_bytes(b"_suffix"))
///     .expect("prefix and suffix match");
///
/// assert_eq!(trimmed.as_bytes(), b"value_with_more_than_22_bytes");
/// assert!(long.shares_backing(&trimmed));
/// ```
#[derive(Clone)]
pub struct SmallBytes(Repr);

#[derive(Clone)]
enum Repr {
    Inline {
        len: u8,
        buf: [u8; SMALL_BYTES_INLINE_CAP],
    },
    Slice {
        arc: Arc<Box<[u8]>>,
        start: u32,
        len: u32,
    },
}

impl SmallBytes {
    /// Creates an empty inline `SmallBytes` without allocating.
    #[must_use]
    pub const fn empty() -> Self {
        Self(Repr::Inline {
            len: 0,
            buf: [0u8; SMALL_BYTES_INLINE_CAP],
        })
    }

    /// Creates a `SmallBytes` from a byte slice.
    ///
    /// Slices up to 22 bytes are stored inline; longer slices share an
    /// immutable heap allocation.
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= SMALL_BYTES_INLINE_CAP {
            let mut buf = [0u8; SMALL_BYTES_INLINE_CAP];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self(Repr::Inline {
                len: bytes.len() as u8,
                buf,
            })
        } else {
            let len = u32::try_from(bytes.len()).expect("SmallBytes length exceeds u32::MAX");
            let boxed: Box<[u8]> = bytes.into();
            Self(Repr::Slice {
                arc: Arc::new(boxed),
                start: 0,
                len,
            })
        }
    }

    /// Returns the underlying byte slice.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline { len, buf } => &buf[..usize::from(*len)],
            Repr::Slice { arc, start, len } => {
                let s = *start as usize;
                &arc[s..s + *len as usize]
            }
        }
    }

    /// Returns the length in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.0 {
            Repr::Inline { len, .. } => usize::from(*len),
            Repr::Slice { len, .. } => *len as usize,
        }
    }

    /// Returns `true` if the byte string has length zero.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` if the bytes are stored inline on the stack.
    #[inline]
    #[must_use]
    pub fn is_inline(&self) -> bool {
        matches!(self.0, Repr::Inline { .. })
    }

    /// Returns `true` when both values are heap slices backed by the same `Arc` allocation.
    #[inline]
    #[must_use]
    pub fn shares_backing(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Slice { arc: a, .. }, Repr::Slice { arc: b, .. }) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Views the bytes as UTF-8 if valid.
    #[inline]
    pub fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.as_bytes())
    }

    /// Returns a sub-slice over `range`, or `None` if `range` is out of bounds or inverted.
    ///
    /// On heap-backed values this is O(1) with zero allocation and zero byte copying.
    #[must_use]
    pub fn try_slice(&self, range: impl RangeBounds<usize>) -> Option<Self> {
        let total = self.len();
        let start = match range.start_bound() {
            Bound::Included(&s) => s,
            Bound::Excluded(&s) => s.checked_add(1)?,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(&e) => e.checked_add(1)?,
            Bound::Excluded(&e) => e,
            Bound::Unbounded => total,
        };
        if start > end || end > total {
            return None;
        }
        let new_len = end - start;
        Some(match &self.0 {
            Repr::Inline { buf, .. } => {
                let mut out = [0u8; SMALL_BYTES_INLINE_CAP];
                out[..new_len].copy_from_slice(&buf[start..end]);
                Self(Repr::Inline {
                    len: new_len as u8,
                    buf: out,
                })
            }
            Repr::Slice {
                arc, start: base, ..
            } => Self(Repr::Slice {
                arc: Arc::clone(arc),
                start: *base + start as u32,
                len: new_len as u32,
            }),
        })
    }

    /// Returns a sub-slice over `range`.
    ///
    /// # Panics
    ///
    /// Panics if `range` is out of bounds or has `start > end`.
    #[must_use]
    pub fn slice(&self, range: impl RangeBounds<usize>) -> Self {
        self.try_slice(range)
            .expect("SmallBytes::slice range out of bounds")
    }

    /// Strips `prefix` if present.
    ///
    /// On heap-backed slices this adjusts offsets in O(1) without allocating or copying.
    #[inline]
    #[must_use]
    pub fn strip_prefix_bytes(&self, prefix: &[u8]) -> Option<Self> {
        if !self.as_bytes().starts_with(prefix) {
            return None;
        }
        let n = prefix.len();
        Some(match &self.0 {
            Repr::Inline { len, buf } => {
                let orig_len = usize::from(*len);
                let new_len = orig_len - n;
                let mut out = [0u8; SMALL_BYTES_INLINE_CAP];
                out[..new_len].copy_from_slice(&buf[n..orig_len]);
                Self(Repr::Inline {
                    len: new_len as u8,
                    buf: out,
                })
            }
            Repr::Slice { arc, start, len } => Self(Repr::Slice {
                arc: Arc::clone(arc),
                start: *start + n as u32,
                len: *len - n as u32,
            }),
        })
    }

    /// Strips `suffix` if present.
    ///
    /// On heap-backed slices this adjusts the length in O(1) without allocating or copying.
    #[inline]
    #[must_use]
    pub fn strip_suffix_bytes(&self, suffix: &[u8]) -> Option<Self> {
        if !self.as_bytes().ends_with(suffix) {
            return None;
        }
        let n = suffix.len();
        Some(match &self.0 {
            Repr::Inline { len, buf } => {
                let new_len = usize::from(*len) - n;
                let mut out = [0u8; SMALL_BYTES_INLINE_CAP];
                out[..new_len].copy_from_slice(&buf[..new_len]);
                Self(Repr::Inline {
                    len: new_len as u8,
                    buf: out,
                })
            }
            Repr::Slice { arc, start, len } => Self(Repr::Slice {
                arc: Arc::clone(arc),
                start: *start,
                len: *len - n as u32,
            }),
        })
    }
}

impl Default for SmallBytes {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for SmallBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SmallBytes(b\"")?;
        for byte in self.as_bytes() {
            fmt::Display::fmt(&std::ascii::escape_default(*byte), f)?;
        }
        f.write_str("\")")
    }
}

impl PartialEq for SmallBytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for SmallBytes {}

impl PartialEq<[u8]> for SmallBytes {
    #[inline]
    fn eq(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl PartialEq<&[u8]> for SmallBytes {
    #[inline]
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_bytes() == *other
    }
}

impl PartialEq<str> for SmallBytes {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for SmallBytes {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialOrd for SmallBytes {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SmallBytes {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl Hash for SmallBytes {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

impl AsRef<[u8]> for SmallBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl Borrow<[u8]> for SmallBytes {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl From<&[u8]> for SmallBytes {
    #[inline]
    fn from(bytes: &[u8]) -> Self {
        Self::from_slice(bytes)
    }
}

impl<const N: usize> From<&[u8; N]> for SmallBytes {
    #[inline]
    fn from(bytes: &[u8; N]) -> Self {
        Self::from_slice(bytes.as_slice())
    }
}

impl From<&str> for SmallBytes {
    #[inline]
    fn from(s: &str) -> Self {
        Self::from_slice(s.as_bytes())
    }
}

impl From<Vec<u8>> for SmallBytes {
    fn from(vec: Vec<u8>) -> Self {
        if vec.len() <= SMALL_BYTES_INLINE_CAP {
            Self::from_slice(&vec)
        } else {
            let len = u32::try_from(vec.len()).expect("SmallBytes length exceeds u32::MAX");
            Self(Repr::Slice {
                arc: Arc::new(vec.into_boxed_slice()),
                start: 0,
                len,
            })
        }
    }
}

impl From<String> for SmallBytes {
    #[inline]
    fn from(s: String) -> Self {
        Self::from(s.into_bytes())
    }
}

impl From<Box<[u8]>> for SmallBytes {
    fn from(boxed: Box<[u8]>) -> Self {
        if boxed.len() <= SMALL_BYTES_INLINE_CAP {
            Self::from_slice(&boxed)
        } else {
            let len = u32::try_from(boxed.len()).expect("SmallBytes length exceeds u32::MAX");
            Self(Repr::Slice {
                arc: Arc::new(boxed),
                start: 0,
                len,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_strip_and_slice_keep_identical_arc_ptr() {
        let orig = SmallBytes::from("foo_middle_payload_exceeding_22_bytes_baz");
        let p = orig.strip_prefix_bytes(b"foo_").expect("prefix matches");
        let ps = p.strip_suffix_bytes(b"_baz").expect("suffix matches");
        let sub = ps.slice(7..14);

        match (&orig.0, &p.0, &ps.0, &sub.0) {
            (
                Repr::Slice { arc: a0, .. },
                Repr::Slice { arc: a1, .. },
                Repr::Slice { arc: a2, .. },
                Repr::Slice { arc: a3, .. },
            ) => {
                assert!(Arc::ptr_eq(a0, a1));
                assert!(Arc::ptr_eq(a0, a2));
                assert!(Arc::ptr_eq(a0, a3));
            }
            _ => panic!("expected heap slice variants"),
        }
    }
}
