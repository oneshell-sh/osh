//! Directory-descriptor (`open_dir_fd` / `open_fd_at` / `unlink_at`) and fault-injection
//! helpers for [`super::MockWorld`].

use osh_core::{Fd, NulFreeBytes};

use crate::mock::{FdSlot, MockDesc, MockWorld};
use crate::types::{DirEntry, OpenFlags, SysError};

const MIN_MOCK_DIRFD: u32 = 10;

impl MockWorld {
    /// Forces [`crate::FdIo::fstat_fd`] to return `EIO` when `fail` is `true`.
    pub fn set_fail_fstat(&mut self, fail: bool) {
        self.fail_fstat = fail;
    }

    /// Replaces the buffered bytes available on virtual `STDIN` (FD 0).
    pub fn set_stdin(&mut self, bytes: &[u8]) {
        if let MockDesc::Buffer { data, offset, .. } = &mut self.descs[self.stdin_desc].desc {
            data.clear();
            data.extend_from_slice(bytes);
            *offset = 0;
        }
    }

    /// Returns bytes written to the initial virtual `STDOUT` buffer.
    #[must_use]
    pub fn stdout_bytes(&self) -> &[u8] {
        match &self.descs[self.stdout_desc].desc {
            MockDesc::Buffer { data, .. } => data.as_slice(),
            _ => &[],
        }
    }

    /// Returns bytes written to the initial virtual `STDERR` buffer.
    #[must_use]
    pub fn stderr_bytes(&self) -> &[u8] {
        match &self.descs[self.stderr_desc].desc {
            MockDesc::Buffer { data, .. } => data.as_slice(),
            _ => &[],
        }
    }

    /// Forces [`crate::FdIo::get_cloexec`] to return `EIO` when `fail` is `true`.
    pub fn set_fail_get_cloexec(&mut self, fail: bool) {
        self.fail_get_cloexec = fail;
    }

    /// Returns the `FD_CLOEXEC` flag for an open virtual descriptor, or `None` if closed.
    #[must_use]
    pub fn is_fd_cloexec(&self, fd: Fd) -> Option<bool> {
        self.fds.get(&fd).map(|s| s.cloexec)
    }

    /// Forces [`crate::FsOps::getcwd`] to return `ENOENT` when `fail` is `true`.
    pub fn set_fail_getcwd(&mut self, fail: bool) {
        self.fail_getcwd = fail;
    }

    /// Injects a one-shot `errno` failure on the next [`crate::FdIo::close_fd`] call
    /// targeting a virtual regular file descriptor (still releasing the FD slot).
    pub fn fail_next_file_close(&mut self, errno: i32) {
        self.fail_next_file_close = Some(errno);
    }

    /// Sets a deterministic `RLIMIT_NOFILE`-style upper bound (`fd < limit`) for `MockWorld`
    /// allocations so tests can exercise `EMFILE` rollback paths.
    pub fn set_max_fds(&mut self, limit: Option<u32>) {
        self.max_fds = limit;
    }

    /// Returns the number of currently open file descriptors in this `MockWorld`.
    #[must_use]
    pub fn open_fd_count(&self) -> usize {
        self.fds.len()
    }

    pub(super) fn open_dir_fd_impl(&mut self, path: &NulFreeBytes) -> Result<Fd, SysError> {
        let meta = self.stat_checked(path, true)?;
        if !meta.is_dir {
            return Err(SysError::new(libc::ENOTDIR, "open"));
        }
        let dir_path = normalize_mock_path(self.fs.cwd(), path.as_bytes());
        let desc_id = self.push_desc(MockDesc::Dir { path: dir_path });
        let fd = self.alloc_fd(MIN_MOCK_DIRFD)?;
        self.fds.insert(
            fd,
            FdSlot {
                desc_id,
                cloexec: true,
                nonblock: false,
            },
        );
        Ok(fd)
    }

