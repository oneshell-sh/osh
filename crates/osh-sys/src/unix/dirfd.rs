//! Directory-descriptor-anchored Unix syscall helpers (`open_dir_fd`, `openat`, `unlinkat`)
//! and `stat` metadata conversion for [`super::UnixWorld`].

use std::mem::MaybeUninit;

use osh_core::{Fd, NulFreeBytes};

use crate::types::{FileMeta, OpenFlags, SysError};
use crate::unix::tty;

const MIN_INTERNAL_DIRFD: libc::c_int = 10;
const MIN_ABOVE_STDIO_FD: libc::c_int = 3;

#[cfg(target_os = "linux")]
const DIRFD_OPEN_FLAGS: libc::c_int = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "solaris",
    target_os = "illumos",
    target_os = "aix",
))]
const DIRFD_OPEN_FLAGS: libc::c_int = libc::O_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "solaris",
    target_os = "illumos",
    target_os = "aix",
)))]
const DIRFD_OPEN_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

/// Opens directory `path` as a `CLOEXEC` directory anchor (`O_PATH` on Linux, `O_SEARCH` where
/// supported, else `O_RDONLY`), lifting the descriptor above stdio (and shell user FDs `3..=9`
/// when permitted) via `F_DUPFD_CLOEXEC`.
pub(super) fn open_dir_fd(path: &NulFreeBytes) -> Result<Fd, SysError> {
    let flags = DIRFD_OPEN_FLAGS;
    let raw = loop {
        // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string; `open` without
        // `O_CREAT` takes 2 arguments.
        let fd = unsafe { libc::open(path.as_c_str().as_ptr(), flags) };
        if fd >= 0 {
            break fd;
        }
        let err = SysError::last_os_error("open");
        if !err.is_interrupted() {
            return Err(err);
        }
    };
    let final_raw = if raw < MIN_INTERNAL_DIRFD {
        // SAFETY: `raw` is a newly opened descriptor; `F_DUPFD_CLOEXEC` takes a minimum FD int.
        let lifted = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, MIN_INTERNAL_DIRFD) };
        if lifted >= 0 {
            // SAFETY: `raw` is still open and owned exclusively here.
            let _ = unsafe { libc::close(raw) };
            lifted
        } else if raw < MIN_ABOVE_STDIO_FD {
            // SAFETY: Retry lifting at least above stdio (FD >= 3) under tight `RLIMIT_NOFILE`.
            let above_stdio =
                unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, MIN_ABOVE_STDIO_FD) };
            let err = SysError::last_os_error("fcntl(F_DUPFD_CLOEXEC)");
            // SAFETY: `raw` is still open and owned exclusively here.
            let _ = unsafe { libc::close(raw) };
            if above_stdio >= 0 {
                above_stdio
            } else {
                return Err(err);
            }
        } else {
            raw
        }
    } else {
        raw
    };
    Fd::new(final_raw).map_err(|_| SysError::new(libc::EBADF, "open"))
}

/// Opens `name` relative to `dirfd` with `O_CLOEXEC` (and `O_NOFOLLOW` when `flags.excl` is set).
pub(super) fn open_fd_at(
    dirfd: Fd,
    name: &NulFreeBytes,
    flags: OpenFlags,
    mode: u32,
) -> Result<Fd, SysError> {
    let mut libc_flags = flags.to_libc_flags() | libc::O_CLOEXEC;
    if flags.excl {
        libc_flags |= libc::O_NOFOLLOW;
    }
    let raw = loop {
        // SAFETY: `dirfd` is a raw descriptor number, `name.as_c_str()` is NUL-terminated,
        // and variadic `mode` is promoted to `libc::c_uint` per C default argument promotions.
        let fd = unsafe {
            libc::openat(
                dirfd.as_raw(),
                name.as_c_str().as_ptr(),
                libc_flags,
                mode as libc::c_uint,
            )
        };
        if fd >= 0 {
            break fd;
        }
        let err = SysError::last_os_error("openat");
        if !err.is_interrupted() {
            return Err(err);
        }
    };
    Fd::new(raw).map_err(|_| SysError::new(libc::EBADF, "openat"))
}

