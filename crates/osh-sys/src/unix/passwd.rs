//! Thread-safe passwd lookups via POSIX `getpwuid_r` and `getpwnam_r`.
//!
//! macOS stores local accounts in OpenDirectory rather than `/etc/passwd`, so reading
//! `/etc/passwd` directly misses normal user accounts there.

use std::ffi::{CStr, CString};
use std::ptr;

const INITIAL_BUF_LEN: usize = 1024;
const MAX_BUF_LEN: usize = 65_536;

/// Resolves the login name for `uid` using `getpwuid_r`.
#[must_use]
pub fn username_for_uid(uid: u32) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; INITIAL_BUF_LEN];
    loop {
        // SAFETY: `libc::passwd` is a C POD struct; zero-initialization before `getpwuid_r` is standard.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = ptr::null_mut();
        // SAFETY: `buf` is writable for `buf.len()` bytes; `pwd` and `result` are valid out-pointers.
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                &raw mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < MAX_BUF_LEN {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        // SAFETY: `getpwuid_r` succeeded with non-null `result` and `pw_name` pointing into `buf`.
        let name = unsafe { CStr::from_ptr(pwd.pw_name) }.to_bytes();
        return (!name.is_empty()).then(|| name.to_vec());
    }
}

/// Resolves the home directory for login `name` using `getpwnam_r`.
#[must_use]
pub fn user_home_for_name(name: &[u8]) -> Option<Vec<u8>> {
    let c_name = CString::new(name).ok()?;
    let mut buf = vec![0u8; INITIAL_BUF_LEN];
    loop {
        // SAFETY: `libc::passwd` is a C POD struct; zero-initialization before `getpwnam_r` is standard.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = ptr::null_mut();
        // SAFETY: `c_name` is NUL-terminated; `buf` is writable for `buf.len()` bytes; `pwd` and `result` are valid out-pointers.
        let rc = unsafe {
            libc::getpwnam_r(
                c_name.as_ptr(),
                &raw mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < MAX_BUF_LEN {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        // SAFETY: `getpwnam_r` succeeded with non-null `result` and `pw_dir` pointing into `buf`.
        let dir = unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes();
        return (!dir.is_empty()).then(|| dir.to_vec());
    }
}

#[cfg(test)]
mod tests {
    use super::{user_home_for_name, username_for_uid};

    #[test]
    fn resolves_current_user_and_home() {
        // SAFETY: `getuid` has no preconditions and always succeeds.
        let uid = unsafe { libc::getuid() };
        let name = username_for_uid(uid).expect("username for current uid");
        assert!(!name.is_empty());
        let home = user_home_for_name(&name).expect("home for current user");
        assert!(!home.is_empty());
    }
}
