//! Deterministic identity, wall-clock, job-control, and virtual TTY state for [`MockWorld`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

use osh_core::{Fd, Pgid, Pid, Signal, SmallBytes};

use crate::mock::{MockSpawnHook, MockWorld};
use crate::types::{
    KillTarget, SavedTermios, SavedTermiosInner, SigDisp, SignalSet, SpawnSpec, SysError,
    WaitStatus,
};

#[derive(Clone, Debug)]
pub(super) struct MockProcTty {
    pub ppid: Pid,
    pub uid: u32,
    pub euid: u32,
    pub gid: u32,
    pub egid: u32,
    pub hostname: SmallBytes,
    pub realtime_sec: i64,
    pub realtime_nsec: u32,
    pub pgids: BTreeMap<Pid, Pgid>,
    pub fg_pgrps: BTreeMap<Fd, Pgid>,
    pub tty_names: BTreeMap<Fd, SmallBytes>,
    pub term_sizes: BTreeMap<Fd, (u16, u16)>,
    pub raw_fds: BTreeSet<Fd>,
}

impl MockProcTty {
    pub(super) fn new() -> Self {
        Self {
            ppid: Pid(1),
            uid: 1000,
            euid: 1000,
            gid: 1000,
            egid: 1000,
            hostname: SmallBytes::from_slice(b"mockhost"),
            realtime_sec: 1_700_000_000,
            realtime_nsec: 0,
            pgids: BTreeMap::new(),
            fg_pgrps: BTreeMap::new(),
            tty_names: BTreeMap::new(),
            term_sizes: BTreeMap::new(),
            raw_fds: BTreeSet::new(),
        }
    }

    #[inline]
    pub(super) fn now(&self) -> (i64, u32) {
        (self.realtime_sec, self.realtime_nsec)
    }

    pub(super) fn isatty(&self, fd: Fd, fd_open: bool) -> bool {
        fd_open && self.tty_names.contains_key(&fd)
    }

    pub(super) fn ttyname(&self, fd: Fd, fd_open: bool) -> Option<SmallBytes> {
        if !fd_open {
            return None;
        }
        self.tty_names.get(&fd).cloned()
    }

    pub(super) fn setpgid(&mut self, self_pid: Pid, pid: Pid, pgid: Pgid) -> Result<(), SysError> {
        if pid.0 < 0 || pgid.0 < 0 {
            return Err(SysError::new(libc::EINVAL, "setpgid"));
        }
        let target_pid = if pid.0 == 0 { self_pid } else { pid };
        let target_pgid = if pgid.0 == 0 {
            Pgid(target_pid.0)
        } else {
            pgid
        };
        self.pgids.insert(target_pid, target_pgid);
        Ok(())
    }

    pub(super) fn tcgetpgrp(&self, self_pid: Pid, fd: Fd, fd_open: bool) -> Result<Pgid, SysError> {
        if !fd_open {
            return Err(SysError::new(libc::EBADF, "tcgetpgrp"));
        }
        if !self.tty_names.contains_key(&fd) {
            return Err(SysError::new(libc::ENOTTY, "tcgetpgrp"));
        }
        Ok(self.fg_pgrps.get(&fd).copied().unwrap_or(Pgid(self_pid.0)))
    }

    pub(super) fn tcsetpgrp(&mut self, fd: Fd, fd_open: bool, pgid: Pgid) -> Result<(), SysError> {
        if !fd_open {
            return Err(SysError::new(libc::EBADF, "tcsetpgrp"));
        }
        if !self.tty_names.contains_key(&fd) {
            return Err(SysError::new(libc::ENOTTY, "tcsetpgrp"));
        }
        if pgid.0 <= 0 {
            return Err(SysError::new(libc::EINVAL, "tcsetpgrp"));
        }
        self.fg_pgrps.insert(fd, pgid);
        Ok(())
    }

    pub(super) fn term_size(&self, fd: Fd, fd_open: bool) -> Option<(u16, u16)> {
        if !fd_open {
            return None;
        }
        self.term_sizes.get(&fd).copied()
    }