/// Unlinks `name` relative to `dirfd` via `unlinkat(dirfd, name, 0)`.
pub(super) fn unlink_at(dirfd: Fd, name: &NulFreeBytes) -> Result<(), SysError> {
    // SAFETY: `dirfd` is an integer FD and `name.as_c_str()` is a valid NUL-terminated C string.
    let rc = unsafe { libc::unlinkat(dirfd.as_raw(), name.as_c_str().as_ptr(), 0) };
    if rc != 0 {
        return Err(SysError::last_os_error("unlinkat"));
    }
    Ok(())
}

pub(super) fn stat_impl(path: &NulFreeBytes, follow_symlinks: bool) -> Result<FileMeta, SysError> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string and `st` is writable.
    let rc = unsafe {
        if follow_symlinks {
            libc::stat(path.as_c_str().as_ptr(), st.as_mut_ptr())
        } else {
            libc::lstat(path.as_c_str().as_ptr(), st.as_mut_ptr())
        }
    };
    if rc != 0 {
        let label = if follow_symlinks { "stat" } else { "lstat" };
        return Err(SysError::last_os_error(label));
    }
    // SAFETY: `stat`/`lstat` returned 0, initializing `st`.
    Ok(stat_to_meta(&unsafe { st.assume_init() }))
}

pub(super) fn stat_to_meta(st: &libc::stat) -> FileMeta {
    let ftype = st.st_mode & libc::S_IFMT;
    FileMeta {
        size: st.st_size.max(0) as u64,
        mode: mode_to_u32(st.st_mode),
        is_dir: ftype == libc::S_IFDIR,
        is_file: ftype == libc::S_IFREG,
        is_symlink: ftype == libc::S_IFLNK,
        dev: dev_to_u64(st.st_dev),
        ino: ino_to_u64(st.st_ino),
        nlink: nlink_to_u64(st.st_nlink),
        uid: st.st_uid,
        gid: st.st_gid,
        atime_sec: tty::time_to_i64(st.st_atime),
        atime_nsec: nsec_to_i64(st.st_atime_nsec),
        mtime_sec: tty::time_to_i64(st.st_mtime),
        mtime_nsec: nsec_to_i64(st.st_mtime_nsec),
        ctime_sec: tty::time_to_i64(st.st_ctime),
    }
}

#[inline]
#[allow(
    clippy::useless_conversion,
    reason = "libc::mode_t is u16 on macOS/BSD and u32 on Linux"
)]
fn mode_to_u32(mode: libc::mode_t) -> u32 {
    u32::from(mode)
}

#[inline]
#[allow(
    clippy::unnecessary_cast,
    reason = "libc::dev_t is i32 on macOS and u64 on Linux"
)]
fn dev_to_u64(dev: libc::dev_t) -> u64 {
    dev as u64
}

#[inline]
#[allow(
    clippy::unnecessary_cast,
    reason = "libc::ino_t width varies across Unix targets"
)]
fn ino_to_u64(ino: libc::ino_t) -> u64 {
    ino as u64
}

#[inline]
#[allow(
    clippy::unnecessary_cast,
    reason = "libc::nlink_t is u16 on macOS, u32 on Linux aarch64, and u64 on Linux x86_64"
)]
fn nlink_to_u64(nlink: libc::nlink_t) -> u64 {
    nlink as u64
}

#[inline]
#[allow(
    clippy::unnecessary_cast,
    reason = "libc::c_long width varies between 32-bit and 64-bit targets"
)]
fn nsec_to_i64(nsec: libc::c_long) -> i64 {
    nsec as i64
}

pub(super) fn stat_unknown_entry(dir: &NulFreeBytes, name: &[u8]) -> (crate::DirEntryKind, bool) {
    let mut child = Vec::with_capacity(dir.len() + 1 + name.len());
    child.extend_from_slice(dir.as_bytes());
    if !child.ends_with(b"/") {
        child.push(b'/');
    }
    child.extend_from_slice(name);
    match NulFreeBytes::new(child)
        .ok()
        .and_then(|p| stat_impl(&p, false).ok())
    {
        Some(m) if m.is_dir => (crate::DirEntryKind::Dir, true),
        Some(m) if m.is_file => (crate::DirEntryKind::File, false),
        Some(m) if m.is_symlink => (crate::DirEntryKind::Symlink, false),
        Some(_) => (crate::DirEntryKind::Other, false),
        None => (crate::DirEntryKind::Unknown, false),
    }
}

pub(super) struct DirGuard(pub(super) std::ptr::NonNull<libc::DIR>);

impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened by `opendir` and has not been closed yet.
        let _ = unsafe { libc::closedir(self.0.as_ptr()) };
    }
}
