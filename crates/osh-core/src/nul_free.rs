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

    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    #[inline]
    #[must_use]
    pub fn as_c_bytes(&self) -> &[u8] {
        self.0.as_bytes_with_nul()
    }

    #[inline]
    #[must_use]
    pub fn as_c_str(&self) -> &CStr {
        self.0.as_c_str()
    }

    #[inline]
    #[must_use]
    pub fn into_c_string(self) -> CString {
        self.0
    }

    #[inline]
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0.into_bytes()
    }

    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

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

macro_rules! impl_try_from_nfb {
    ($($t:ty => |$v:ident| $conv:expr),* $(,)?) => {
        $(impl TryFrom<$t> for NulFreeBytes {
            type Error = NulByteError;
            fn try_from($v: $t) -> Result<Self, Self::Error> {
                Self::new($conv)
            }
        })*
    };
}

impl_try_from_nfb! {
    &[u8] => |v| v,
    &str => |v| v,
    Vec<u8> => |v| v,
    &SmallBytes => |v| v.as_bytes(),
}

impl core::str::FromStr for NulFreeBytes {
    type Err = NulByteError;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}