    pub(super) fn raw_mode_enter(
        &mut self,
        fd: Fd,
        fd_open: bool,
    ) -> Result<SavedTermios, SysError> {
        if !fd_open {
            return Err(SysError::new(libc::EBADF, "tcgetattr"));
        }
        if !self.tty_names.contains_key(&fd) {
            return Err(SysError::new(libc::ENOTTY, "tcgetattr"));
        }
        let was_raw = self.raw_fds.contains(&fd);
        self.raw_fds.insert(fd);
        Ok(SavedTermios::from_mock(was_raw))
    }

    pub(super) fn raw_mode_restore(
        &mut self,
        fd: Fd,
        fd_open: bool,
        saved: &SavedTermios,
    ) -> Result<(), SysError> {
        if !fd_open {
            return Err(SysError::new(libc::EBADF, "tcsetattr"));
        }
        if !self.tty_names.contains_key(&fd) {
            return Err(SysError::new(libc::ENOTTY, "tcsetattr"));
        }
        let SavedTermiosInner::Mock { was_raw } = saved.inner else {
            return Err(SysError::new(libc::EINVAL, "tcsetattr"));
        };
        if was_raw {
            self.raw_fds.insert(fd);
        } else {
            self.raw_fds.remove(&fd);
        }
        Ok(())
    }

    pub(super) fn on_close_fd(&mut self, fd: Fd) {
        self.tty_names.remove(&fd);
        self.term_sizes.remove(&fd);
        self.fg_pgrps.remove(&fd);
        self.raw_fds.remove(&fd);
    }
}

impl MockWorld {
    /// Sets the deterministic process ID reported by [`crate::OsWorld::pid`].
    pub fn set_pid(&mut self, pid: Pid) {
        self.pid = pid;
    }

    /// Inserts or replaces a virtual directory (creating parent directories as needed).
    pub fn add_dir(&mut self, path: impl AsRef<[u8]>) {
        self.fs.add_dir(
            path.as_ref(),
            self.proc_tty.euid,
            self.proc_tty.egid,
            self.proc_tty.now(),
        );
    }

    /// Inserts or replaces a virtual regular file (creating parent directories as needed).
    pub fn add_file(&mut self, path: impl AsRef<[u8]>, content: impl Into<Vec<u8>>) {
        self.fs.add_file(
            path.as_ref(),
            content.into(),
            self.proc_tty.euid,
            self.proc_tty.egid,
            self.proc_tty.now(),
        );
    }

    /// Inserts or replaces a virtual symbolic link.
    pub fn add_symlink(&mut self, path: impl AsRef<[u8]>, target: impl AsRef<[u8]>) {
        self.fs.add_symlink(
            path.as_ref(),
            target.as_ref(),
            self.proc_tty.euid,
            self.proc_tty.egid,
            self.proc_tty.now(),
        );
    }

    /// Reads the raw bytes of a virtual regular file if present.
    #[must_use]
    pub fn virtual_file(&self, path: impl AsRef<[u8]>) -> Option<&[u8]> {
        self.fs.virtual_file(path.as_ref())
    }

    /// Injects a pending signal into the boxed `AtomicU64` bitmask visible via
    /// [`crate::OsWorld::pending_signals_ptr`] and [`crate::OsWorld::take_pending_signals`].
    pub fn inject_signal(&self, sig: Signal) {
        if let Some(bit) = SignalSet::bit_for(sig) {
            self.pending_signals.fetch_or(bit, Ordering::Release);
        }
    }

    /// Returns the configured disposition for `sig` (defaulting to [`SigDisp::Default`]).
    #[must_use]
    pub fn signal_disposition(&self, sig: Signal) -> SigDisp {
        self.signal_dispositions
            .get(&sig)
            .copied()
            .unwrap_or(SigDisp::Default)
    }

    /// Returns all signals sent via [`crate::OsWorld::send_signal`].
    #[must_use]
    pub fn sent_signals(&self) -> &[(KillTarget, Signal)] {
        &self.sent_signals
    }

    /// Returns all [`SpawnSpec`] requests recorded by [`crate::OsWorld::spawn_external`].
    #[must_use]
    pub fn spawned(&self) -> &[SpawnSpec] {
        &self.spawned
    }

