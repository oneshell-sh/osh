//! The environment the process started with.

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