    pub(super) fn open_fd_at_impl(
        &mut self,
        dirfd: Fd,
        name: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Fd, SysError> {
        let dir_path = self.dir_path_for_fd(dirfd, "openat")?;
        let full_path = normalize_mock_path(&dir_path, name.as_bytes());
        let full_nfb = NulFreeBytes::new(full_path.as_slice())
            .map_err(|_| SysError::new(libc::EINVAL, "openat"))?;
        let resolved = self.prepare_open_checked(&full_nfb, &full_path, flags, mode, "openat")?;
        let desc_id = self.push_desc(MockDesc::File {
            path: resolved,
            offset: 0,
            readable: flags.read || !flags.write,
            writable: flags.write,
            append: flags.append,
        });
        let fd = self.alloc_fd(0)?;
        self.fds.insert(
            fd,
            FdSlot {
                desc_id,
                cloexec: true,
                nonblock: flags.nonblock,
            },
        );
        Ok(fd)
    }

    pub(super) fn unlink_at_impl(
        &mut self,
        dirfd: Fd,
        name: &NulFreeBytes,
    ) -> Result<(), SysError> {
        let dir_path = self.dir_path_for_fd(dirfd, "unlinkat")?;
        let full_path = normalize_mock_path(&dir_path, name.as_bytes());
        if self.unlinked_paths.contains(&full_path) {
            return Err(SysError::new(libc::ENOENT, "unlinkat"));
        }
        let full_nfb = NulFreeBytes::new(full_path.as_slice())
            .map_err(|_| SysError::new(libc::EINVAL, "unlinkat"))?;
        let meta = self.fs.stat(&full_nfb, false)?;
        if meta.is_dir {
            return Err(SysError::new(libc::EISDIR, "unlinkat"));
        }
        self.unlinked_paths.insert(full_path);
        Ok(())
    }

    pub(super) fn prepare_open_checked(
        &mut self,
        path: &NulFreeBytes,
        norm_path: &[u8],
        flags: OpenFlags,
        mode: u32,
        ctx_label: &'static str,
    ) -> Result<Vec<u8>, SysError> {
        if self.unlinked_paths.contains(norm_path) {
            if !flags.create {
                return Err(SysError::new(libc::ENOENT, ctx_label));
            }
            let parent = parent_mock_dir(norm_path);
            let parent_nfb = NulFreeBytes::new(parent.as_slice())
                .map_err(|_| SysError::new(libc::EINVAL, ctx_label))?;
            if !self.fs.stat(&parent_nfb, true).is_ok_and(|m| m.is_dir) {
                return Err(SysError::new(libc::ENOENT, ctx_label));
            }
            self.unlinked_paths.remove(norm_path);
            self.fs.add_file(
                norm_path,
                Vec::new(),
                self.proc_tty.euid,
                self.proc_tty.egid,
                self.proc_tty.now(),
            );
            return Ok(norm_path.to_vec());
        }
        if flags.excl && self.fs.stat(path, false).is_ok() {
            return Err(SysError::new(libc::EEXIST, ctx_label));
        }
        self.fs.prepare_open(
            path,
            flags,
            mode,
            self.umask,
            (self.proc_tty.euid, self.proc_tty.egid),
            self.proc_tty.now(),
        )
    }

    pub(super) fn stat_checked(
        &self,
        path: &NulFreeBytes,
        follow_final: bool,
    ) -> Result<crate::types::FileMeta, SysError> {
        let norm = normalize_mock_path(self.fs.cwd(), path.as_bytes());
        if self.unlinked_paths.contains(&norm) {
            let label = if follow_final { "stat" } else { "lstat" };
            return Err(SysError::new(libc::ENOENT, label));
        }
        self.fs.stat(path, follow_final)
    }

    pub(super) fn read_dir_checked(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
        let base = normalize_mock_path(self.fs.cwd(), path.as_bytes());
        let mut entries = self.fs.read_dir(path)?;
        if !self.unlinked_paths.is_empty() {
            entries.retain(|ent| {
                let child = normalize_mock_path(&base, ent.name.as_bytes());
                !self.unlinked_paths.contains(&child)
            });
        }
        Ok(entries)
    }

    fn dir_path_for_fd(&self, dirfd: Fd, label: &'static str) -> Result<Vec<u8>, SysError> {
        let Some(&slot) = self.fds.get(&dirfd) else {
            return Err(SysError::new(libc::EBADF, label));
        };
        match &self.descs[slot.desc_id].desc {
            MockDesc::Dir { path } => Ok(path.clone()),
            _ => Err(SysError::new(libc::ENOTDIR, label)),
        }
    }
}

pub(super) fn normalize_mock_path(base: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    if !raw.starts_with(b"/") {
        for p in base.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
            parts.push(p);
        }
    }
    for p in raw.split(|&b| b == b'/') {
        match p {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return b"/".to_vec();
    }
    let mut out = Vec::new();
    for p in parts {
        out.push(b'/');
        out.extend_from_slice(p);
    }
    out
}

pub(super) fn parent_mock_dir(norm: &[u8]) -> Vec<u8> {
    match norm.iter().rposition(|&b| b == b'/') {
        Some(0) | None => b"/".to_vec(),
        Some(idx) => norm[..idx].to_vec(),
    }
}
