use std::error::Error;
use std::fmt;

use rustc_hash::FxHashMap;

use crate::bytes::SmallBytes;

/// Interned identifier valid within one [`Interner`] instance.
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct Symbol(pub u32);

impl Symbol {
    /// Returns the raw dense symbol index.
    #[inline]
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

/// Error returned when constructing an [`Fd`] from a negative file descriptor number.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct InvalidFdError {
    raw: i32,
}

impl InvalidFdError {
    /// Returns the rejected raw file descriptor integer.
    #[inline]
    #[must_use]
    pub const fn raw(self) -> i32 {
        self.raw
    }
}

impl fmt::Display for InvalidFdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid negative file descriptor: {}", self.raw)
    }
}

impl Error for InvalidFdError {}

/// Non-negative POSIX file descriptor (`0..=i32::MAX`).
///
/// # Examples
///
/// ```
/// use osh_core::Fd;
///
/// assert_eq!(Fd::STDIN.as_raw(), 0);
/// assert_eq!(Fd::STDOUT.as_raw(), 1);
/// assert_eq!(Fd::STDERR.as_raw(), 2);
/// assert_eq!(Fd::new(3).unwrap().as_raw(), 3);
/// assert!(Fd::new(-1).is_err());
/// ```
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct Fd(u32);

impl Fd {
    /// Standard input (FD 0).
    pub const STDIN: Self = Self(0);
    /// Standard output (FD 1).
    pub const STDOUT: Self = Self(1);
    /// Standard error (FD 2).
    pub const STDERR: Self = Self(2);

    /// Constructs an [`Fd`] from a raw POSIX descriptor, rejecting negative values.
    #[inline]
    pub fn new(raw: i32) -> Result<Self, InvalidFdError> {
        u32::try_from(raw)
            .map(Self)
            .map_err(|_| InvalidFdError { raw })
    }

    /// Returns the raw `i32` file descriptor suitable for POSIX syscalls.
    #[inline]
    #[must_use]
    pub const fn as_raw(self) -> i32 {
        self.0 as i32
    }

    /// Returns the descriptor as a `u32`.
    #[inline]
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl TryFrom<i32> for Fd {
    type Error = InvalidFdError;

    #[inline]
    fn try_from(raw: i32) -> Result<Self, Self::Error> {
        Self::new(raw)
    }
}

impl fmt::Display for Fd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Shell command exit status (`$?`).
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    Default,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct ExitStatus(pub i32);

impl ExitStatus {
    /// Successful command termination (`0`).
    pub const SUCCESS: Self = Self(0);
    /// Generic non-zero failure (`1`).
    pub const FAILURE: Self = Self(1);
    /// Shell builtin or syntax misuse (`2`).
    pub const MISUSE: Self = Self(2);
    /// Command found but not executable (`126`).
    pub const NOT_EXECUTABLE: Self = Self(126);
    /// Command not found (`127`).
    pub const NOT_FOUND: Self = Self(127);

    /// Encodes signal termination using POSIX/Zsh `128 + signo` convention.
    #[inline]
    #[must_use]
    pub const fn from_signal(sig: Signal) -> Self {
        Self(128_i32.saturating_add(sig.0))
    }

    /// Returns `true` iff the exit status is zero.
    #[inline]
    #[must_use]
    pub const fn is_success(self) -> bool {
        self.0 == 0
    }

    /// Returns the raw integer status code.
    #[inline]
    #[must_use]
    pub const fn code(self) -> i32 {
        self.0
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// POSIX process identifier.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
#[repr(transparent)]
pub struct Pid(pub i32);

/// POSIX process group identifier.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
#[repr(transparent)]
pub struct Pgid(pub i32);

/// Shell job table identifier.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
#[repr(transparent)]
pub struct JobId(pub u32);

/// POSIX signal number.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
#[repr(transparent)]
pub struct Signal(pub i32);

/// Identifier for a parsed source buffer (file, `-c` string, `eval`, or prompt line).
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct SourceId(pub u32);

/// Half-open byte range `[start, end)` within a [`SourceId`].
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub struct Span {
    pub source: SourceId,
    pub start: u32,
    pub end: u32,
}

impl Span {
    /// Constructs a span from source ID and half-open byte offsets.
    #[inline]
    #[must_use]
    pub const fn new(source: SourceId, start: u32, end: u32) -> Self {
        Self { source, start, end }
    }

    /// Returns the span byte length (`0` if `end <= start`).
    #[inline]
    #[must_use]
    pub const fn len(self) -> u32 {
        self.end.saturating_sub(self.start)
    }

    /// Returns `true` if the span covers zero bytes.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.end <= self.start
    }
}

/// Instantiable byte-slice interner mapping [`SmallBytes`] to dense [`Symbol`] IDs.
///
/// Holds no process-global state so independent shell instances and parallel tests
/// never contend or leak symbols across instances.
///
/// # Examples
///
/// ```
/// use osh_core::Interner;
///
/// let mut interner = Interner::new();
/// let a = interner.intern_str("PATH");
/// let b = interner.intern(b"PATH");
/// assert_eq!(a, b);
/// assert_eq!(interner.resolve(a), b"PATH");
/// ```
#[derive(Clone, Default, Debug)]
pub struct Interner {
    map: FxHashMap<SmallBytes, Symbol>,
    entries: Vec<SmallBytes>,
}

impl Interner {
    /// Creates an empty interner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty interner with pre-allocated capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: FxHashMap::with_capacity_and_hasher(capacity, Default::default()),
            entries: Vec::with_capacity(capacity),
        }
    }

    /// Reserves capacity for at least `additional` more distinct symbols.
    pub fn reserve(&mut self, additional: usize) {
        self.map.reserve(additional);
        self.entries.reserve(additional);
    }

