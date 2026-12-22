//! `FsOps`, `TtyOps`, and `HostInfo` implementations for [`MockWorld`].

use osh_core::{Fd, NulFreeBytes, Pgid, Pid, SmallBytes};

use super::MockWorld;
use crate::types::{
    DirEntry, FileMeta, FsOps, HostInfo, PollReady, SavedTermios, SysError, TtyOps,
};

impl FsOps for MockWorld {
    fn getcwd(&self) -> Result<NulFreeBytes, SysError> {
        if self.fail_getcwd {
            return Err(SysError::new(libc::ENOENT, "getcwd"));
        }
        NulFreeBytes::new(self.fs.cwd().to_vec()).map_err(|_| SysError::invalid("getcwd"))
    }

    fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        self.fs.chdir(path)
    }

    fn rename_path(&mut self, from: &NulFreeBytes, to: &NulFreeBytes) -> Result<(), SysError> {
        let from_norm = super::dirfd::normalize_mock_path(self.fs.cwd(), from.as_bytes());
        let to_norm = super::dirfd::normalize_mock_path(self.fs.cwd(), to.as_bytes());
        if self.unlinked_paths.contains(&from_norm) {
            return Err(SysError::new(libc::ENOENT, "rename"));
        }
        let to_parent = super::dirfd::parent_mock_dir(&to_norm);
        if self.unlinked_paths.contains(&to_parent) {
            return Err(SysError::new(libc::ENOENT, "rename"));
        }
        let to_is_unlinked = self.unlinked_paths.contains(&to_norm);
        self.fs.rename_path(&from_norm, &to_norm, to_is_unlinked)?;
        self.unlinked_paths.remove(&to_norm);
        Ok(())
    }

    fn unlink_path(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        let norm = super::dirfd::normalize_mock_path(self.fs.cwd(), path.as_bytes());
        if self.unlinked_paths.contains(&norm) {
            return Err(SysError::new(libc::ENOENT, "unlink"));
        }
        let meta = self.fs.stat(path, false)?;
        if meta.is_dir {
            return Err(SysError::new(libc::EISDIR, "unlink"));
        }
        self.unlinked_paths.insert(norm);
        Ok(())
    }

    fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        self.stat_checked(path, true)
    }

    fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        self.stat_checked(path, false)
    }

    fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
        self.read_dir_checked(path)
    }

    fn umask(&mut self, mask: Option<u32>) -> u32 {
        let prev = self.umask;
        if let Some(m) = mask {
            self.umask = m & 0o777;
        }
        prev
    }

    fn get_xattr(
        &self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<Vec<u8>, SysError> {
        self.fs.get_xattr(path, name, follow_symlinks)
    }

    fn set_xattr(
        &mut self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        value: &[u8],
        follow_symlinks: bool,
    ) -> Result<(), SysError> {
        self.fs.set_xattr(path, name, value, follow_symlinks)
    }

    fn remove_xattr(
        &mut self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<(), SysError> {
        self.fs.remove_xattr(path, name, follow_symlinks)
    }

    fn list_xattr(
        &self,
        path: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<Vec<SmallBytes>, SysError> {
        self.fs.list_xattr(path, follow_symlinks)
    }
}

impl TtyOps for MockWorld {
    fn isatty(&self, fd: Fd) -> bool {
        self.proc_tty.isatty(fd, self.fds.contains_key(&fd))
    }

    fn ttyname(&self, fd: Fd) -> Option<SmallBytes> {
        self.proc_tty.ttyname(fd, self.fds.contains_key(&fd))
    }

    fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError> {
        self.proc_tty.setpgid(self.pid, pid, pgid)
    }

    fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError> {
        self.proc_tty
            .tcgetpgrp(self.pid, fd, self.fds.contains_key(&fd))
    }

    fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError> {
        self.proc_tty
            .tcsetpgrp(fd, self.fds.contains_key(&fd), pgid)
    }

    fn term_size(&self, fd: Fd) -> Option<(u16, u16)> {
        self.proc_tty.term_size(fd, self.fds.contains_key(&fd))
    }

    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        self.proc_tty.raw_mode_enter(fd, self.fds.contains_key(&fd))
    }

    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        self.proc_tty
            .raw_mode_restore(fd, self.fds.contains_key(&fd), saved)
    }

    fn poll_readable(&mut self, fds: &[Fd], _timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
        Ok(self.poll_readable_impl(fds))
    }
}

impl HostInfo for MockWorld {
    fn pid(&self) -> Pid {
        self.pid
    }

    fn ppid(&self) -> Pid {
        self.proc_tty.ppid
    }

    fn uid(&self) -> u32 {
        self.proc_tty.uid
    }

    fn euid(&self) -> u32 {
        self.proc_tty.euid
    }

    fn gid(&self) -> u32 {
        self.proc_tty.gid
    }

    fn egid(&self) -> u32 {
        self.proc_tty.egid
    }

    fn hostname(&self) -> SmallBytes {
        self.proc_tty.hostname.clone()
    }

    fn realtime_now(&self) -> (i64, u32) {
        self.proc_tty.now()
    }

    fn monotonic_now(&self) -> (i64, u32) {
        self.realtime_now()
    }
}

impl crate::types::NetOps for MockWorld {}
