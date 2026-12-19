use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

pub use crate::nul_free::{NulByteError, NulFreeBytes};

/// Maximum byte length stored inline on the stack inside [`SmallBytes`].
pub const SMALL_BYTES_INLINE_CAP: usize = 22;

const PACKED_SLICE_LIMIT: usize = (1 << 28) - 1;
const PACKED_SLICE_MASK: u32 = (1 << 28) - 1;

const _: () = assert!(std::mem::size_of::<SmallBytes>() == 24);

/// 24-byte binary-safe byte string: inline up to 22 bytes, or O(1) copy-on-write
/// view over a single-allocation shared heap buffer (`Arc<[u8]>`).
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
        len_packed: u32,
        start_lo: u16,
        start_mid: u8,
    },
    HugeSlice(Arc<SliceBacking>),
}

#[inline]
const fn pack_slice_fields(start: usize, len: usize) -> (u32, u16, u8) {
    let (s, l) = (start as u32, len as u32);
    (l | ((s >> 24) << 28), s as u16, (s >> 16) as u8)
}

#[inline]
const fn unpack_slice_len(len_packed: u32) -> usize {
    (len_packed & PACKED_SLICE_MASK) as usize
}

#[inline]
const fn unpack_slice_start(len_packed: u32, start_lo: u16, start_mid: u8) -> usize {
    (((len_packed >> 28) << 24) | ((start_mid as u32) << 16) | (start_lo as u32)) as usize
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

    /// Creates a `SmallBytes` from a byte slice (inline up to 22 bytes, shared `Arc` otherwise).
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

    #[inline]
    fn slice_unchecked(&self, start: usize, new_len: usize) -> Self {
        match &self.0 {
            Repr::Inline { buf, .. } => {
                let mut out = [0u8; SMALL_BYTES_INLINE_CAP];
                out[..new_len].copy_from_slice(&buf[start..start + new_len]);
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
                &arc[start..start + unpack_slice_len(*len_packed)]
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

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    #[must_use]
    pub fn is_inline(&self) -> bool {
        matches!(self.0, Repr::Inline { .. })
    }

    /// Returns `true` when both values are heap-backed and share the same `Arc` allocation.
    #[inline]
    #[must_use]
    pub fn shares_backing(&self, other: &Self) -> bool {
        matches!((self.backing_arc(), other.backing_arc()), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
    }

    /// Views the bytes as UTF-8 if valid.
    #[inline]
    pub fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.as_bytes())
    }

    /// Returns a sub-slice over `range`, or `None` if out of bounds or inverted.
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
        (start <= end && end <= total).then(|| self.slice_unchecked(start, end - start))
    }

    /// Returns a sub-slice over `range`, panicking if out of bounds or inverted.
    #[must_use]
    pub fn slice(&self, range: impl RangeBounds<usize>) -> Self {
        self.try_slice(range)
            .expect("SmallBytes::slice range out of bounds")
    }

    /// Strips `prefix` if present, adjusting offsets in O(1) on heap-backed slices.
    #[inline]
    #[must_use]
    pub fn strip_prefix_bytes(&self, prefix: &[u8]) -> Option<Self> {
        if !self.as_bytes().starts_with(prefix) {
            return None;
        }
        let n = prefix.len();
        Some(if n == 0 {
            self.clone()
        } else {
            self.slice_unchecked(n, self.len() - n)
        })
    }

    /// Strips `suffix` if present, adjusting length in O(1) on heap-backed slices.
    #[inline]
    #[must_use]
    pub fn strip_suffix_bytes(&self, suffix: &[u8]) -> Option<Self> {
        if !self.as_bytes().ends_with(suffix) {
            return None;
        }
        let n = suffix.len();
        Some(if n == 0 {
            self.clone()
        } else {
            self.slice_unchecked(0, self.len() - n)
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

impl Eq for SmallBytes {}

macro_rules! impl_eq_bytes {
    ($($t:ty => |$v:ident| $conv:expr),* $(,)?) => {
        $(impl PartialEq<$t> for SmallBytes {
            #[inline]
            fn eq(&self, $v: &$t) -> bool {
                self.as_bytes() == $conv
            }
        })*
    };
}

impl_eq_bytes! {
    SmallBytes => |v| v.as_bytes(),
    [u8] => |v| v,
    &[u8] => |v| *v,
    str => |v| v.as_bytes(),
    &str => |v| v.as_bytes(),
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

impl From<String> for SmallBytes {
    #[inline]
    fn from(s: String) -> Self {
        Self::from(s.into_bytes())
    }
}

macro_rules! impl_from_owned_bytes {
    ($($t:ty),*) => {
        $(impl From<$t> for SmallBytes {
            fn from(val: $t) -> Self {
                if val.len() <= SMALL_BYTES_INLINE_CAP {
                    Self::from_slice(&val)
                } else {
                    Self(Repr::Heap(Arc::from(val)))
                }
            }
        })*
    };
}
impl_from_owned_bytes!(Vec<u8>, Box<[u8]>);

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

        assert!(matches!(orig.0, Repr::Heap(_)) && matches!(full.0, Repr::Heap(_)));
        assert!(matches!(p.0, Repr::Slice { .. }) && matches!(ps.0, Repr::Slice { .. }));
        assert!(orig.shares_backing(&full) && orig.shares_backing(&p));
        assert!(orig.shares_backing(&ps) && orig.shares_backing(&sub) && p.shares_backing(&sub));
        let twin = SmallBytes::from("foo_middle_payload_exceeding_22_bytes_baz");
        assert_eq!(orig, twin);
        assert!(!orig.shares_backing(&twin));
    }

    #[test]
    fn packed_slice_bit_boundaries_round_trip() {
        for (start, len) in [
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
        ] {
            let (lp, slo, smid) = pack_slice_fields(start, len);
            assert_eq!(
                (unpack_slice_start(lp, slo, smid), unpack_slice_len(lp)),
                (start, len)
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
        assert_eq!(huge.as_bytes(), b"middle_payload_exceeding_22_bytes");
        assert!(orig.shares_backing(&huge));

        let trimmed = huge.strip_prefix_bytes(b"middle_").expect("prefix matches");
        assert_eq!(trimmed.as_bytes(), b"payload_exceeding_22_bytes");
        assert!(orig.shares_backing(&trimmed));
        assert_eq!(huge.strip_suffix_bytes(b"").expect("empty suffix"), huge);
        let sub = huge.slice(7..14);
        assert_eq!(sub.as_bytes(), b"payload");
        assert!(orig.shares_backing(&sub));
    }

    #[test]
    fn small_bytes_rkyv_round_trip() {
        let heap = SmallBytes::from("0123456789_hello_world_0123456789");
        for orig in [
            SmallBytes::empty(),
            SmallBytes::from("inline_ok"),
            SmallBytes::from(b"nul\0\xff\xfe".as_slice()),
            heap.clone(),
            heap.slice(11..22),
        ] {
            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&orig).expect("serialize");
            let archived = rkyv::access::<rkyv::Archived<SmallBytes>, rkyv::rancor::Error>(&bytes)
                .expect("access");
            assert_eq!(archived.as_slice(), orig.as_bytes());
            let decoded: SmallBytes =
                rkyv::deserialize::<SmallBytes, rkyv::rancor::Error>(archived)
                    .expect("deserialize");
            assert_eq!(decoded, orig);
            assert_eq!(decoded.is_inline(), orig.len() <= SMALL_BYTES_INLINE_CAP);
        }
    }
}
