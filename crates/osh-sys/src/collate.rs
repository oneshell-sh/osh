//! Thread-safe `LC_COLLATE` collation (`strcoll_l`) and Schwartzian-transform sorting (`strxfrm_l`).
//!
//! All `unsafe` libc FFI for locale collation lives here so downstream crates stay
//! `#![forbid(unsafe_code)]`.

use std::cmp::Ordering;
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::ptr;
#[cfg(unix)]
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(unix)]
unsafe extern "C" {
    /// POSIX.1-2008 thread-safe locale collation (`<string.h>`).
    fn strcoll_l(
        s1: *const libc::c_char,
        s2: *const libc::c_char,
        locale: libc::locale_t,
    ) -> libc::c_int;
    /// POSIX.1-2008 thread-safe collation sort-key transform (`<string.h>`).
    fn strxfrm_l(
        dest: *mut libc::c_char,
        src: *const libc::c_char,
        n: libc::size_t,
        locale: libc::locale_t,
    ) -> libc::size_t;
}

/// Minimum slice length above which [`CollateLocale::sort_by_bytes`] uses `strxfrm_l`.
#[cfg(unix)]
const STRXFRM_THRESHOLD: usize = 8;

#[cfg(unix)]
#[derive(Debug)]
struct OwnedLocale(libc::locale_t);

// SAFETY: A POSIX `locale_t` returned by `newlocale(3)` is owned exclusively by this handle
// and can be safely transferred across threads until freed in `Drop`.
#[cfg(unix)]
unsafe impl Send for OwnedLocale {}
// SAFETY: A POSIX `locale_t` is never mutated after creation; `strcoll_l(3)` and `strxfrm_l(3)`
// are mandated MT-Safe by POSIX.1-2008 for concurrent readers.
#[cfg(unix)]
unsafe impl Sync for OwnedLocale {}

#[cfg(unix)]
impl Drop for OwnedLocale {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null `locale_t` owned exclusively by this `OwnedLocale`
        // and created by `libc::newlocale`, freed exactly once here.
        unsafe {
            libc::freelocale(self.0);
        }
    }
}

#[cfg(unix)]
type LocaleCache = OnceLock<Mutex<Option<(Vec<u8>, Arc<OwnedLocale>)>>>;

#[cfg(unix)]
fn cached_collate_locale(name: &[u8]) -> Option<Arc<OwnedLocale>> {
    static CACHE: LocaleCache = OnceLock::new();
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cell.lock()
        && let Some((ref cached_name, ref handle)) = *guard
        && cached_name.as_slice() == name
    {
        return Some(Arc::clone(handle));
    }
    let c_name = CString::new(name).ok()?;
    // SAFETY: `c_name` is a valid NUL-terminated C string; `null_mut()` requests a fresh
    // locale object from `newlocale(3)` with `LC_COLLATE_MASK`. Null return means the
    // locale is unavailable and is handled safely below.
    let raw = unsafe { libc::newlocale(libc::LC_COLLATE_MASK, c_name.as_ptr(), ptr::null_mut()) };
    if raw.is_null() {
        return None;
    }
    let handle = Arc::new(OwnedLocale(raw));
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((name.to_vec(), Arc::clone(&handle)));
    }
    Some(handle)
}

/// Thread-safe handle to a POSIX `LC_COLLATE` locale for `strcoll_l` / `strxfrm_l` sorting.
///
/// Uses a zero-FFI byte-order fast path for `"C"`, `"POSIX"`, empty, unavailable locales,
/// and Linux `"C.UTF-8"` / `"C.utf8"`.
#[derive(Clone, Debug)]
pub struct CollateLocale {
    #[cfg(unix)]
    raw: Option<Arc<OwnedLocale>>,
}

