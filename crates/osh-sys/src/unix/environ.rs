//! The environment the process started with.

#[cfg(not(target_os = "macos"))]
use std::ffi::CStr;

#[cfg(not(target_os = "macos"))]
unsafe extern "C" {
    static environ: *const *const libc::c_char;
}

/// Counts entries in the process `environ` table without allocating.
#[must_use]
pub fn os_environ_count() -> usize {
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: `osh` calls this on startup before spawning threads; `environ` is a
        // NULL-terminated C array of pointers maintained by libc.
        unsafe {
            let mut ptr = environ;
            if ptr.is_null() {
                return 0;
            }
            let mut count = 0usize;
            while !(*ptr).is_null() {
                count += 1;
                ptr = ptr.add(1);
            }
            count
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::env::vars_os().count()
    }
}

/// Visits every `KEY=VALUE` pair in the process `environ` table with zero heap allocations.
pub fn visit_os_environ(mut f: impl FnMut(&[u8], &[u8])) {
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: `osh` calls this on startup before mutating `environ`; each non-null
        // entry in `environ` is a valid NUL-terminated C string.
        unsafe {
            let mut ptr = environ;
            if ptr.is_null() {
                return;
            }
            while !(*ptr).is_null() {
                let bytes = CStr::from_ptr(*ptr).to_bytes();
                if let Some(eq) = bytes.iter().position(|&b| b == b'=') {
                    f(&bytes[..eq], &bytes[eq + 1..]);
                }
                ptr = ptr.add(1);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        for (k, v) in std::env::vars_os() {
            f(k.as_bytes(), v.as_bytes());
        }
    }
}

pub(super) fn get_nofile_limit() -> Result<u64, crate::types::SysError> {
    let mut lim = std::mem::MaybeUninit::<libc::rlimit>::zeroed();
    // SAFETY: `lim` is valid writable storage for `getrlimit(RLIMIT_NOFILE, ...)`.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, lim.as_mut_ptr()) };
    if rc != 0 {
        return Err(crate::types::SysError::last_os_error("getrlimit"));
    }
    // SAFETY: `getrlimit` succeeded and initialized `lim`.
    let lim = unsafe { lim.assume_init() };
    #[allow(
        clippy::unnecessary_cast,
        reason = "libc::rlim_t width varies across Unix targets"
    )]
    Ok(lim.rlim_cur as u64)
}

pub(super) fn set_nofile_limit(soft: u64, set_hard: bool) -> Result<(), crate::types::SysError> {
    let mut lim = std::mem::MaybeUninit::<libc::rlimit>::zeroed();
    // SAFETY: `lim` is valid writable storage for `getrlimit(RLIMIT_NOFILE, ...)`.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, lim.as_mut_ptr()) };
    if rc != 0 {
        return Err(crate::types::SysError::last_os_error("getrlimit"));
    }
    // SAFETY: `getrlimit` succeeded and initialized `lim`.
    let mut lim = unsafe { lim.assume_init() };
    #[allow(
        clippy::unnecessary_cast,
        reason = "libc::rlim_t width varies across Unix targets"
    )]
    let target = soft.min(lim.rlim_max as u64) as libc::rlim_t;
    lim.rlim_cur = target;
    if set_hard {
        lim.rlim_max = target;
    }
    // SAFETY: `lim` is a valid initialized `libc::rlimit`.
    let rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
    if rc != 0 {
        return Err(crate::types::SysError::last_os_error("setrlimit"));
    }
    Ok(())
}

pub(super) fn is_signal_ignored(sig: osh_core::Signal) -> bool {
    let mut old = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: Passing null `act` and valid writable `oldact` only queries current disposition.
    let rc = unsafe { libc::sigaction(sig.0, std::ptr::null(), old.as_mut_ptr()) };
    if rc != 0 {
        return false;
    }
    // SAFETY: `sigaction` succeeded and initialized `old`.
    let old = unsafe { old.assume_init() };
    old.sa_sigaction == libc::SIG_IGN
}
