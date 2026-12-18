//! Bitmask set representing POSIX signals in the range `1..=63`.

use osh_core::Signal;

/// Bitmask representing a set of POSIX signals in the range `1..=63`.
///
/// Signal `n` (`1 <= n <= 63`) occupies bit `n` (`1u64 << n`). Bit `0` is always zero.
///
/// # Examples
///
/// ```
/// use osh_core::Signal;
/// use osh_sys::SignalSet;
///
/// let mut set = SignalSet::EMPTY;
/// assert!(set.is_empty());
/// set.insert(Signal(2));
/// set.insert(Signal(15));
/// assert!(set.contains(Signal(2)));
/// assert!(!set.contains(Signal(9)));
/// assert_eq!(set.iter().collect::<Vec<_>>(), vec![Signal(2), Signal(15)]);
/// ```
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
#[repr(transparent)]
pub struct SignalSet(u64);

impl SignalSet {
    /// Empty signal set with zero bits set.
    pub const EMPTY: Self = Self(0);

    /// Constructs a `SignalSet` from a raw bitmask, clearing reserved bit `0`.
    #[inline]
    #[must_use]
    pub const fn from_raw(bits: u64) -> Self {
        Self(bits & !1u64)
    }

    /// Returns the raw `u64` bitmask.
    #[inline]
    #[must_use]
    pub const fn as_raw(self) -> u64 {
        self.0
    }

    /// Computes the bit position for `sig` if `1 <= sig <= 63`.
    #[inline]
    #[must_use]
    pub const fn bit_for(sig: Signal) -> Option<u64> {
        if sig.0 >= 1 && sig.0 <= 63 {
            Some(1u64 << (sig.0 as u32))
        } else {
            None
        }
    }

    /// Inserts `sig` into the set if `1 <= sig <= 63`. Out-of-range signals are ignored.
    #[inline]
    pub fn insert(&mut self, sig: Signal) {
        if let Some(bit) = Self::bit_for(sig) {
            self.0 |= bit;
        }
    }

    /// Removes `sig` from the set if present.
    #[inline]
    pub fn remove(&mut self, sig: Signal) {
        if let Some(bit) = Self::bit_for(sig) {
            self.0 &= !bit;
        }
    }

    /// Returns `true` if `sig` is present in the set.
    #[inline]
    #[must_use]
    pub const fn contains(self, sig: Signal) -> bool {
        match Self::bit_for(sig) {
            Some(bit) => (self.0 & bit) != 0,
            None => false,
        }
    }

    /// Returns `true` when no signals are set.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the union of two signal sets.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Iterates over all signals in ascending numeric order.
    #[inline]
    #[must_use]
    pub const fn iter(self) -> SignalSetIter {
        SignalSetIter { remaining: self.0 }
    }
}

/// Ascending iterator over signals in a [`SignalSet`].
#[derive(Copy, Clone, Debug)]
pub struct SignalSetIter {
    remaining: u64,
}

impl Iterator for SignalSetIter {
    type Item = Signal;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let bit = self.remaining.trailing_zeros();
        self.remaining &= self.remaining - 1;
        Some(Signal(bit as i32))
    }
}

impl IntoIterator for SignalSet {
    type Item = Signal;
    type IntoIter = SignalSetIter;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
