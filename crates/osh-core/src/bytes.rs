use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

pub use crate::nul_free::{NulByteError, NulFreeBytes};

/// Maximum byte length stored inline on the stack inside [`SmallBytes`].
pub const SMALL_BYTES_INLINE_CAP: usize = 22;

/// Maximum `start` or `len` packed inline inside [`Repr::Slice`] (28 bits = 256 MiB - 1).
const PACKED_SLICE_LIMIT: usize = (1 << 28) - 1;
const PACKED_SLICE_MASK: u32 = (1 << 28) - 1;

const _: () = assert!(std::mem::size_of::<SmallBytes>() == 24);

/// 24-byte binary-safe byte string: inline up to 22 bytes, or O(1) copy-on-write
/// view over a single-allocation shared heap buffer (`Arc<[u8]>`).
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
struct SliceBacking {
    arc: Arc<[u8]>,
    start: usize,
    len: usize,
}

#[derive(Clone)]
enum Repr {
    Inline {
        len: u8,
        buf: [u8; SMALL_BYTES_INLINE_CAP],
    },
    Heap(Arc<[u8]>),
    Slice {
        arc: Arc<[u8]>,
        /// Low 28 bits store `len`; high 4 bits store `start[24..28]`.
        len_packed: u32,
        /// Low 16 bits of `start`.
        start_lo: u16,
        /// Bits `16..24` of `start`.
        start_mid: u8,
    },
    HugeSlice(Arc<SliceBacking>),
}

#[inline]
const fn pack_slice_fields(start: usize, len: usize) -> (u32, u16, u8) {
    let s = start as u32;
    let l = len as u32;
    (l | ((s >> 24) << 28), s as u16, (s >> 16) as u8)
}

#[inline]
const fn unpack_slice_len(len_packed: u32) -> usize {
    (len_packed & PACKED_SLICE_MASK) as usize
}

