//! Unix resource limits (`getrlimit`/`setrlimit`), effective-ID execution checks, and `LC_CTYPE`
//! multibyte character decoding.

use std::ffi::{CStr, CString};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;

use osh_core::NulFreeBytes;

use crate::types::SysError;

unsafe extern "C" {
    fn nl_langinfo_l(item: libc::nl_item, locale: libc::locale_t) -> *const libc::c_char;
    fn uselocale(newloc: libc::locale_t) -> libc::locale_t;
    fn mbrlen(s: *const libc::c_char, n: libc::size_t, ps: *mut MbState) -> libc::size_t;
}

/// Opaque zero-initialized buffer large enough for `mbstate_t` across Unix platforms.
#[repr(C)]
#[derive(Copy, Clone)]
struct MbState([u64; 16]);

impl MbState {
    const fn zeroed() -> Self {
        Self([0; 16])
    }
}

/// Result of inspecting the leading bytes of a buffer as one multibyte character.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum MbStep {
    /// Complete valid character occupying `usize` bytes (`>= 1`).
    Complete(usize),
    /// Valid multibyte prefix; more input bytes are needed.
    Incomplete,
    /// Invalid byte sequence starting at byte 0.
    Invalid,
}

#[derive(Debug)]
enum CtypeMode {
    SingleByte,
    Utf8,
    Multibyte(libc::locale_t),
}

struct ThreadLocaleGuard {
    prev: libc::locale_t,
    _not_send: PhantomData<*const ()>,
}

impl ThreadLocaleGuard {
    /// Switches the calling thread's locale to `loc` until the guard is dropped.
    ///
    /// # Safety
    ///
    /// `loc` must be a valid live `locale_t` handle.
    unsafe fn enter(loc: libc::locale_t) -> Self {
        // SAFETY: Caller guarantees `loc` is valid; `uselocale` only affects the calling thread.
        let prev = unsafe { uselocale(loc) };
        Self {
            prev,
            _not_send: PhantomData,
        }
    }
}

impl Drop for ThreadLocaleGuard {
    fn drop(&mut self) {
        if !self.prev.is_null() {
            // SAFETY: `self.prev` was returned by `uselocale` on this same thread.
            unsafe {
                uselocale(self.prev);
            }
        }
    }
}

/// Thread-safe `LC_CTYPE` multibyte character classifier/stepper.
///
/// Uses zero-FFI fast paths for single-byte (`C`/`POSIX`) and UTF-8 locales, and delegates
/// stateful/multibyte encodings (such as `zh_TW.big5`, `ja_JP.eucJP`, `zh_CN.gb18030`) to POSIX
/// `newlocale(LC_CTYPE_MASK)` + thread-local `uselocale`/`mbrlen`.
#[derive(Debug)]
pub struct CtypeLocale {
    mode: CtypeMode,
}

// SAFETY: A `locale_t` created by `newlocale(3)` is exclusively owned by `CtypeLocale` until
// freed in `Drop` and is never mutated after construction.
unsafe impl Send for CtypeLocale {}
// SAFETY: `uselocale`/`mbrlen` only read the immutable `locale_t` and use caller-local `MbState`.
unsafe impl Sync for CtypeLocale {}

impl CtypeLocale {
    /// Single-byte (`C`/`POSIX` or `NO_MULTIBYTE`) fast path.
    #[must_use]
    pub const fn single_byte() -> Self {
        Self {
            mode: CtypeMode::SingleByte,
        }
    }

    /// Pure-Rust UTF-8 fast path.
    #[must_use]
    pub const fn utf8() -> Self {
        Self {
            mode: CtypeMode::Utf8,
        }
    }

