//! `FsOps`, `TtyOps`, and `HostInfo` implementations for [`UnixWorld`].

use std::ffi::CStr;
use std::ptr::NonNull;

use osh_core::{Fd, NulFreeBytes, Pgid, Pid, SmallBytes};

use super::{
    GETCWD_INIT_CAP, GETCWD_MAX_CAP, UnixWorld, dirfd, environ, raw_errno, set_raw_errno, tty,
    xattr,
};
use crate::types::{
    CpuTimes, DirEntry, FileMeta, ForkOutcome, FsOps, HostInfo, PollReady, SavedTermios, SysError,
    TtyOps,
};

pub(super) fn set_nonblock_fd(fd: Fd, nonblock: bool) -> Result<bool, SysError> {
    let cur = loop {
        // SAFETY: `fcntl(F_GETFL)` operates only on an integer FD number.
        let rc = unsafe { libc::fcntl(fd.as_raw(), libc::F_GETFL) };
        if rc >= 0 {
            break rc;
        }
        let err = SysError::last_os_error("fcntl(F_GETFL)");
        if !err.is_interrupted() {
            return Err(err);
        }
    };
    let was_nonblock = (cur & libc::O_NONBLOCK) != 0;
    let next = if nonblock {
        cur | libc::O_NONBLOCK
    } else {
        cur & !libc::O_NONBLOCK
    };
    if next != cur {
        loop {
            // SAFETY: `fd` is a valid open descriptor and `next` is a valid status flag bitmask.
            let rc = unsafe { libc::fcntl(fd.as_raw(), libc::F_SETFL, next) };
            if rc >= 0 {
                break;
            }
            let err = SysError::last_os_error("fcntl(F_SETFL)");
            if !err.is_interrupted() {
                return Err(err);
            }
        }
    }
    Ok(was_nonblock)
}

impl FsOps for UnixWorld {
    fn getcwd(&self) -> Result<NulFreeBytes, SysError> {
        let mut cap = GETCWD_INIT_CAP;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `buf` has capacity `cap` writable bytes for `getcwd`.
            let ptr = unsafe { libc::getcwd(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
            if !ptr.is_null() {
                // SAFETY: On non-null return, `getcwd` wrote a NUL-terminated C string into `buf`.
                let cstr = unsafe { CStr::from_ptr(ptr) };
                return NulFreeBytes::new(cstr.to_bytes()).map_err(|_| SysError::invalid("getcwd"));
            }
            let err = SysError::last_os_error("getcwd");
            if err.errno() == libc::ERANGE && cap < GETCWD_MAX_CAP {
                cap *= 2;
                continue;
            }
            return Err(err);
        }
    }

    fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string.
        let rc = unsafe { libc::chdir(path.as_c_str().as_ptr()) };
        if rc != 0 {
            return Err(SysError::last_os_error("chdir"));
        }
        self.bump_cwd_epoch();
        Ok(())
    }

    fn rename_path(&mut self, from: &NulFreeBytes, to: &NulFreeBytes) -> Result<(), SysError> {
        // SAFETY: Both `from` and `to` are valid NUL-terminated C strings.
        let rc = unsafe { libc::rename(from.as_c_str().as_ptr(), to.as_c_str().as_ptr()) };
        if rc != 0 {
            return Err(SysError::last_os_error("rename"));
        }
        Ok(())
    }

    fn unlink_path(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string.
        let rc = unsafe { libc::unlink(path.as_c_str().as_ptr()) };
        if rc != 0 {
            return Err(SysError::last_os_error("unlink"));
        }
        Ok(())
    }

    fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        dirfd::stat_impl(path, true)
    }

    fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        dirfd::stat_impl(path, false)
    }

    fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
        // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string.
        let raw_dir = unsafe { libc::opendir(path.as_c_str().as_ptr()) };
        let Some(dir_ptr) = NonNull::new(raw_dir) else {
            return Err(SysError::last_os_error("opendir"));
        };
        let _guard = dirfd::DirGuard(dir_ptr);

        let mut entries = Vec::new();
        loop {
            set_raw_errno(0);
            // SAFETY: `dir_ptr` is an open `DIR*` guarded by `_guard`.
            let ent = unsafe { libc::readdir(dir_ptr.as_ptr()) };
            if ent.is_null() {
                let err = raw_errno();
                if err != 0 {
                    return Err(SysError::new(err, "readdir"));
                }
                break;
            }
            // SAFETY: `ent` is non-null and points to a valid `libc::dirent` with NUL-terminated `d_name`.
            let (name_bytes, d_type) = unsafe {
                let name = CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes();
                (name, (*ent).d_type)
            };
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            let (kind, is_dir) = match d_type {
                libc::DT_DIR => (crate::DirEntryKind::Dir, true),
                libc::DT_REG => (crate::DirEntryKind::File, false),
                libc::DT_LNK => (crate::DirEntryKind::Symlink, false),
                libc::DT_FIFO | libc::DT_CHR | libc::DT_BLK | libc::DT_SOCK => {
                    (crate::DirEntryKind::Other, false)
                }
                _ => dirfd::stat_unknown_entry(path, name_bytes),
            };
            entries.push(DirEntry {
                name: SmallBytes::from_slice(name_bytes),
                is_dir,
                kind,
            });
        }
        Ok(entries)
    }

    fn umask(&mut self, mask: Option<u32>) -> u32 {
        match mask {
            Some(new_mask) => {
                // SAFETY: `umask` is always safe and returns the previous mask.
                unsafe { libc::umask(new_mask as libc::mode_t) as u32 }
            }
            None => {
                // SAFETY: `osh` is single-threaded, so querying via two `umask` calls is race-free.
                unsafe {
                    let old = libc::umask(0);
                    libc::umask(old);
                    old as u32
                }
            }
        }
    }

    fn get_xattr(
        &self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<Vec<u8>, SysError> {
        xattr::get_xattr(path, name, follow_symlinks)
    }

    fn set_xattr(
        &mut self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        value: &[u8],
        follow_symlinks: bool,
    ) -> Result<(), SysError> {
        xattr::set_xattr(path, name, value, follow_symlinks)
    }

    fn remove_xattr(
        &mut self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<(), SysError> {
        xattr::remove_xattr(path, name, follow_symlinks)
    }

    fn list_xattr(
        &self,
        path: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<Vec<SmallBytes>, SysError> {
        xattr::list_xattr(path, follow_symlinks)
    }
}

impl TtyOps for UnixWorld {
    fn isatty(&self, fd: Fd) -> bool {
        tty::isatty(fd)
    }

    fn ttyname(&self, fd: Fd) -> Option<SmallBytes> {
        tty::ttyname(fd)
    }

    fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError> {
        tty::setpgid(pid, pgid)
    }

    fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError> {
        tty::tcgetpgrp(fd)
    }

    fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError> {
        tty::tcsetpgrp(fd, pgid)
    }

    fn term_size(&self, fd: Fd) -> Option<(u16, u16)> {
        tty::term_size(fd)
    }

    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        tty::raw_mode_enter(fd)
    }

    fn tty_echo_disable(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        tty::tty_echo_disable(fd)
    }

    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        tty::raw_mode_restore(fd, saved)
    }

    fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
        if fds.is_empty() {
            return Ok(Vec::new());
        }
        for &fd in fds {
            self.read_bufs.unix_flush_fd(fd);
        }
        let mut pollfds: Vec<libc::pollfd> = fds
            .iter()
            .map(|&fd| libc::pollfd {
                fd: fd.as_raw(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `pollfds` is a valid contiguous writable array of `pollfds.len()` `libc::pollfd` items.
        let rc = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms as libc::c_int,
            )
        };
        if rc < 0 {
            return Err(SysError::last_os_error("poll"));
        }
        if rc == 0 {
            return Ok(Vec::new());
        }
        let mut ready = Vec::with_capacity(rc as usize);
        for (pfd, &fd) in pollfds.iter().zip(fds.iter()) {
            let rev = pfd.revents;
            if rev == 0 {
                continue;
            }
            let readable = (rev & libc::POLLIN) != 0;
            let hangup = (rev & libc::POLLHUP) != 0;
            let error = (rev & (libc::POLLERR | libc::POLLNVAL)) != 0;
            if readable || hangup || error {
                ready.push(PollReady {
                    fd,
                    readable,
                    hangup,
                    error,
                });
            }
        }
        Ok(ready)
    }

    fn open_pty(&mut self, echo: bool, nonblocking: bool) -> Result<(Fd, Fd), SysError> {
        tty::open_pty(echo, nonblocking)
    }

    fn setup_pty_child(&mut self, slave_fd: Fd) -> Result<(), SysError> {
        tty::setup_pty_child(slave_fd)
    }

    fn clone_to_tty(&mut self, tty_path: &NulFreeBytes) -> Result<ForkOutcome, SysError> {
        tty::clone_to_tty(tty_path)
    }
}

impl HostInfo for UnixWorld {
    fn pid(&self) -> Pid {
        // SAFETY: `getpid` is always safe and infallible on POSIX.
        Pid(unsafe { libc::getpid() })
    }

    fn ppid(&self) -> Pid {
        // SAFETY: `getppid` is always safe and infallible on POSIX.
        Pid(unsafe { libc::getppid() })
    }

    fn uid(&self) -> u32 {
        // SAFETY: `getuid` is always safe and infallible on POSIX.
        unsafe { libc::getuid() }
    }

    fn euid(&self) -> u32 {
        // SAFETY: `geteuid` is always safe and infallible on POSIX.
        unsafe { libc::geteuid() }
    }

    fn gid(&self) -> u32 {
        // SAFETY: `getgid` is always safe and infallible on POSIX.
        unsafe { libc::getgid() }
    }

    fn egid(&self) -> u32 {
        // SAFETY: `getegid` is always safe and infallible on POSIX.
        unsafe { libc::getegid() }
    }

    fn groups(&self) -> Vec<u32> {
        let own = self.gid();
        let mut list = vec![own];
        // SAFETY: With a size of 0, `getgroups` only returns how many groups there are.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut others = vec![0; usize::try_from(count).unwrap_or(0)];
        // SAFETY: `others` has room for `count` groups.
        let count = unsafe { libc::getgroups(count.max(0), others.as_mut_ptr()) };
        others.truncate(usize::try_from(count).unwrap_or(0));
        list.extend(others.into_iter().filter(|&group| group != own));
        list
    }

    fn group_name(&self, gid: u32) -> Option<SmallBytes> {
        tty::group_name(gid)
    }

    fn cpu_times_split(&self) -> (CpuTimes, CpuTimes) {
        (
            tty::cpu_times(libc::RUSAGE_SELF),
            tty::cpu_times(libc::RUSAGE_CHILDREN),
        )
    }

    fn hostname(&self) -> SmallBytes {
        tty::hostname()
    }

    fn realtime_now(&self) -> (i64, u32) {
        tty::realtime_now()
    }

    fn monotonic_now(&self) -> (i64, u32) {
        tty::monotonic_now()
    }

    fn get_nofile_limit(&self) -> Result<u64, SysError> {
        environ::get_nofile_limit()
    }

    fn set_nofile_limit(&mut self, s: u64, h: bool) -> Result<(), SysError> {
        environ::set_nofile_limit(s, h)
    }
}