#[inline]
const fn unpack_slice_start(len_packed: u32, start_lo: u16, start_mid: u8) -> usize {
    let hi = (len_packed >> 28) << 24;
    let mid = (start_mid as u32) << 16;
    let lo = start_lo as u32;
    (hi | mid | lo) as usize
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
            Self(Repr::Heap(Arc::from(bytes)))
        }
    }

    #[inline]
    fn from_arc_slice(arc: Arc<[u8]>, start: usize, len: usize) -> Self {
        if start == 0 && len == arc.len() {
            Self(Repr::Heap(arc))
        } else if start <= PACKED_SLICE_LIMIT && len <= PACKED_SLICE_LIMIT {
            let (len_packed, start_lo, start_mid) = pack_slice_fields(start, len);
            Self(Repr::Slice {
                arc,
                len_packed,
                start_lo,
                start_mid,
            })
        } else {
            Self::huge_slice(arc, start, len)
        }
    }

    #[cold]
    fn huge_slice(arc: Arc<[u8]>, start: usize, len: usize) -> Self {
        Self(Repr::HugeSlice(Arc::new(SliceBacking { arc, start, len })))
    }

    #[inline]
    fn backing_arc(&self) -> Option<&Arc<[u8]>> {
        match &self.0 {
            Repr::Inline { .. } => None,
            Repr::Heap(arc) | Repr::Slice { arc, .. } => Some(arc),
            Repr::HugeSlice(inner) => Some(&inner.arc),
        }
    }

    /// Returns the underlying byte slice.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline { len, buf } => &buf[..usize::from(*len)],
            Repr::Heap(arc) => arc,
            Repr::Slice {
                arc,
                len_packed,
                start_lo,
                start_mid,
            } => {
                let start = unpack_slice_start(*len_packed, *start_lo, *start_mid);
                let len = unpack_slice_len(*len_packed);
                &arc[start..start + len]
            }
            Repr::HugeSlice(inner) => &inner.arc[inner.start..inner.start + inner.len],
        }
    }

    /// Returns the length in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.0 {
            Repr::Inline { len, .. } => usize::from(*len),
            Repr::Heap(arc) => arc.len(),
            Repr::Slice { len_packed, .. } => unpack_slice_len(*len_packed),
            Repr::HugeSlice(inner) => inner.len,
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

    /// Returns `true` when both values are heap-backed and share the same `Arc` allocation.
    #[inline]
    #[must_use]
    pub fn shares_backing(&self, other: &Self) -> bool {
        match (self.backing_arc(), other.backing_arc()) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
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
            Repr::Heap(arc) => Self::from_arc_slice(Arc::clone(arc), start, new_len),
            Repr::Slice {
                arc,
                len_packed,
                start_lo,
                start_mid,
            } => {
                let base = unpack_slice_start(*len_packed, *start_lo, *start_mid);
                Self::from_arc_slice(Arc::clone(arc), base + start, new_len)
            }
            Repr::HugeSlice(inner) => {
                Self::from_arc_slice(Arc::clone(&inner.arc), inner.start + start, new_len)
            }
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
        if n == 0 {
            return Some(self.clone());
        }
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
            Repr::Heap(arc) => Self::from_arc_slice(Arc::clone(arc), n, arc.len() - n),
            Repr::Slice {
                arc,
                len_packed,
                start_lo,
                start_mid,
            } => {
                let base = unpack_slice_start(*len_packed, *start_lo, *start_mid);
                let cur_len = unpack_slice_len(*len_packed);
                Self::from_arc_slice(Arc::clone(arc), base + n, cur_len - n)
            }
            Repr::HugeSlice(inner) => {
                Self::from_arc_slice(Arc::clone(&inner.arc), inner.start + n, inner.len - n)
            }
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
        if n == 0 {
            return Some(self.clone());
        }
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
            Repr::Heap(arc) => Self::from_arc_slice(Arc::clone(arc), 0, arc.len() - n),
            Repr::Slice {
                arc,
                len_packed,
                start_lo,
                start_mid,
            } => {
                let base = unpack_slice_start(*len_packed, *start_lo, *start_mid);
                let cur_len = unpack_slice_len(*len_packed);
                Self::from_arc_slice(Arc::clone(arc), base, cur_len - n)
            }
            Repr::HugeSlice(inner) => {
                Self::from_arc_slice(Arc::clone(&inner.arc), inner.start, inner.len - n)
            }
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
            Self(Repr::Heap(Arc::from(vec)))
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
            Self(Repr::Heap(Arc::from(boxed)))
        }
    }
}

impl rkyv::Archive for SmallBytes {
    type Archived = rkyv::vec::ArchivedVec<u8>;
    type Resolver = rkyv::vec::VecResolver;

    #[inline]
    fn resolve(&self, resolver: Self::Resolver, out: rkyv::Place<Self::Archived>) {
        rkyv::vec::ArchivedVec::resolve_from_slice(self.as_bytes(), resolver, out);
    }
}

impl<S> rkyv::Serialize<S> for SmallBytes
where
    S: rkyv::rancor::Fallible + rkyv::ser::Allocator + rkyv::ser::Writer + ?Sized,
{
    #[inline]
    fn serialize(&self, serializer: &mut S) -> Result<Self::Resolver, S::Error> {
        rkyv::vec::ArchivedVec::serialize_from_slice(self.as_bytes(), serializer)
    }
}