impl CollateLocale {
    /// Creates a collation handle for `locale` (e.g. `Some(b"en_US.UTF-8")`).
    ///
    /// Falls back to raw byte order for `None`, `""`, `"C"`, `"POSIX"`, Linux `"C.UTF-8"`,
    /// interior-NUL names, or locales not installed on the host.
    #[must_use]
    pub fn new(locale: Option<&[u8]>) -> Self {
        #[cfg(unix)]
        {
            let Some(name) = locale else {
                return Self { raw: None };
            };
            let is_byte_order = name.is_empty()
                || name == b"C"
                || name == b"POSIX"
                || (cfg!(target_os = "linux") && (name == b"C.UTF-8" || name == b"C.utf8"));
            if is_byte_order {
                return Self { raw: None };
            }
            Self {
                raw: cached_collate_locale(name),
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
            let Some(ref loc) = self.raw else {
                return a.cmp(b);
            };
            if !a.contains(&0) && !b.contains(&0) {
                return strcoll_nul_free(loc.0, a, b);
            }
            let mut ia = a.split(|&x| x == 0);
            let mut ib = b.split(|&x| x == 0);
            loop {
                match (ia.next(), ib.next()) {
                    (Some(sa), Some(sb)) => {
                        let ord = strcoll_nul_free(loc.0, sa, sb);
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

    /// Stably sorts `slice` in ascending `LC_COLLATE` order using `strxfrm_l` keys when worthwhile.
    pub fn sort_by_bytes<T>(&self, slice: &mut [T], key_of: impl Fn(&T) -> &[u8]) {
        self.sort_by_bytes_dir(slice, key_of, false);
    }

    /// Stably sorts `slice` in descending `LC_COLLATE` order using `strxfrm_l` keys when worthwhile.
    pub fn sort_by_bytes_desc<T>(&self, slice: &mut [T], key_of: impl Fn(&T) -> &[u8]) {
        self.sort_by_bytes_dir(slice, key_of, true);
    }

    fn sort_by_bytes_dir<T>(
        &self,
        slice: &mut [T],
        key_of: impl Fn(&T) -> &[u8],
        descending: bool,
    ) {
        if slice.len() <= 1 {
            return;
        }
        if self.is_byte_order() {
            if descending {
                slice.sort_by(|a, b| key_of(b).cmp(key_of(a)));
            } else {
                slice.sort_by(|a, b| key_of(a).cmp(key_of(b)));
            }
            return;
        }
        #[cfg(unix)]
        if slice.len() >= STRXFRM_THRESHOLD
            && let Some(ref loc) = self.raw
            && try_sort_strxfrm(loc.0, slice, &key_of, descending)
        {
            return;
        }
        if descending {
            slice.sort_by(|a, b| self.cmp_bytes(key_of(b), key_of(a)));
        } else {
            slice.sort_by(|a, b| self.cmp_bytes(key_of(a), key_of(b)));
        }
    }
}

#[cfg(unix)]
fn try_sort_strxfrm<T>(
    loc: libc::locale_t,
    slice: &mut [T],
    key_of: &impl Fn(&T) -> &[u8],
    descending: bool,
) -> bool {
    let mut keys_buf: Vec<u8> = Vec::with_capacity(slice.len().saturating_mul(32));
    let mut indices: Vec<(u32, u32, usize)> = Vec::with_capacity(slice.len());
    let mut src_buf: Vec<u8> = Vec::new();

    for (orig_idx, item) in slice.iter().enumerate() {
        let s = key_of(item);
        if s.contains(&0) || (!s.is_ascii() && std::str::from_utf8(s).is_err()) {
            return false;
        }
        src_buf.clear();
        src_buf.extend_from_slice(s);
        src_buf.push(0);

        let start = keys_buf.len();
        let avail = s.len().saturating_mul(8).saturating_add(16);
        let Some(end) = start.checked_add(avail) else {
            return false;
        };
        keys_buf.resize(end, 0);
        // SAFETY: `errno_ptr()` returns a valid pointer to the calling thread's `errno`.
        unsafe {
            *crate::signal::errno_ptr() = 0;
        }
        // SAFETY: `keys_buf[start..]` has `avail` writable bytes and `src_buf` is NUL-terminated;
        // `loc` is a valid `locale_t` owned by the caller's `Arc<OwnedLocale>`.
        let written = unsafe {
            strxfrm_l(
                keys_buf[start..].as_mut_ptr().cast::<libc::c_char>(),
                src_buf.as_ptr().cast::<libc::c_char>(),
                avail,
                loc,
            )
        };
        // SAFETY: `errno_ptr()` returns a valid pointer to the calling thread's `errno`.
        let err = unsafe { *crate::signal::errno_ptr() };
        if written == usize::MAX || err != 0 {
            return false;
        }
        let final_len = if written >= avail {
            let Some(retry_cap) = written.checked_add(1) else {
                return false;
            };
            let Some(retry_end) = start.checked_add(retry_cap) else {
                return false;
            };
            keys_buf.resize(retry_end, 0);
            // SAFETY: `errno_ptr()` returns a valid pointer to the calling thread's `errno`.
            unsafe {
                *crate::signal::errno_ptr() = 0;
            }
            // SAFETY: `keys_buf[start..]` has `retry_cap = written + 1` writable bytes,
            // `src_buf` is NUL-terminated, and `loc` is valid.
            let retry = unsafe {
                strxfrm_l(
                    keys_buf[start..].as_mut_ptr().cast::<libc::c_char>(),
                    src_buf.as_ptr().cast::<libc::c_char>(),
                    retry_cap,
                    loc,
                )
            };
            // SAFETY: `errno_ptr()` returns a valid pointer to the calling thread's `errno`.
            let retry_err = unsafe { *crate::signal::errno_ptr() };
            if retry == usize::MAX || retry >= retry_cap || retry_err != 0 {
                return false;
            }
            retry
        } else {
            written
        };
        keys_buf.truncate(start + final_len);
        let (Ok(start_u32), Ok(len_u32)) = (u32::try_from(start), u32::try_from(final_len)) else {
            return false;
        };
        indices.push((start_u32, len_u32, orig_idx));
    }

    indices.sort_by(|&(s1, l1, _), &(s2, l2, _)| {
        let k1 = &keys_buf[s1 as usize..(s1 + l1) as usize];
        let k2 = &keys_buf[s2 as usize..(s2 + l2) as usize];
        if descending { k2.cmp(k1) } else { k1.cmp(k2) }
    });

    let mut dest = vec![0usize; slice.len()];
    for (sorted_pos, &(_, _, orig_idx)) in indices.iter().enumerate() {
        dest[orig_idx] = sorted_pos;
    }
    for i in 0..dest.len() {
        while dest[i] != i {
            let target = dest[i];
            slice.swap(i, target);
            dest.swap(i, target);
        }
    }
    true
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

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::CollateLocale;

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
        #[cfg(target_os = "linux")]
        for loc in [Some(b"C.UTF-8".as_slice()), Some(b"C.utf8")] {
            let col = CollateLocale::new(loc);
            assert!(col.is_byte_order(), "expected fast path for {loc:?}");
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
    fn sort_by_bytes_matches_cmp_bytes_and_preserves_ties() {
        let col = CollateLocale::new(Some(b"en_US.UTF-8"));
        let mut base: Vec<(Vec<u8>, usize)> = vec![
            b"_git".to_vec(),
            b"git".to_vec(),
            b"Git".to_vec(),
            b"a".to_vec(),
            b"A".to_vec(),
            b"b".to_vec(),
            b"B".to_vec(),
            b"_a".to_vec(),
            b"-a".to_vec(),
            b".a".to_vec(),
            b"a-b".to_vec(),
            b"ab".to_vec(),
            b"a_b".to_vec(),
            b"10".to_vec(),
            b"2".to_vec(),
            "café".as_bytes().to_vec(),
            b"cafe".to_vec(),
            "中文".as_bytes().to_vec(),
            vec![0xff],
            vec![0x80],
            vec![b'a', 0xff, b'b'],
            vec![b'a', 0x80, b'b'],
            vec![],
            vec![b'a'; 320],
            {
                let mut v = vec![b'a'; 319];
                v.push(b'b');
                v
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(i, s)| (s, i))
        .collect();
        for i in 0..45usize {
            base.push((format!("item_{i:02}_Z").into_bytes(), 100 + i));
        }
        base.push((b"dup".to_vec(), 201));
        base.push((b"dup".to_vec(), 202));

        let mut expected_asc = base.clone();
        expected_asc.sort_by(|a, b| col.cmp_bytes(&a.0, &b.0));
        let mut actual_asc = base.clone();
        col.sort_by_bytes(&mut actual_asc, |x| &x.0);
        assert_eq!(actual_asc, expected_asc);

        let mut expected_desc = base.clone();
        expected_desc.sort_by(|a, b| col.cmp_bytes(&b.0, &a.0));
        let mut actual_desc = base.clone();
        col.sort_by_bytes_desc(&mut actual_desc, |x| &x.0);
        assert_eq!(actual_desc, expected_desc);

        // Valid ASCII/UTF-8 fast path (`strxfrm_l`) parity
        let valid_only: Vec<(Vec<u8>, usize)> = base
            .into_iter()
            .filter(|(s, _)| std::str::from_utf8(s).is_ok())
            .collect();
        let mut expected_valid_asc = valid_only.clone();
        expected_valid_asc.sort_by(|a, b| col.cmp_bytes(&a.0, &b.0));
        let mut actual_valid_asc = valid_only.clone();
        col.sort_by_bytes(&mut actual_valid_asc, |x| &x.0);
        assert_eq!(actual_valid_asc, expected_valid_asc);

        let mut expected_valid_desc = valid_only.clone();
        expected_valid_desc.sort_by(|a, b| col.cmp_bytes(&b.0, &a.0));
        let mut actual_valid_desc = valid_only;
        col.sort_by_bytes_desc(&mut actual_valid_desc, |x| &x.0);
        assert_eq!(actual_valid_desc, expected_valid_desc);

        // Embedded NUL fallback parity
        let mut with_nul: Vec<Vec<u8>> = (0..12u8).rev().map(|i| vec![b'a', 0, b'a' + i]).collect();
        let mut expected_nul = with_nul.clone();
        expected_nul.sort_by(|a, b| col.cmp_bytes(a, b));
        col.sort_by_bytes(&mut with_nul, Vec::as_slice);
        assert_eq!(with_nul, expected_nul);
    }
}