    /// Resolves `CtypeLocale` from shell `MULTIBYTE` option and effective `LC_CTYPE` name.
    #[must_use]
    pub fn from_name(multibyte: bool, lc_ctype: Option<&[u8]>) -> Self {
        if !multibyte {
            return Self::single_byte();
        }
        let Some(name) = lc_ctype else {
            return Self::utf8();
        };
        if name.is_empty() || name == b"C" || name == b"POSIX" {
            return Self::single_byte();
        }
        let Ok(c_name) = CString::new(name) else {
            return Self::single_byte();
        };
        // SAFETY: `c_name` is NUL-terminated; null base locale creates a standalone handle.
        let loc = unsafe { libc::newlocale(libc::LC_CTYPE_MASK, c_name.as_ptr(), ptr::null_mut()) };
        if loc.is_null() {
            return Self::single_byte();
        }
        // SAFETY: `loc` is a valid `locale_t` and `CODESET` is a standard `nl_item`.
        let cs_ptr = unsafe { nl_langinfo_l(libc::CODESET, loc) };
        let codeset = if cs_ptr.is_null() {
            &[][..]
        } else {
            // SAFETY: `cs_ptr` is NUL-terminated while `loc` is alive.
            unsafe { CStr::from_ptr(cs_ptr) }.to_bytes()
        };
        if codeset.eq_ignore_ascii_case(b"UTF-8") || codeset.eq_ignore_ascii_case(b"UTF8") {
            // SAFETY: `loc` is exclusively owned and discarded in favor of UTF-8 fast path.
            unsafe { libc::freelocale(loc) };
            return Self::utf8();
        }
        if codeset.eq_ignore_ascii_case(b"ANSI_X3.4-1968")
            || codeset.eq_ignore_ascii_case(b"US-ASCII")
            || codeset.eq_ignore_ascii_case(b"ASCII")
        {
            // SAFETY: `loc` is exclusively owned and discarded in favor of single-byte fast path.
            unsafe { libc::freelocale(loc) };
            return Self::single_byte();
        }
        Self {
            mode: CtypeMode::Multibyte(loc),
        }
    }

    #[must_use]
    pub const fn is_utf8(&self) -> bool {
        matches!(self.mode, CtypeMode::Utf8)
    }

    #[must_use]
    pub const fn is_multibyte_non_utf8(&self) -> bool {
        matches!(self.mode, CtypeMode::Multibyte(_))
    }

    #[must_use]
    pub const fn is_single_byte(&self) -> bool {
        matches!(self.mode, CtypeMode::SingleByte)
    }

    /// Inspects `buf` as a potential leading multibyte character.
    #[must_use]
    pub fn step_prefix(&self, buf: &[u8]) -> MbStep {
        if buf.is_empty() {
            return MbStep::Incomplete;
        }
        match self.mode {
            CtypeMode::SingleByte => MbStep::Complete(1),
            CtypeMode::Utf8 => utf8_step_prefix(buf),
            CtypeMode::Multibyte(loc) => {
                if buf[0] < 0x80 {
                    return MbStep::Complete(1);
                }
                // SAFETY: `loc` is alive while `&self` is borrowed; `ThreadLocaleGuard` restores
                // the previous thread locale before returning.
                let _guard = unsafe { ThreadLocaleGuard::enter(loc) };
                let mut st = MbState::zeroed();
                // SAFETY: `buf` is readable for `buf.len()` bytes and `st` is valid `mbstate_t` storage.
                let rc =
                    unsafe { mbrlen(buf.as_ptr().cast::<libc::c_char>(), buf.len(), &raw mut st) };
                if rc == usize::MAX {
                    MbStep::Invalid
                } else if rc == usize::MAX - 1 {
                    MbStep::Incomplete
                } else if rc == 0 {
                    MbStep::Complete(1)
                } else {
                    MbStep::Complete(rc)
                }
            }
        }
    }

    /// Returns the byte length (`>= 1`) of the first character in non-empty `buf`,
    /// falling back to `1` for invalid or incomplete sequences.
    #[must_use]
    pub fn char_len(&self, buf: &[u8]) -> usize {
        if buf.is_empty() {
            return 0;
        }
        match self.step_prefix(buf) {
            MbStep::Complete(n) => n,
            MbStep::Incomplete | MbStep::Invalid => 1,
        }
    }

