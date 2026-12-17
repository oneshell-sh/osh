//! Thread-safe `LC_COLLATE` collation (`strcoll_l`) and local civil time (`localtime_r`).
//!
//! All `unsafe` libc FFI for locale collation and local time conversion lives in this module
//! so downstream crates remain `#![forbid(unsafe_code)]`.

use std::cmp::Ordering;
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::ptr;

#[cfg(unix)]
unsafe extern "C" {
    /// POSIX.1-2008 thread-safe locale collation (`<string.h>`).
    fn strcoll_l(
        s1: *const libc::c_char,
        s2: *const libc::c_char,
        locale: libc::locale_t,
    ) -> libc::c_int;
}

/// Thread-safe RAII handle to a POSIX `LC_COLLATE` locale for `strcoll_l` sorting.
///
/// Uses a zero-FFI byte-order fast path for `"C"`, `"POSIX"`, empty, or unavailable locales.
#[derive(Debug)]
pub struct CollateLocale {
    #[cfg(unix)]
    raw: Option<libc::locale_t>,
}

// SAFETY: A POSIX `locale_t` returned by `newlocale(3)` is owned exclusively by this handle
// and can be safely transferred across threads until freed in `Drop`.
#[cfg(unix)]
unsafe impl Send for CollateLocale {}
// SAFETY: A POSIX `locale_t` is never mutated after creation and `strcoll_l(3)` is mandated
// MT-Safe by POSIX.1-2008 for concurrent readers.
#[cfg(unix)]
unsafe impl Sync for CollateLocale {}

