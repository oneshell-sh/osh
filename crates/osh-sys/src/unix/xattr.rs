//! Unix extended-attribute (`xattr`) helpers for `UnixWorld`.

use std::ffi::CString;

use osh_core::{NulFreeBytes, SmallBytes};

use crate::types::SysError;

const INITIAL_XATTR_BUF: usize = 256;
const MAX_XATTR_BUF: usize = 1 << 20;

fn cstr_from_nfb(nfb: &NulFreeBytes, op: &'static str) -> Result<CString, SysError> {
    CString::new(nfb.as_bytes()).map_err(|_| SysError::invalid(op))
}

#[cfg(target_os = "linux")]
pub(super) fn get_xattr(
    path: &NulFreeBytes,
    name: &NulFreeBytes,
    follow_symlinks: bool,
) -> Result<Vec<u8>, SysError> {
    let p = cstr_from_nfb(path, "getxattr")?;
    let n = cstr_from_nfb(name, "getxattr")?;
    let mut cap = INITIAL_XATTR_BUF;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: `p` and `n` are valid NUL-terminated C strings; `buf` has `buf.len()` writable bytes.
        let got = unsafe {
            if follow_symlinks {
                libc::getxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
            } else {
                libc::lgetxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
            }
        };
        if got >= 0 {
            buf.truncate(got as usize);
            return Ok(buf);
        }
        let err = SysError::last_os_error("getxattr");
        if err.errno() == libc::ERANGE && cap < MAX_XATTR_BUF {
            cap = (cap * 2).min(MAX_XATTR_BUF);
            continue;
        }
        return Err(err);
    }
}