impl<D> rkyv::Deserialize<SmallBytes, D> for rkyv::vec::ArchivedVec<u8>
where
    D: rkyv::rancor::Fallible + ?Sized,
{
    #[inline]
    fn deserialize(&self, _deserializer: &mut D) -> Result<SmallBytes, D::Error> {
        Ok(SmallBytes::from_slice(self.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_strip_and_slice_keep_identical_arc_ptr() {
        let orig = SmallBytes::from("foo_middle_payload_exceeding_22_bytes_baz");
        let full = orig.slice(..);
        let p = orig.strip_prefix_bytes(b"foo_").expect("prefix matches");
        let ps = p.strip_suffix_bytes(b"_baz").expect("suffix matches");
        let sub = ps.slice(7..14);

        match (&orig.0, &full.0, &p.0, &ps.0, &sub.0) {
            (
                Repr::Heap(a0),
                Repr::Heap(af),
                Repr::Slice { arc: a1, .. },
                Repr::Slice { arc: a2, .. },
                Repr::Slice { arc: a3, .. },
            ) => {
                assert!(Arc::ptr_eq(a0, af));
                assert!(Arc::ptr_eq(a0, a1));
                assert!(Arc::ptr_eq(a0, a2));
                assert!(Arc::ptr_eq(a0, a3));
            }
            _ => panic!("expected Heap for full views and Slice for subviews"),
        }
        assert!(orig.shares_backing(&full));
        assert!(orig.shares_backing(&p));
        assert!(orig.shares_backing(&ps));
        assert!(orig.shares_backing(&sub));
        assert!(p.shares_backing(&sub));

        let twin = SmallBytes::from("foo_middle_payload_exceeding_22_bytes_baz");
        assert_eq!(orig, twin);
        assert!(!orig.shares_backing(&twin));
    }

    #[test]
    fn packed_slice_bit_boundaries_round_trip() {
        let cases = [
            (0usize, 0usize),
            (1, 23),
            (0xFFFF, 0xFFFF),
            (0x1_0000, 0x1_0000),
            (0xFF_FFFF, 0xFF_FFFF),
            (0x100_0000, 0x100_0000),
            (0x0ABC_DEF1, 0x0123_4567),
            (PACKED_SLICE_LIMIT, PACKED_SLICE_LIMIT),
            (PACKED_SLICE_LIMIT, 0),
            (0, PACKED_SLICE_LIMIT),
        ];
        for (start, len) in cases {
            let (len_packed, start_lo, start_mid) = pack_slice_fields(start, len);
            assert_eq!(
                unpack_slice_start(len_packed, start_lo, start_mid),
                start,
                "start mismatch for ({start:#x}, {len:#x})"
            );
            assert_eq!(
                unpack_slice_len(len_packed),
                len,
                "len mismatch for ({start:#x}, {len:#x})"
            );
        }
    }

    #[test]
    fn huge_slice_representation_shares_backing_and_slices() {
        let orig = SmallBytes::from("prefix_middle_payload_exceeding_22_bytes_suffix");
        let Repr::Heap(arc) = &orig.0 else {
            panic!("expected Heap");
        };
        let huge = SmallBytes::huge_slice(Arc::clone(arc), 7, 33);
        assert!(matches!(huge.0, Repr::HugeSlice(_)));
        assert_eq!(huge.len(), 33);
        assert_eq!(huge.as_bytes(), b"middle_payload_exceeding_22_bytes");
        assert!(orig.shares_backing(&huge));
        assert!(huge.shares_backing(&orig));

        let trimmed = huge.strip_prefix_bytes(b"middle_").expect("prefix matches");
        assert_eq!(trimmed.as_bytes(), b"payload_exceeding_22_bytes");
        assert!(orig.shares_backing(&trimmed));
        assert!(huge.shares_backing(&trimmed));

        let no_op = huge.strip_suffix_bytes(b"").expect("empty suffix");
        assert_eq!(no_op, huge);
        assert!(orig.shares_backing(&no_op));

        let sub = huge.slice(7..14);
        assert_eq!(sub.as_bytes(), b"payload");
        assert!(orig.shares_backing(&sub));
    }

    #[test]
    fn small_bytes_rkyv_round_trip() {
        let heap = SmallBytes::from("0123456789_hello_world_0123456789");
        let sliced = heap.slice(11..22);
        let cases = [
            SmallBytes::empty(),
            SmallBytes::from("inline_ok"),
            SmallBytes::from(b"nul\0\xff\xfe".as_slice()),
            heap,
            sliced,
        ];
        for orig in &cases {
            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(orig).expect("serialize");
            let archived = rkyv::access::<rkyv::Archived<SmallBytes>, rkyv::rancor::Error>(&bytes)
                .expect("access");
            assert_eq!(archived.as_slice(), orig.as_bytes());
            let decoded: SmallBytes =
                rkyv::deserialize::<SmallBytes, rkyv::rancor::Error>(archived)
                    .expect("deserialize");
            assert_eq!(&decoded, orig);
            assert_eq!(decoded.is_inline(), orig.len() <= SMALL_BYTES_INLINE_CAP);
        }
    }
}