    /// Validates that every byte in `bytes` forms complete valid characters in this locale.
    #[must_use]
    pub fn validate_bytes(&self, bytes: &[u8]) -> bool {
        match self.mode {
            CtypeMode::SingleByte => bytes.is_ascii(),
            CtypeMode::Utf8 => std::str::from_utf8(bytes).is_ok(),
            CtypeMode::Multibyte(loc) => {
                // SAFETY: `loc` is alive while `&self` is borrowed.
                let _guard = unsafe { ThreadLocaleGuard::enter(loc) };
                let mut i = 0usize;
                while i < bytes.len() {
                    if bytes[i] < 0x80 {
                        i += 1;
                        continue;
                    }
                    let mut st = MbState::zeroed();
                    // SAFETY: `bytes[i..]` is valid for `bytes.len() - i` bytes.
                    let rc = unsafe {
                        mbrlen(
                            bytes[i..].as_ptr().cast::<libc::c_char>(),
                            bytes.len() - i,
                            &raw mut st,
                        )
                    };
                    if rc == usize::MAX || rc == usize::MAX - 1 || rc == 0 {
                        return false;
                    }
                    i += rc;
                }
                true
            }
        }
    }
}

impl Drop for CtypeLocale {
    fn drop(&mut self) {
        if let CtypeMode::Multibyte(loc) = self.mode {
            // SAFETY: `loc` is exclusively owned by `self` and created by `newlocale`.
            unsafe {
                libc::freelocale(loc);
            }
        }
    }
}

fn utf8_step_prefix(buf: &[u8]) -> MbStep {
    let b0 = buf[0];
    if b0 < 0x80 {
        return MbStep::Complete(1);
    }
    let need = if (b0 & 0xe0) == 0xc0 {
        if b0 < 0xc2 {
            return MbStep::Invalid;
        }
        2
    } else if (b0 & 0xf0) == 0xe0 {
        3
    } else if (b0 & 0xf8) == 0xf0 {
        if b0 > 0xf4 {
            return MbStep::Invalid;
        }
        4
    } else {
        return MbStep::Invalid;
    };
    let check_len = buf.len().min(need);
    for &b in &buf[1..check_len] {
        if (b & 0xc0) != 0x80 {
            return MbStep::Invalid;
        }
    }
    if check_len >= 2 {
        let valid_pair = match b0 {
            0xe0 => buf[1] >= 0xa0,
            0xed => buf[1] <= 0x9f,
            0xf0 => buf[1] >= 0x90,
            0xf4 => buf[1] <= 0x8f,
            _ => true,
        };
        if !valid_pair {
            return MbStep::Invalid;
        }
    }
    if check_len < need {
        MbStep::Incomplete
    } else {
        MbStep::Complete(need)
    }
}

/// Resource limit categories supported by `getrlimit`/`setrlimit`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum RlimitKind {
    Core,
    Cpu,
    Data,
    Fsize,
    Memlock,
    Nofile,
    Nproc,
    Rss,
    Stack,
    As,
    Nice,
    Sigpending,
    Msgqueue,
    Rtprio,
    Locks,
    Rttime,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
type LibcRlimitResource = libc::__rlimit_resource_t;
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
type LibcRlimitResource = libc::c_int;

const fn to_libc_resource(kind: RlimitKind) -> Option<LibcRlimitResource> {
    let res = match kind {
        RlimitKind::Core => libc::RLIMIT_CORE,
        RlimitKind::Cpu => libc::RLIMIT_CPU,
        RlimitKind::Data => libc::RLIMIT_DATA,
        RlimitKind::Fsize => libc::RLIMIT_FSIZE,
        RlimitKind::Memlock => libc::RLIMIT_MEMLOCK,
        RlimitKind::Nofile => libc::RLIMIT_NOFILE,
        RlimitKind::Nproc => libc::RLIMIT_NPROC,
        RlimitKind::Rss => libc::RLIMIT_RSS,
        RlimitKind::Stack => libc::RLIMIT_STACK,
        RlimitKind::As => libc::RLIMIT_AS,
        #[cfg(target_os = "linux")]
        RlimitKind::Nice => libc::RLIMIT_NICE,
        #[cfg(target_os = "linux")]
        RlimitKind::Sigpending => libc::RLIMIT_SIGPENDING,
        #[cfg(target_os = "linux")]
        RlimitKind::Msgqueue => libc::RLIMIT_MSGQUEUE,
        #[cfg(target_os = "linux")]
        RlimitKind::Rtprio => libc::RLIMIT_RTPRIO,
        #[cfg(target_os = "linux")]
        RlimitKind::Locks => libc::RLIMIT_LOCKS,
        #[cfg(target_os = "linux")]
        RlimitKind::Rttime => libc::RLIMIT_RTTIME,
        #[cfg(not(target_os = "linux"))]
        RlimitKind::Nice
        | RlimitKind::Sigpending
        | RlimitKind::Msgqueue
        | RlimitKind::Rtprio
        | RlimitKind::Locks
        | RlimitKind::Rttime => return None,
    };
    Some(res)
}