    /// Interns `bytes`, returning its existing [`Symbol`] or assigning a new dense ID.
    pub fn intern(&mut self, bytes: &[u8]) -> Symbol {
        if let Some(&sym) = self.map.get(bytes) {
            return sym;
        }
        let idx = u32::try_from(self.entries.len()).expect("interner exceeded u32::MAX symbols");
        let sym = Symbol(idx);
        let owned = SmallBytes::from_slice(bytes);
        self.entries.push(owned.clone());
        self.map.insert(owned, sym);
        sym
    }

    /// Interns a UTF-8 string slice.
    #[inline]
    pub fn intern_str(&mut self, s: &str) -> Symbol {
        self.intern(s.as_bytes())
    }

    /// Looks up `bytes` without inserting if absent.
    #[inline]
    #[must_use]
    pub fn lookup(&self, bytes: &[u8]) -> Option<Symbol> {
        self.map.get(bytes).copied()
    }

    /// Resolves `sym` back to its byte slice.
    ///
    /// # Panics
    ///
    /// Panics if `sym` was not allocated by this `Interner`.
    #[inline]
    #[must_use]
    pub fn resolve(&self, sym: Symbol) -> &[u8] {
        self.resolve_small(sym).as_bytes()
    }

    /// Resolves `sym` back to its stored [`SmallBytes`].
    ///
    /// # Panics
    ///
    /// Panics if `sym` was not allocated by this `Interner`.
    #[inline]
    #[must_use]
    pub fn resolve_small(&self, sym: Symbol) -> &SmallBytes {
        &self.entries[sym.0 as usize]
    }

    /// Resolves `sym` if it exists in this interner, returning `None` otherwise.
    #[inline]
    #[must_use]
    pub fn try_resolve(&self, sym: Symbol) -> Option<&[u8]> {
        self.entries.get(sym.0 as usize).map(SmallBytes::as_bytes)
    }

    /// Returns the number of distinct interned byte strings.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no byte strings have been interned.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interner_idempotence_and_non_utf8_bytes() {
        let mut interner = Interner::new();
        assert!(interner.is_empty());
        assert_eq!(interner.len(), 0);

        let s1 = interner.intern_str("ZSH_VERSION");
        let s2 = interner.intern(b"ZSH_VERSION");
        assert_eq!(s1, s2);
        assert_eq!(interner.len(), 1);
        assert!(!interner.is_empty());
        assert_eq!(interner.resolve(s1), b"ZSH_VERSION");
        assert_eq!(interner.resolve_small(s1), "ZSH_VERSION");
        assert_eq!(interner.lookup(b"ZSH_VERSION"), Some(s1));
        assert_eq!(interner.lookup(b"MISSING"), None);

        let raw = b"\xff\xfe\x00non_utf8_symbol_longer_than_22_bytes_\x80";
        let s3 = interner.intern(raw);
        let s4 = interner.intern(raw);
        assert_eq!(s3, s4);
        assert_ne!(s1, s3);
        assert_eq!(interner.len(), 2);
        assert_eq!(interner.resolve(s3), raw);
        assert_eq!(interner.resolve_small(s3).as_bytes(), raw);
        assert!(!interner.resolve_small(s3).is_inline());

        // Independent instances do not share state.
        let mut other = Interner::new();
        let other_sym = other.intern(raw);
        assert_eq!(other_sym, Symbol(0));
        assert_eq!(other.try_resolve(Symbol(1)), None);
    }

    #[test]
    fn interner_reserve_preallocates_for_bulk_intern() {
        let mut interner = Interner::new();
        interner.reserve(0);
        interner.reserve(64);
        assert!(interner.entries.capacity() >= 64);
        assert!(interner.map.capacity() >= 64);

        let mut syms = Vec::with_capacity(64);
        for i in 0..64 {
            let name = format!("sym_{i}");
            syms.push(interner.intern_str(&name));
        }
        assert_eq!(interner.len(), 64);
        for (i, sym) in syms.iter().enumerate() {
            let name = format!("sym_{i}");
            assert_eq!(interner.intern_str(&name), *sym);
            assert_eq!(interner.resolve(*sym), name.as_bytes());
        }
    }

    #[test]
    fn branded_ids_and_checked_fd() {
        assert_eq!(Fd::STDIN.as_raw(), 0);
        assert_eq!(Fd::STDOUT.as_raw(), 1);
        assert_eq!(Fd::STDERR.as_raw(), 2);
        assert_eq!(Fd::new(0), Ok(Fd::STDIN));
        assert_eq!(Fd::new(42).unwrap().as_raw(), 42);
        assert_eq!(Fd::try_from(7).unwrap().as_u32(), 7);

        let err = Fd::new(-1).unwrap_err();
        assert_eq!(err.raw(), -1);
        assert!(err.to_string().contains("-1"));

        assert!(ExitStatus::SUCCESS.is_success());
        assert!(!ExitStatus::FAILURE.is_success());
        assert_eq!(ExitStatus::MISUSE.code(), 2);
        assert_eq!(ExitStatus::NOT_EXECUTABLE.code(), 126);
        assert_eq!(ExitStatus::NOT_FOUND.code(), 127);
        assert_eq!(ExitStatus::from_signal(Signal(2)), ExitStatus(130));
        assert_eq!(ExitStatus::default(), ExitStatus::SUCCESS);

        let span = Span::new(SourceId(3), 10, 25);
        assert_eq!(span.len(), 15);
        assert!(!span.is_empty());
        assert!(Span::new(SourceId(3), 10, 10).is_empty());

        assert_ne!(Pid(1), Pid(2));
        assert_ne!(Pgid(1), Pgid(2));
        assert_ne!(JobId(1), JobId(2));
    }
}