impl CollateLocale {
    /// Creates a collation handle for `locale` (e.g. `Some(b"en_US.UTF-8")`).
    ///
    /// Falls back to raw byte order for `None`, `""`, `"C"`, `"POSIX"`, interior-NUL names,
    /// or locales not installed on the host.
    #[must_use]
    pub fn new(locale: Option<&[u8]>) -> Self {
        #[cfg(unix)]
        {
            let Some(name) = locale else {
                return Self { raw: None };
            };
            if name.is_empty() || name == b"C" || name == b"POSIX" {
                return Self { raw: None };
            }
            let Ok(c_name) = CString::new(name) else {
                return Self { raw: None };
            };
            // SAFETY: `c_name` is a valid NUL-terminated C string; `null_mut()` requests a fresh
            // locale object from `newlocale(3)` with `LC_COLLATE_MASK`. Null return means the
            // locale is unavailable and is handled safely below.
            let handle =
                unsafe { libc::newlocale(libc::LC_COLLATE_MASK, c_name.as_ptr(), ptr::null_mut()) };
            if handle.is_null() {
                Self { raw: None }
            } else {
                Self { raw: Some(handle) }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = locale;
            Self {}
        }
    }

    /// Returns `true` when this handle uses the zero-FFI raw byte-order fast path.
    #[must_use]
    pub const fn is_byte_order(&self) -> bool {
        #[cfg(unix)]
        {
            self.raw.is_none()
        }
        #[cfg(not(unix))]
        {
            true
        }
    }

    /// Compares two arbitrary byte slices (including slices with embedded NUL bytes)
    /// under this locale's `LC_COLLATE` ordering.
    #[must_use]
    pub fn cmp_bytes(&self, a: &[u8], b: &[u8]) -> Ordering {
        #[cfg(unix)]
        {
            let Some(loc) = self.raw else {
                return a.cmp(b);
            };
            if !a.contains(&0) && !b.contains(&0) {
                return strcoll_nul_free(loc, a, b);
            }
            let mut ia = a.split(|&x| x == 0);
            let mut ib = b.split(|&x| x == 0);
            loop {
                match (ia.next(), ib.next()) {
                    (Some(sa), Some(sb)) => {
                        let ord = strcoll_nul_free(loc, sa, sb);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    (Some(_), None) => return Ordering::Greater,
                    (None, Some(_)) => return Ordering::Less,
                    (None, None) => return Ordering::Equal,
                }
            }
        }
        #[cfg(not(unix))]
        {
            a.cmp(b)
        }
    }
}

#[cfg(unix)]
impl Drop for CollateLocale {
    fn drop(&mut self) {
        if let Some(loc) = self.raw.take() {
            // SAFETY: `loc` is a non-null `locale_t` owned exclusively by `self` and created
            // by `libc::newlocale`, freed exactly once here.
            unsafe {
                libc::freelocale(loc);
            }
        }
    }
}

#[cfg(unix)]
fn strcoll_nul_free(loc: libc::locale_t, a: &[u8], b: &[u8]) -> Ordering {
    const STACK_CAP: usize = 256;
    if a.len() < STACK_CAP && b.len() < STACK_CAP {
        let mut buf_a = [0u8; STACK_CAP];
        let mut buf_b = [0u8; STACK_CAP];
        buf_a[..a.len()].copy_from_slice(a);
        buf_b[..b.len()].copy_from_slice(b);
        // SAFETY: `buf_a` and `buf_b` are NUL-terminated (indices `a.len()` / `b.len()` are 0)
        // and live across the call; `loc` is a valid `locale_t`.
        let cmp = unsafe {
            strcoll_l(
                buf_a.as_ptr().cast::<libc::c_char>(),
                buf_b.as_ptr().cast::<libc::c_char>(),
                loc,
            )
        };
        return cmp.cmp(&0);
    }
    let mut vec_a = Vec::with_capacity(a.len() + 1);
    vec_a.extend_from_slice(a);
    vec_a.push(0);
    let mut vec_b = Vec::with_capacity(b.len() + 1);
    vec_b.extend_from_slice(b);
    vec_b.push(0);
    // SAFETY: `vec_a` and `vec_b` are NUL-terminated and live across the call; `loc` is valid.
    let cmp = unsafe {
        strcoll_l(
            vec_a.as_ptr().cast::<libc::c_char>(),
            vec_b.as_ptr().cast::<libc::c_char>(),
            loc,
        )
    };
    cmp.cmp(&0)
}

/// Broken-down local civil date and time returned by [`local_civil_time`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct LocalCivilTime {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    /// Day of week (`0` = Sunday .. `6` = Saturday).
    pub wday: u32,
    pub hour: u32,
    pub min: u32,
    pub sec: u32,
}

/// Converts a Unix timestamp (seconds since epoch) to local civil time via thread-safe `localtime_r`.
#[must_use]
pub fn local_civil_time(unix_secs: i64) -> Option<LocalCivilTime> {
    #[cfg(unix)]
    {
        let t = libc::time_t::try_from(unix_secs).ok()?;
        // SAFETY: `libc::tm` is a plain C struct of integer/pointer fields; zero-initialization
        // before passing to `localtime_r` is standard and sound.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: `&t` and `&mut tm` are valid pointers for the duration of `localtime_r`.
        let res = unsafe { libc::localtime_r(&t, &mut tm) };
        if res.is_null() {
            return None;
        }
        Some(LocalCivilTime {
            year: i64::from(tm.tm_year) + 1900,
            month: u32::try_from(tm.tm_mon + 1).ok()?,
            day: u32::try_from(tm.tm_mday).ok()?,
            wday: u32::try_from(tm.tm_wday).ok()? % 7,
            hour: u32::try_from(tm.tm_hour).ok()?,
            min: u32::try_from(tm.tm_min).ok()?,
            sec: u32::try_from(tm.tm_sec).ok()?,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = unix_secs;
        None
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::{CollateLocale, local_civil_time};

    #[test]
    fn c_posix_and_empty_use_byte_order_fast_path() {
        for loc in [
            None,
            Some(b"".as_slice()),
            Some(b"C"),
            Some(b"POSIX"),
            Some(b"nonexistent_locale_xyz"),
            Some(b"en_US\0UTF-8"),
        ] {
            let col = CollateLocale::new(loc);
            assert!(col.is_byte_order(), "expected fast path for {loc:?}");
            assert_eq!(col.cmp_bytes(b"x0", b"x_"), Ordering::Less);
            assert_eq!(col.cmp_bytes(b"A", b"a"), Ordering::Less);
        }
    }

    #[test]
    fn embedded_nul_and_long_strings_never_truncate_or_panic() {
        let col = CollateLocale::new(Some(b"en_US.UTF-8"));
        assert_eq!(col.cmp_bytes(b"a\0b", b"a\0c"), Ordering::Less);
        assert_eq!(col.cmp_bytes(b"a\0", b"a"), Ordering::Greater);
        assert_eq!(col.cmp_bytes(b"a\0b", b"a\0b"), Ordering::Equal);

        let mut long_a = vec![b'a'; 400];
        let mut long_b = vec![b'a'; 400];
        long_a.push(b'b');
        long_b.push(b'c');
        assert_eq!(col.cmp_bytes(&long_a, &long_b), Ordering::Less);
    }

    #[test]
    fn en_us_utf8_collation_and_multithreaded_strcoll_l() {
        let col = CollateLocale::new(Some(b"en_US.UTF-8"));
        if col.is_byte_order() {
            // Host lacks en_US.UTF-8 locale; fallback verified above.
            return;
        }
        assert_eq!(col.cmp_bytes(b"x_", b"x0"), Ordering::Less);
        assert_eq!(col.cmp_bytes(b"a", b"B"), Ordering::Less);

        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..64 {
                        assert_eq!(col.cmp_bytes(b"x_", b"x0"), Ordering::Less);
                        assert_eq!(col.cmp_bytes(b"x0", b"xa"), Ordering::Less);
                        assert_eq!(col.cmp_bytes(b"a\0x_", b"a\0x0"), Ordering::Less);
                    }
                });
            }
        });
    }

    #[test]
    fn local_civil_time_returns_valid_fields() {
        let ct = local_civil_time(1_700_000_000).expect("valid unix timestamp");
        assert!(ct.year >= 2023);
        assert!((1..=12).contains(&ct.month));
        assert!((1..=31).contains(&ct.day));
        assert!(ct.wday < 7);
        assert!(ct.hour < 24);
        assert!(ct.min < 60);
        assert!(ct.sec <= 60);
    }
}