#[allow(
    clippy::unnecessary_cast,
    reason = "libc::rlim_t width varies across Unix targets"
)]
const fn decode_rlim(val: libc::rlim_t) -> Option<u64> {
    if val == libc::RLIM_INFINITY {
        None
    } else {
        Some(val as u64)
    }
}

#[allow(
    clippy::unnecessary_cast,
    reason = "libc::rlim_t width varies across Unix targets"
)]
const fn encode_rlim(val: Option<u64>) -> libc::rlim_t {
    match val {
        None => libc::RLIM_INFINITY,
        Some(v) => v as libc::rlim_t,
    }
}

/// Queries `(soft, hard)` resource limits (`None` represents `RLIM_INFINITY`).
///
/// # Errors
///
/// Returns [`SysError`] if `getrlimit` fails or the limit is unsupported on this platform.
pub fn get_rlimit(kind: RlimitKind) -> Result<(Option<u64>, Option<u64>), SysError> {
    let res = to_libc_resource(kind).ok_or_else(|| SysError::new(libc::ENOSYS, "getrlimit"))?;
    let mut lim = MaybeUninit::<libc::rlimit>::zeroed();
    // SAFETY: `lim` is valid writable storage for `getrlimit`.
    let rc = unsafe { libc::getrlimit(res, lim.as_mut_ptr()) };
    if rc != 0 {
        return Err(SysError::last_os_error("getrlimit"));
    }
    // SAFETY: `getrlimit` succeeded and initialized `lim`.
    let lim = unsafe { lim.assume_init() };
    Ok((decode_rlim(lim.rlim_cur), decode_rlim(lim.rlim_max)))
}

/// Updates soft and/or hard resource limits (`Some(None)` sets `RLIM_INFINITY`).
///
/// # Errors
///
/// Returns [`SysError`] if `getrlimit` or `setrlimit` fails or the limit is unsupported on this
/// platform.
pub fn set_rlimit(
    kind: RlimitKind,
    soft: Option<Option<u64>>,
    hard: Option<Option<u64>>,
) -> Result<(), SysError> {
    let res = to_libc_resource(kind).ok_or_else(|| SysError::new(libc::ENOSYS, "setrlimit"))?;
    let mut lim = MaybeUninit::<libc::rlimit>::zeroed();
    // SAFETY: `lim` is valid writable storage for `getrlimit`.
    let rc = unsafe { libc::getrlimit(res, lim.as_mut_ptr()) };
    if rc != 0 {
        return Err(SysError::last_os_error("getrlimit"));
    }
    // SAFETY: `getrlimit` succeeded and initialized `lim`.
    let mut lim = unsafe { lim.assume_init() };
    if let Some(s) = soft {
        lim.rlim_cur = encode_rlim(s);
    }
    if let Some(h) = hard {
        lim.rlim_max = encode_rlim(h);
    }
    // SAFETY: `lim` is a valid initialized `libc::rlimit`.
    let rc = unsafe { libc::setrlimit(res, &lim) };
    if rc != 0 {
        return Err(SysError::last_os_error("setrlimit"));
    }
    Ok(())
}

/// Returns `true` if `path` exists as a non-directory regular file executable by the effective
/// UID/GID (`faccessat(..., X_OK, AT_EACCESS)` + `!S_ISDIR`).
#[must_use]
pub fn eaccess_exec(path: &NulFreeBytes) -> bool {
    let Ok(cstr) = CString::new(path.as_bytes()) else {
        return false;
    };
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `cstr` is a valid NUL-terminated path and `st` is writable `libc::stat` storage.
    let stat_rc = unsafe { libc::stat(cstr.as_ptr(), st.as_mut_ptr()) };
    if stat_rc != 0 {
        return false;
    }
    // SAFETY: `stat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return false;
    }
    // SAFETY: `cstr` is a valid NUL-terminated path.
    let rc =
        unsafe { libc::faccessat(libc::AT_FDCWD, cstr.as_ptr(), libc::X_OK, libc::AT_EACCESS) };
    rc == 0
}
