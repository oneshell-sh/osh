use std::borrow::Borrow;
use std::error::Error;
use std::ffi::{CStr, CString};
use std::fmt;
use std::hash::{Hash, Hasher};

use crate::bytes::SmallBytes;

/// Error returned when constructing [`NulFreeBytes`] from input containing an interior `0u8`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct NulByteError {
    position: usize,
}

impl NulByteError {
    /// Returns the zero-based byte index of the first embedded NUL byte.
    #[inline]
    #[must_use]
    pub const fn nul_position(&self) -> usize {
        self.position
    }
}

impl fmt::Display for NulByteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "embedded NUL byte at index {}", self.position)
    }
}

impl Error for NulByteError {}

/// Validated NUL-free byte string guaranteed safe for POSIX `open`, `execve`, and `envp`.
///
/// Internally maintains a trailing NUL terminator so both raw slices and C strings
/// are available in O(1) without reallocation.
///
/// # Examples
///
/// ```
/// use osh_core::NulFreeBytes;
///
/// let path = NulFreeBytes::new("/bin/true").expect("no interior NUL");
/// assert_eq!(path.as_bytes(), b"/bin/true");
/// assert_eq!(path.as_c_bytes(), b"/bin/true\0");
///
/// let err = NulFreeBytes::new(b"a\0b").unwrap_err();
/// assert_eq!(err.nul_position(), 1);
/// ```
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Debug)]
pub struct NulFreeBytes(CString);

impl NulFreeBytes {
    /// Validates that `bytes` contains no interior NUL (`0u8`) bytes.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, NulByteError> {
        CString::new(bytes).map(Self).map_err(|err| NulByteError {
            position: err.nul_position(),
        })
    }

    /// Returns the byte slice without the trailing NUL terminator.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    /// Returns the NUL-terminated byte slice including the trailing `0u8`.
    #[inline]
    #[must_use]
    pub fn as_c_bytes(&self) -> &[u8] {
        self.0.as_bytes_with_nul()
    }

    /// Borrows this value as a [`CStr`].
    #[inline]
    #[must_use]
    pub fn as_c_str(&self) -> &CStr {
        self.0.as_c_str()
    }

    /// Consumes this value and returns the underlying [`CString`].
    #[inline]
    #[must_use]
    pub fn into_c_string(self) -> CString {
        self.0
    }

    /// Consumes this value and returns the byte vector without the trailing NUL.
    #[inline]
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0.into_bytes()
    }

    /// Returns the byte length excluding the trailing NUL.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    /// Returns `true` if there are zero bytes before the trailing NUL.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.as_bytes().is_empty()
    }
}

impl Hash for NulFreeBytes {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

impl AsRef<[u8]> for NulFreeBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsRef<CStr> for NulFreeBytes {
    #[inline]
    fn as_ref(&self) -> &CStr {
        self.as_c_str()
    }
}

impl Borrow<[u8]> for NulFreeBytes {
    #[inline]
    fn borrow(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl TryFrom<&[u8]> for NulFreeBytes {
    type Error = NulByteError;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for NulFreeBytes {
    type Error = NulByteError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<Vec<u8>> for NulFreeBytes {
    type Error = NulByteError;

    fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&SmallBytes> for NulFreeBytes {
    type Error = NulByteError;

    fn try_from(value: &SmallBytes) -> Result<Self, Self::Error> {
        Self::new(value.as_bytes())
    }
}