#[cfg(target_os = "linux")]
pub(super) fn set_xattr(
    path: &NulFreeBytes,
    name: &NulFreeBytes,
    value: &[u8],
    follow_symlinks: bool,
) -> Result<(), SysError> {
    let p = cstr_from_nfb(path, "setxattr")?;
    let n = cstr_from_nfb(name, "setxattr")?;
    // SAFETY: `p` and `n` are valid NUL-terminated C strings; `value` is readable for `value.len()` bytes.
    let rc = unsafe {
        if follow_symlinks {
            libc::setxattr(
                p.as_ptr(),
                n.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        } else {
            libc::lsetxattr(
                p.as_ptr(),
                n.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        }
    };
    if rc != 0 {
        return Err(SysError::last_os_error("setxattr"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn remove_xattr(
    path: &NulFreeBytes,
    name: &NulFreeBytes,
    follow_symlinks: bool,
) -> Result<(), SysError> {
    let p = cstr_from_nfb(path, "removexattr")?;
    let n = cstr_from_nfb(name, "removexattr")?;
    // SAFETY: `p` and `n` are valid NUL-terminated C strings.
    let rc = unsafe {
        if follow_symlinks {
            libc::removexattr(p.as_ptr(), n.as_ptr())
        } else {
            libc::lremovexattr(p.as_ptr(), n.as_ptr())
        }
    };
    if rc != 0 {
        return Err(SysError::last_os_error("removexattr"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn list_xattr(
    path: &NulFreeBytes,
    follow_symlinks: bool,
) -> Result<Vec<SmallBytes>, SysError> {
    let p = cstr_from_nfb(path, "listxattr")?;
    let mut cap = INITIAL_XATTR_BUF;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: `p` is a valid NUL-terminated C string; `buf` has `buf.len()` writable bytes.
        let got = unsafe {
            if follow_symlinks {
                libc::listxattr(p.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
            } else {
                libc::llistxattr(p.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
            }
        };
        if got >= 0 {
            buf.truncate(got as usize);
            let names = buf
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(SmallBytes::from_slice)
                .collect();
            return Ok(names);
        }
        let err = SysError::last_os_error("listxattr");
        if err.errno() == libc::ERANGE && cap < MAX_XATTR_BUF {
            cap = (cap * 2).min(MAX_XATTR_BUF);
            continue;
        }
        return Err(err);
    }
}

#[cfg(target_os = "macos")]
pub(super) fn get_xattr(
    path: &NulFreeBytes,
    name: &NulFreeBytes,
    follow_symlinks: bool,
) -> Result<Vec<u8>, SysError> {
    let p = cstr_from_nfb(path, "getxattr")?;
    let n = cstr_from_nfb(name, "getxattr")?;
    let opts = if follow_symlinks {
        0
    } else {
        libc::XATTR_NOFOLLOW
    };
    let mut cap = INITIAL_XATTR_BUF;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: `p` and `n` are valid NUL-terminated C strings; `buf` has `buf.len()` writable bytes.
        let got = unsafe {
            libc::getxattr(
                p.as_ptr(),
                n.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                opts,
            )
        };
        if got >= 0 {
            buf.truncate(got as usize);
            return Ok(buf);
        }
        let err = SysError::last_os_error("getxattr");
        if err.errno() == libc::ERANGE && cap < MAX_XATTR_BUF {
            cap = (cap * 2).min(MAX_XATTR_BUF);
            continue;
        }
        return Err(err);
    }
}

#[cfg(target_os = "macos")]
pub(super) fn set_xattr(
    path: &NulFreeBytes,
    name: &NulFreeBytes,
    value: &[u8],
    follow_symlinks: bool,
) -> Result<(), SysError> {
    let p = cstr_from_nfb(path, "setxattr")?;
    let n = cstr_from_nfb(name, "setxattr")?;
    let opts = if follow_symlinks {
        0
    } else {
        libc::XATTR_NOFOLLOW
    };
    // SAFETY: `p` and `n` are valid NUL-terminated C strings; `value` is readable for `value.len()` bytes.
    let rc = unsafe {
        libc::setxattr(
            p.as_ptr(),
            n.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            opts,
        )
    };
    if rc != 0 {
        return Err(SysError::last_os_error("setxattr"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn remove_xattr(
    path: &NulFreeBytes,
    name: &NulFreeBytes,
    follow_symlinks: bool,
) -> Result<(), SysError> {
    let p = cstr_from_nfb(path, "removexattr")?;
    let n = cstr_from_nfb(name, "removexattr")?;
    let opts = if follow_symlinks {
        0
    } else {
        libc::XATTR_NOFOLLOW
    };
    // SAFETY: `p` and `n` are valid NUL-terminated C strings.
    let rc = unsafe { libc::removexattr(p.as_ptr(), n.as_ptr(), opts) };
    if rc != 0 {
        return Err(SysError::last_os_error("removexattr"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn list_xattr(
    path: &NulFreeBytes,
    follow_symlinks: bool,
) -> Result<Vec<SmallBytes>, SysError> {
    let p = cstr_from_nfb(path, "listxattr")?;
    let opts = if follow_symlinks {
        0
    } else {
        libc::XATTR_NOFOLLOW
    };
    let mut cap = INITIAL_XATTR_BUF;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: `p` is a valid NUL-terminated C string; `buf` has `buf.len()` writable bytes.
        let got = unsafe { libc::listxattr(p.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), opts) };
        if got >= 0 {
            buf.truncate(got as usize);
            let names = buf
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(SmallBytes::from_slice)
                .collect();
            return Ok(names);
        }
        let err = SysError::last_os_error("listxattr");
        if err.errno() == libc::ERANGE && cap < MAX_XATTR_BUF {
            cap = (cap * 2).min(MAX_XATTR_BUF);
            continue;
        }
        return Err(err);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn get_xattr(
    _path: &NulFreeBytes,
    _name: &NulFreeBytes,
    _follow_symlinks: bool,
) -> Result<Vec<u8>, SysError> {
    Err(SysError::new(libc::ENOSYS, "getxattr"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn set_xattr(
    _path: &NulFreeBytes,
    _name: &NulFreeBytes,
    _value: &[u8],
    _follow_symlinks: bool,
) -> Result<(), SysError> {
    Err(SysError::new(libc::ENOSYS, "setxattr"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn remove_xattr(
    _path: &NulFreeBytes,
    _name: &NulFreeBytes,
    _follow_symlinks: bool,
) -> Result<(), SysError> {
    Err(SysError::new(libc::ENOSYS, "removexattr"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn list_xattr(
    _path: &NulFreeBytes,
    _follow_symlinks: bool,
) -> Result<Vec<SmallBytes>, SysError> {
    Err(SysError::new(libc::ENOSYS, "listxattr"))
}