    /// Queues a [`WaitStatus`] returned for the next [`crate::OsWorld::spawn_external`] call.
    pub fn queue_spawn_status(&mut self, status: WaitStatus) {
        self.queued_spawn_statuses.push_back(status);
    }

    /// Installs a custom hook invoked on every [`crate::OsWorld::spawn_external`] call.
    pub fn set_spawn_hook(&mut self, hook: MockSpawnHook) {
        self.spawn_hook = Some(hook);
    }

    /// Sets the deterministic parent process ID reported by [`crate::OsWorld::ppid`].
    pub fn set_ppid(&mut self, ppid: Pid) {
        self.proc_tty.ppid = ppid;
    }

    /// Sets the real and effective user/group IDs reported by `MockWorld`.
    pub fn set_ids(&mut self, uid: u32, euid: u32, gid: u32, egid: u32) {
        self.proc_tty.uid = uid;
        self.proc_tty.euid = euid;
        self.proc_tty.gid = gid;
        self.proc_tty.egid = egid;
    }

    /// Sets the deterministic hostname reported by [`crate::OsWorld::hostname`].
    pub fn set_hostname(&mut self, hostname: impl AsRef<[u8]>) {
        self.proc_tty.hostname = SmallBytes::from_slice(hostname.as_ref());
    }

    /// Sets the deterministic wall-clock time `(seconds, nanoseconds)` reported by
    /// [`crate::OsWorld::realtime_now`].
    pub fn set_realtime(&mut self, sec: i64, nsec: u32) {
        self.proc_tty.realtime_sec = sec;
        self.proc_tty.realtime_nsec = nsec.min(999_999_999);
    }

    /// Marks `fd` as a virtual terminal with device path `name`.
    pub fn set_tty(&mut self, fd: Fd, name: impl AsRef<[u8]>) {
        self.proc_tty
            .tty_names
            .insert(fd, SmallBytes::from_slice(name.as_ref()));
    }

    /// Removes virtual terminal status from `fd`.
    pub fn clear_tty(&mut self, fd: Fd) {
        self.proc_tty.tty_names.remove(&fd);
        self.proc_tty.fg_pgrps.remove(&fd);
        self.proc_tty.raw_fds.remove(&fd);
    }

    /// Configures the virtual terminal window size `(cols, rows)` returned by
    /// [`crate::OsWorld::term_size`].
    pub fn set_term_size(&mut self, fd: Fd, cols: u16, rows: u16) {
        self.proc_tty.term_sizes.insert(fd, (cols, rows));
    }

    /// Returns `true` if `fd` is currently in raw terminal mode.
    #[must_use]
    pub fn is_raw_mode(&self, fd: Fd) -> bool {
        self.proc_tty.raw_fds.contains(&fd)
    }

    /// Returns the virtual process group assigned to `pid` via [`crate::OsWorld::setpgid`].
    #[must_use]
    pub fn pgid_of(&self, pid: Pid) -> Option<Pgid> {
        self.proc_tty.pgids.get(&pid).copied()
    }

    /// Updates `mtime_sec` and `mtime_nsec` on a virtual filesystem node.
    pub fn set_file_mtime(
        &mut self,
        path: impl AsRef<[u8]>,
        mtime_sec: i64,
        mtime_nsec: i64,
    ) -> bool {
        self.fs.set_mtime(path.as_ref(), mtime_sec, mtime_nsec)
    }

    /// Updates `dev` and `ino` on a virtual filesystem node (for testing `-ef` / `zsh/stat`).
    pub fn set_file_dev_ino(&mut self, path: impl AsRef<[u8]>, dev: u64, ino: u64) -> bool {
        self.fs.set_dev_ino(path.as_ref(), dev, ino)
    }

    /// Updates `uid` and `gid` on a virtual filesystem node.
    pub fn set_file_owner(&mut self, path: impl AsRef<[u8]>, uid: u32, gid: u32) -> bool {
        self.fs.set_owner(path.as_ref(), uid, gid)
    }

    /// Updates `nlink` on a virtual filesystem node.
    pub fn set_file_nlink(&mut self, path: impl AsRef<[u8]>, nlink: u64) -> bool {
        self.fs.set_nlink(path.as_ref(), nlink)
    }
}
