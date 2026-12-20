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
    /// POSIX.1-2008 thread-safe `nl_langinfo_l` (`<langinfo.h>`).
    fn nl_langinfo_l(item: libc::nl_item, locale: libc::locale_t) -> *const libc::c_char;
    /// POSIX.1-2008 thread-safe `strftime_l` (`<time.h>`).
    fn strftime_l(
        s: *mut libc::c_char,
        max: libc::size_t,
        format: *const libc::c_char,
        tm: *const libc::tm,
        locale: libc::locale_t,
    ) -> libc::size_t;
    /// POSIX `tzset` (`<time.h>`).
    fn tzset();
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn iconv_open(tocode: *const libc::c_char, fromcode: *const libc::c_char) -> *mut libc::c_void;
    fn iconv(
        cd: *mut libc::c_void,
        inbuf: *mut *mut libc::c_char,
        inbytesleft: *mut libc::size_t,
        outbuf: *mut *mut libc::c_char,
        outbytesleft: *mut libc::size_t,
    ) -> libc::size_t;
    fn iconv_close(cd: *mut libc::c_void) -> libc::c_int;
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
        // SAFETY: `libc::tm` is a C POD struct; zero-initialization before `localtime_r` is standard.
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

/// Encodes a 32-bit Unicode scalar value as UTF-8 (1..6 bytes per Bash `u32toutf8`),
/// returning empty for `>= 0x8000_0000`.
#[must_use]
pub fn u32_to_utf8_bytes(wc: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(6);
    if wc < 0x80 {
        out.push(wc as u8);
    } else if wc < 0x800 {
        out.push(((wc >> 6) | 0xc0) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x1_0000 {
        out.push(((wc >> 12) | 0xe0) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x20_0000 {
        out.push(((wc >> 18) | 0xf0) as u8);
        out.push((((wc >> 12) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x0400_0000 {
        out.push(((wc >> 24) | 0xf8) as u8);
        out.push((((wc >> 18) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 12) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x8000_0000 {
        out.push(((wc >> 30) | 0xfc) as u8);
        out.push((((wc >> 24) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 18) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 12) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    }
    out
}

/// Converts a Unicode codepoint `wc` into the encoding of `lc_ctype` (falling back to UTF-8).
#[must_use]
pub fn encode_unicode_for_locale(wc: u32, lc_ctype: Option<&[u8]>) -> Vec<u8> {
    let utf8 = u32_to_utf8_bytes(wc);
    if utf8.is_empty() {
        return utf8;
    }
    #[cfg(unix)]
    if let Some(loc_name) = lc_ctype
        && !loc_name.is_empty()
        && loc_name != b"C"
        && loc_name != b"POSIX"
        && let Ok(c_name) = CString::new(loc_name)
    {
        // SAFETY: `c_name` is NUL-terminated; null base locale creates a standalone handle.
        let loc = unsafe { libc::newlocale(libc::LC_CTYPE_MASK, c_name.as_ptr(), ptr::null_mut()) };
        if !loc.is_null() {
            // SAFETY: `loc` is a valid `locale_t` and `CODESET` is a standard `nl_item`.
            let cs_ptr = unsafe { nl_langinfo_l(libc::CODESET, loc) };
            let codeset = if cs_ptr.is_null() {
                Vec::new()
            } else {
                // SAFETY: `cs_ptr` is valid and NUL-terminated while `loc` is alive.
                unsafe { std::ffi::CStr::from_ptr(cs_ptr) }
                    .to_bytes()
                    .to_vec()
            };
            // SAFETY: `loc` was created by `newlocale` above and is no longer needed.
            unsafe { libc::freelocale(loc) };

            let is_utf8_or_ascii = codeset.is_empty()
                || codeset.eq_ignore_ascii_case(b"UTF-8")
                || codeset.eq_ignore_ascii_case(b"UTF8")
                || codeset.eq_ignore_ascii_case(b"ANSI_X3.4-1968")
                || codeset.eq_ignore_ascii_case(b"US-ASCII")
                || codeset.eq_ignore_ascii_case(b"ASCII");
            if !is_utf8_or_ascii {
                if let Some(converted) = convert_utf8_to_codeset(&utf8, &codeset) {
                    return converted;
                }
                return if wc < 0x1_0000 {
                    format!("\\u{wc:04X}").into_bytes()
                } else {
                    format!("\\U{wc:08X}").into_bytes()
                };
            }
        }
    }
    utf8
}

#[cfg(target_os = "linux")]
fn convert_utf8_to_codeset(utf8: &[u8], codeset: &[u8]) -> Option<Vec<u8>> {
    let c_to = CString::new(codeset).ok()?;
    // SAFETY: `c_to` and `"UTF-8"` are valid NUL-terminated encoding names.
    let cd = unsafe { iconv_open(c_to.as_ptr(), c"UTF-8".as_ptr()) };
    let invalid = (-1isize) as *mut libc::c_void;
    if cd == invalid {
        return None;
    }
    let mut in_buf = utf8.to_vec();
    let mut in_ptr = in_buf.as_mut_ptr().cast::<libc::c_char>();
    let mut in_left = in_buf.len() as libc::size_t;
    let mut out_buf = [0u8; 32];
    let mut out_ptr = out_buf.as_mut_ptr().cast::<libc::c_char>();
    let mut out_left = out_buf.len() as libc::size_t;
    // SAFETY: Pointers and lengths describe valid writable buffers for the duration of `iconv`.
    let rc = unsafe {
        iconv(
            cd,
            &raw mut in_ptr,
            &raw mut in_left,
            &raw mut out_ptr,
            &raw mut out_left,
        )
    };
    // SAFETY: `cd` was opened by `iconv_open` above.
    unsafe { iconv_close(cd) };
    if rc == usize::MAX || in_left != 0 {
        return None;
    }
    let written = out_buf.len() - out_left;
    Some(out_buf[..written].to_vec())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn convert_utf8_to_codeset(utf8: &[u8], codeset: &[u8]) -> Option<Vec<u8>> {
    if (codeset.eq_ignore_ascii_case(b"ISO-8859-1") || codeset.eq_ignore_ascii_case(b"ISO8859-1"))
        && let Ok(s) = std::str::from_utf8(utf8)
        && let Some(ch) = s.chars().next()
        && u32::from(ch) <= 0xff
    {
        return Some(vec![ch as u8]);
    }
    None
}

/// Returns the decimal point byte for `lc_numeric` (e.g. `b','` for `de_DE.UTF-8`, `b'.'` default).
#[must_use]
pub fn locale_decimal_point(lc_numeric: Option<&[u8]>) -> u8 {
    #[cfg(unix)]
    if let Some(loc_name) = lc_numeric
        && !loc_name.is_empty()
        && loc_name != b"C"
        && loc_name != b"POSIX"
        && let Ok(c_name) = CString::new(loc_name)
    {
        // SAFETY: `c_name` is NUL-terminated.
        let loc =
            unsafe { libc::newlocale(libc::LC_NUMERIC_MASK, c_name.as_ptr(), ptr::null_mut()) };
        if !loc.is_null() {
            // SAFETY: `loc` is a valid `locale_t` and `RADIXCHAR` is a standard `nl_item`.
            let ptr_dp = unsafe { nl_langinfo_l(libc::RADIXCHAR, loc) };
            let dp = if ptr_dp.is_null() {
                b'.'
            } else {
                // SAFETY: `ptr_dp` is valid and NUL-terminated while `loc` is alive.
                unsafe { std::ffi::CStr::from_ptr(ptr_dp) }
                    .to_bytes()
                    .first()
                    .copied()
                    .unwrap_or(b'.')
            };
            // SAFETY: `loc` was created by `newlocale` above.
            unsafe { libc::freelocale(loc) };
            return dp;
        }
    }
    b'.'
}

/// Formats `unix_secs` via POSIX `localtime_r` and `strftime_l` honoring `tz` and `lc_time`.
#[must_use]
pub fn format_strftime_with_tz(
    fmt: &[u8],
    unix_secs: i64,
    tz: Option<&[u8]>,
    lc_time: Option<&[u8]>,
) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::sync::Mutex;
        static TZ_LOCK: Mutex<()> = Mutex::new(());

        let t = libc::time_t::try_from(unix_secs).ok()?;
        let c_fmt = CString::new(fmt).ok()?;
        let c_tz = tz.and_then(|b| CString::new(b).ok());

        let loc_name = lc_time.filter(|b| !b.is_empty()).unwrap_or(b"C");
        let c_loc = CString::new(loc_name).unwrap_or_else(|_| CString::from(c"C"));
        // SAFETY: `c_loc` is NUL-terminated.
        let mut loc =
            unsafe { libc::newlocale(libc::LC_TIME_MASK, c_loc.as_ptr(), ptr::null_mut()) };
        if loc.is_null() {
            // SAFETY: `"C"` is always a valid POSIX locale.
            loc = unsafe { libc::newlocale(libc::LC_TIME_MASK, c"C".as_ptr(), ptr::null_mut()) };
        }
        if loc.is_null() {
            return None;
        }

        // SAFETY: `libc::tm` is a C POD struct; zero-initialization before `localtime_r` is standard.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let result = {
            let _guard = TZ_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: `TZ_LOCK` serializes `getenv`/`setenv`/`unsetenv`/`tzset`/`localtime_r`/`strftime_l`.
            let prev_tz = unsafe {
                let p = libc::getenv(c"TZ".as_ptr());
                (!p.is_null()).then(|| std::ffi::CStr::from_ptr(p).to_owned())
            };
            // SAFETY: `c"TZ"` and `c_tz` are valid NUL-terminated C strings.
            unsafe {
                match &c_tz {
                    Some(v) => {
                        libc::setenv(c"TZ".as_ptr(), v.as_ptr(), 1);
                    }
                    None => {
                        libc::unsetenv(c"TZ".as_ptr());
                    }
                }
                tzset();
            }
            // SAFETY: `&t` and `&mut tm` are valid pointers.
            let res = unsafe { libc::localtime_r(&t, &mut tm) };
            let formatted = if res.is_null() {
                None
            } else {
                let mut cap = fmt.len().saturating_mul(4).max(128);
                loop {
                    let mut buf = vec![0u8; cap];
                    // SAFETY: `buf` has `cap` writable bytes; `c_fmt`, `tm`, and `loc` are valid.
                    let n = unsafe {
                        strftime_l(
                            buf.as_mut_ptr().cast::<libc::c_char>(),
                            buf.len(),
                            c_fmt.as_ptr(),
                            &raw const tm,
                            loc,
                        )
                    };
                    if n > 0 {
                        buf.truncate(n);
                        break Some(buf);
                    }
                    if fmt.is_empty() || cap >= 65536 {
                        break Some(Vec::new());
                    }
                    cap *= 2;
                }
            };
            // SAFETY: Restores previous `TZ` and calls `tzset`.
            unsafe {
                match &prev_tz {
                    Some(v) => {
                        libc::setenv(c"TZ".as_ptr(), v.as_ptr(), 1);
                    }
                    None => {
                        libc::unsetenv(c"TZ".as_ptr());
                    }
                }
                tzset();
            }
            formatted
        };
        // SAFETY: `loc` was created by `newlocale` above.
        unsafe { libc::freelocale(loc) };
        result
    }
    #[cfg(not(unix))]
    {
        let _ = (fmt, unix_secs, tz, lc_time);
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
