//! Deterministic, 100% safe, in-memory [`OsWorld`] implementation for parallel tests.

mod dirfd;
mod fs;
mod proc_tty;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};

use crate::mock::fs::MockFs;
use crate::mock::proc_tty::MockProcTty;
use crate::types::{
    DirEntry, FileMeta, ForkOutcome, KillTarget, OpenFlags, OsWorld, PollReady, SavedTermios,
    SigDisp, SignalSet, SpawnSpec, SysError, WaitOpts, WaitStatus,
};

/// Optional callback invoked on [`OsWorld::spawn_external`] inside [`MockWorld`].
pub type MockSpawnHook = Box<dyn FnMut(&SpawnSpec) -> Result<WaitStatus, SysError>>;

#[derive(Clone, Debug)]
struct MockPipe {
    buf: VecDeque<u8>,
    readers: usize,
    writers: usize,
}

#[derive(Clone, Debug)]
enum MockDesc {
    File {
        path: Vec<u8>,
        offset: usize,
        readable: bool,
        writable: bool,
        append: bool,
    },
    Dir {
        path: Vec<u8>,
    },
    PipeRead {
        pipe_id: usize,
    },
    PipeWrite {
        pipe_id: usize,
    },
    Buffer {
        data: Vec<u8>,
        offset: usize,
        readable: bool,
        writable: bool,
    },
}

#[derive(Clone, Debug)]
struct DescEntry {
    desc: MockDesc,
    refcount: usize,
}

#[derive(Copy, Clone, Debug)]
struct FdSlot {
    desc_id: usize,
    cloexec: bool,
}

/// 100% safe, in-memory [`OsWorld`] double with virtual files, pipes, FD table,
/// injectable signals, and deterministic process metadata.
pub struct MockWorld {
    fs: MockFs,
    proc_tty: MockProcTty,
    fds: BTreeMap<Fd, FdSlot>,
    descs: Vec<DescEntry>,
    pipes: Vec<MockPipe>,
    stdin_desc: usize,
    stdout_desc: usize,
    stderr_desc: usize,
    pending_signals: Box<AtomicU64>,
    signal_dispositions: BTreeMap<Signal, SigDisp>,
    sent_signals: Vec<(KillTarget, Signal)>,
    pid: Pid,
    next_child_pid: i32,
    umask: u32,
    spawned: Vec<SpawnSpec>,
    child_statuses: BTreeMap<Pid, WaitStatus>,
    queued_spawn_statuses: VecDeque<WaitStatus>,
    spawn_hook: Option<MockSpawnHook>,
    fail_fstat: bool,
    fail_get_cloexec: bool,
    fail_getcwd: bool,
    fail_next_file_close: Option<i32>,
    max_fds: Option<u32>,
    unlinked_paths: BTreeSet<Vec<u8>>,
}

impl fmt::Debug for MockWorld {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockWorld")
            .field("cwd", &String::from_utf8_lossy(self.fs.cwd()))
            .field("pid", &self.pid)
            .field("umask", &self.umask)
            .field("open_fds", &self.fds.len())
            .field("fs_entries", &self.fs.len())
            .field("spawned_count", &self.spawned.len())
            .field("has_spawn_hook", &self.spawn_hook.is_some())
            .finish()
    }
}

impl Default for MockWorld {
    fn default() -> Self {
        Self::new()
    }
}

impl MockWorld {
    /// Creates an empty in-memory `MockWorld` rooted at `/` with FDs 0, 1, and 2 open.
    #[must_use]
    pub fn new() -> Self {
        let descs = vec![
            DescEntry {
                desc: MockDesc::Buffer {
                    data: Vec::new(),
                    offset: 0,
                    readable: true,
                    writable: false,
                },
                refcount: 1,
            },
            DescEntry {
                desc: MockDesc::Buffer {
                    data: Vec::new(),
                    offset: 0,
                    readable: false,
                    writable: true,
                },
                refcount: 1,
            },
            DescEntry {
                desc: MockDesc::Buffer {
                    data: Vec::new(),
                    offset: 0,
                    readable: false,
                    writable: true,
                },
                refcount: 1,
            },
        ];

        let mut fds = BTreeMap::new();
        for (fd, desc_id) in [(Fd::STDIN, 0), (Fd::STDOUT, 1), (Fd::STDERR, 2)] {
            fds.insert(
                fd,
                FdSlot {
                    desc_id,
                    cloexec: false,
                },
            );
        }

        Self {
            fs: MockFs::new(),
            proc_tty: MockProcTty::new(),
            fds,
            descs,
            pipes: Vec::new(),
            stdin_desc: 0,
            stdout_desc: 1,
            stderr_desc: 2,
            pending_signals: Box::new(AtomicU64::new(0)),
            signal_dispositions: BTreeMap::new(),
            sent_signals: Vec::new(),
            pid: Pid(1000),
            next_child_pid: 1001,
            umask: 0o022,
            spawned: Vec::new(),
            child_statuses: BTreeMap::new(),
            queued_spawn_statuses: VecDeque::new(),
            spawn_hook: None,
            fail_fstat: false,
            fail_get_cloexec: false,
            fail_getcwd: false,
            fail_next_file_close: None,
            max_fds: None,
            unlinked_paths: BTreeSet::new(),
        }
    }

    fn alloc_fd(&self, min_fd: u32) -> Result<Fd, SysError> {
        let mut candidate = min_fd;
        loop {
            if self.max_fds.is_some_and(|lim| candidate >= lim) {
                return Err(SysError::new(libc::EMFILE, "fd"));
            }
            let raw = i32::try_from(candidate).map_err(|_| SysError::new(libc::EMFILE, "fd"))?;
            let fd = Fd::new(raw).map_err(|_| SysError::new(libc::EMFILE, "fd"))?;
            if !self.fds.contains_key(&fd) {
                return Ok(fd);
            }
            candidate = candidate
                .checked_add(1)
                .ok_or_else(|| SysError::new(libc::EMFILE, "fd"))?;
        }
    }

    fn push_desc(&mut self, desc: MockDesc) -> usize {
        let id = self.descs.len();
        self.descs.push(DescEntry { desc, refcount: 1 });
        id
    }

    fn retain_desc(&mut self, desc_id: usize) {
        let entry = &mut self.descs[desc_id];
        entry.refcount += 1;
        match entry.desc {
            MockDesc::PipeRead { pipe_id } => self.pipes[pipe_id].readers += 1,
            MockDesc::PipeWrite { pipe_id } => self.pipes[pipe_id].writers += 1,
            MockDesc::File { .. } | MockDesc::Dir { .. } | MockDesc::Buffer { .. } => {}
        }
    }

    fn release_desc(&mut self, desc_id: usize) {
        let entry = &mut self.descs[desc_id];
        entry.refcount = entry.refcount.saturating_sub(1);
        match entry.desc {
            MockDesc::PipeRead { pipe_id } => {
                self.pipes[pipe_id].readers = self.pipes[pipe_id].readers.saturating_sub(1);
            }
            MockDesc::PipeWrite { pipe_id } => {
                self.pipes[pipe_id].writers = self.pipes[pipe_id].writers.saturating_sub(1);
            }
            MockDesc::File { .. } | MockDesc::Dir { .. } | MockDesc::Buffer { .. } => {}
        }
    }

    fn alloc_child_pid(&mut self) -> Pid {
        let pid = Pid(self.next_child_pid);
        self.next_child_pid += 1;
        pid
    }
}

impl OsWorld for MockWorld {
    fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError> {
        let pipe_id = self.pipes.len();
        self.pipes.push(MockPipe {
            buf: VecDeque::new(),
            readers: 1,
            writers: 1,
        });
        let rfd = self.alloc_fd(0)?;
        let wfd = self.alloc_fd(rfd.as_u32() + 1)?;
        let read_desc = self.push_desc(MockDesc::PipeRead { pipe_id });
        let write_desc = self.push_desc(MockDesc::PipeWrite { pipe_id });
        self.fds.insert(
            rfd,
            FdSlot {
                desc_id: read_desc,
                cloexec: true,
            },
        );
        self.fds.insert(
            wfd,
            FdSlot {
                desc_id: write_desc,
                cloexec: true,
            },
        );
        Ok((rfd, wfd))
    }

    fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError> {
        let Some(&slot) = self.fds.get(&fd) else {
            return Err(SysError::new(libc::EBADF, "dup_high_cloexec"));
        };
        let target = self.alloc_fd(min_fd.as_u32())?;
        self.retain_desc(slot.desc_id);
        self.fds.insert(
            target,
            FdSlot {
                desc_id: slot.desc_id,
                cloexec: true,
            },
        );
        Ok(target)
    }

    fn open_fd(
        &mut self,
        path: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Fd, SysError> {
        let norm = dirfd::normalize_mock_path(self.fs.cwd(), path.as_bytes());
        let resolved = self.prepare_open_checked(path, &norm, flags, mode, "open")?;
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
                cloexec: flags.cloexec,
            },
        );
        Ok(fd)
    }

    fn open_dir_fd(&mut self, path: &NulFreeBytes) -> Result<Fd, SysError> {
        self.open_dir_fd_impl(path)
    }

    fn open_fd_at(
        &mut self,
        dirfd_fd: Fd,
        name: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Fd, SysError> {
        self.open_fd_at_impl(dirfd_fd, name, flags, mode)
    }

    fn unlink_at(&mut self, dirfd_fd: Fd, name: &NulFreeBytes) -> Result<(), SysError> {
        self.unlink_at_impl(dirfd_fd, name)
    }

    fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError> {
        let Some(&from_slot) = self.fds.get(&from) else {
            return Err(SysError::new(libc::EBADF, "dup2"));
        };
        if from == to {
            return Ok(());
        }
        if let Some(old_slot) = self.fds.remove(&to) {
            self.release_desc(old_slot.desc_id);
        }
        self.retain_desc(from_slot.desc_id);
        self.fds.insert(
            to,
            FdSlot {
                desc_id: from_slot.desc_id,
                cloexec: false,
            },
        );
        Ok(())
    }

    fn close_fd(&mut self, fd: Fd) -> Result<(), SysError> {
        let Some(slot) = self.fds.remove(&fd) else {
            return Err(SysError::new(libc::EBADF, "close"));
        };
        let is_file = matches!(self.descs[slot.desc_id].desc, MockDesc::File { .. });
        self.release_desc(slot.desc_id);
        self.proc_tty.on_close_fd(fd);
        if is_file && let Some(errno) = self.fail_next_file_close.take() {
            return Err(SysError::new(errno, "close"));
        }
        Ok(())
    }

    fn set_cloexec(&mut self, fd: Fd, cloexec: bool) -> Result<(), SysError> {
        let Some(slot) = self.fds.get_mut(&fd) else {
            return Err(SysError::new(libc::EBADF, "fcntl(F_SETFD)"));
        };
        slot.cloexec = cloexec;
        Ok(())
    }

    fn get_cloexec(&self, fd: Fd) -> Result<bool, SysError> {
        if self.fail_get_cloexec {
            return Err(SysError::new(libc::EIO, "fcntl(F_GETFD)"));
        }
        self.fds
            .get(&fd)
            .map(|s| s.cloexec)
            .ok_or_else(|| SysError::new(libc::EBADF, "fcntl(F_GETFD)"))
    }

    fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError> {
        let Some(&slot) = self.fds.get(&fd) else {
            return Err(SysError::new(libc::EBADF, "read"));
        };
        match &mut self.descs[slot.desc_id].desc {
            MockDesc::PipeRead { pipe_id } => {
                let pipe = &mut self.pipes[*pipe_id];
                if pipe.buf.is_empty() {
                    return if pipe.writers == 0 {
                        Ok(0)
                    } else {
                        Err(SysError::new(libc::EAGAIN, "read"))
                    };
                }
                let n = buf.len().min(pipe.buf.len());
                for byte in &mut buf[..n] {
                    *byte = pipe.buf.pop_front().expect("checked pipe length");
                }
                Ok(n)
            }
            MockDesc::PipeWrite { .. } => Err(SysError::new(libc::EBADF, "read")),
            MockDesc::Dir { .. } => Err(SysError::new(libc::EISDIR, "read")),
            MockDesc::File {
                path,
                offset,
                readable,
                ..
            } => {
                if !*readable {
                    return Err(SysError::new(libc::EBADF, "read"));
                }
                let data = self
                    .fs
                    .file_bytes(path)
                    .ok_or_else(|| SysError::new(libc::EBADF, "read"))?;
                let avail = data.get(*offset..).unwrap_or(&[]);
                let n = buf.len().min(avail.len());
                buf[..n].copy_from_slice(&avail[..n]);
                *offset += n;
                Ok(n)
            }
            MockDesc::Buffer {
                data,
                offset,
                readable,
                ..
            } if *readable => {
                let avail = data.get(*offset..).unwrap_or(&[]);
                let n = buf.len().min(avail.len());
                buf[..n].copy_from_slice(&avail[..n]);
                *offset += n;
                Ok(n)
            }
            MockDesc::Buffer { .. } => Err(SysError::new(libc::EBADF, "read")),
        }
    }

    fn seek_fd_rel(&mut self, fd: Fd, delta: i64) -> Result<u64, SysError> {
        let slot = *self
            .fds
            .get(&fd)
            .ok_or_else(|| SysError::new(libc::EBADF, "lseek"))?;
        let offset = match &mut self.descs[slot.desc_id].desc {
            MockDesc::File { offset, .. } | MockDesc::Buffer { offset, .. } => offset,
            _ => return Err(SysError::new(libc::ESPIPE, "lseek")),
        };
        let next = (*offset as i128)
            .checked_add(i128::from(delta))
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| SysError::new(libc::EINVAL, "lseek"))?;
        *offset = next;
        Ok(next as u64)
    }

    fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError> {
        let Some(&slot) = self.fds.get(&fd) else {
            return Err(SysError::new(libc::EBADF, "write"));
        };
        match &mut self.descs[slot.desc_id].desc {
            MockDesc::PipeWrite { pipe_id } => {
                let pipe = &mut self.pipes[*pipe_id];
                if pipe.readers == 0 {
                    return Err(SysError::new(libc::EPIPE, "write"));
                }
                pipe.buf.extend(buf);
                Ok(buf.len())
            }
            MockDesc::PipeRead { .. } | MockDesc::Dir { .. } => {
                Err(SysError::new(libc::EBADF, "write"))
            }
            MockDesc::File {
                path,
                offset,
                writable,
                append,
                ..
            } => {
                if !*writable {
                    return Err(SysError::new(libc::EBADF, "write"));
                }
                let Some(data) = self.fs.file_bytes_mut(path) else {
                    return Err(SysError::new(libc::EBADF, "write"));
                };
                if *append {
                    *offset = data.len();
                }
                let end = *offset + buf.len();
                if end > data.len() {
                    data.resize(end, 0);
                }
                data[*offset..end].copy_from_slice(buf);
                *offset = end;
                Ok(buf.len())
            }
            MockDesc::Buffer {
                data,
                offset,
                writable,
                ..
            } => {
                if !*writable {
                    return Err(SysError::new(libc::EBADF, "write"));
                }
                data.extend_from_slice(buf);
                *offset = data.len();
                Ok(buf.len())
            }
        }
    }

    fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError> {
        self.spawned.push(spec.clone());
        let status = if let Some(hook) = self.spawn_hook.as_mut() {
            hook(spec)?
        } else {
            self.queued_spawn_statuses
                .pop_front()
                .unwrap_or(WaitStatus::Exited(ExitStatus::SUCCESS))
        };
        let child = self.alloc_child_pid();
        self.child_statuses.insert(child, status);
        Ok(child)
    }

    fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError> {
        Err(SysError::new(libc::ENOSYS, "fork_subshell"))
    }

    fn exit_subshell(&mut self, status: ExitStatus) -> ! {
        panic!(
            "MockWorld::exit_subshell called with status {}",
            status.code()
        );
    }

    fn wait_pid(&mut self, pid: Pid, _opts: WaitOpts) -> Result<WaitStatus, SysError> {
        match self.child_statuses.get(&pid).copied() {
            None => Err(SysError::new(libc::ECHILD, "waitpid")),
            Some(WaitStatus::Running) => Ok(WaitStatus::Running),
            Some(status @ WaitStatus::Stopped(_)) => Ok(status),
            Some(terminal) => {
                self.child_statuses.remove(&pid);
                Ok(terminal)
            }
        }
    }

    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
        self.sent_signals.push((target, sig));
        if matches!(target, KillTarget::Pid(p) if p == self.pid)
            && self.signal_disposition(sig) == SigDisp::Catch
        {
            self.inject_signal(sig);
        }
        Ok(())
    }

    fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError> {
        if !(1..=63).contains(&sig.0) {
            return Err(SysError::new(libc::EINVAL, "sigaction"));
        }
        self.signal_dispositions.insert(sig, disp);
        Ok(())
    }

    fn take_pending_signals(&mut self) -> SignalSet {
        let raw = self.pending_signals.swap(0, Ordering::AcqRel);
        SignalSet::from_raw(raw)
    }

    fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet {
        let bits = mask.as_raw();
        let prev = self.pending_signals.fetch_and(!bits, Ordering::AcqRel);
        SignalSet::from_raw(prev & bits)
    }

    fn pending_signals_atomic(&self) -> &std::sync::atomic::AtomicU64 {
        &self.pending_signals
    }

    fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError> {
        self.relay_fds(&[input], outputs)
    }

    fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError> {
        self.relay_fds(inputs, &[output])
    }

    fn getcwd(&self) -> Result<NulFreeBytes, SysError> {
        if self.fail_getcwd {
            return Err(SysError::new(libc::ENOENT, "getcwd"));
        }
        NulFreeBytes::new(self.fs.cwd().to_vec()).map_err(|_| SysError::new(libc::EINVAL, "getcwd"))
    }

    fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        self.fs.chdir(path)
    }

    fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError> {
        if self.fail_fstat {
            return Err(SysError::new(libc::EIO, "fstat"));
        }
        let slot = self
            .fds
            .get(&fd)
            .ok_or_else(|| SysError::new(libc::EBADF, "fstat"))?;
        match &self.descs[slot.desc_id].desc {
            MockDesc::File { path, .. } | MockDesc::Dir { path } => self.fs.stat_resolved(path),
            MockDesc::PipeRead { pipe_id } | MockDesc::PipeWrite { pipe_id } => Ok(FileMeta {
                mode: 0o010_600,
                dev: 0x5049_5045,
                ino: (*pipe_id as u64) + 1,
                nlink: 1,
                ..FileMeta::default()
            }),
            MockDesc::Buffer { .. } => Err(SysError::new(libc::EINVAL, "fstat")),
        }
    }
    fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError> {
        let slot = *self
            .fds
            .get(&fd)
            .ok_or_else(|| SysError::new(libc::EBADF, "ftruncate"))?;
        match &mut self.descs[slot.desc_id].desc {
            MockDesc::File {
                path,
                writable: true,
                offset,
                ..
            } => {
                self.fs.truncate_resolved(path, len)?;
                *offset = (*offset).min(len as usize);
                Ok(())
            }
            _ => Err(SysError::new(libc::EBADF, "ftruncate")),
        }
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

    fn pid(&self) -> Pid {
        self.pid
    }

    fn umask(&mut self, mask: Option<u32>) -> u32 {
        let prev = self.umask;
        if let Some(m) = mask {
            self.umask = m & 0o777;
        }
        prev
    }

    fn isatty(&self, fd: Fd) -> bool {
        self.proc_tty.isatty(fd, self.fds.contains_key(&fd))
    }

    fn ttyname(&self, fd: Fd) -> Option<SmallBytes> {
        self.proc_tty.ttyname(fd, self.fds.contains_key(&fd))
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

    fn flock_fd(&mut self, _fd: Fd, _exclusive: bool) -> Result<(), SysError> {
        Ok(())
    }

    fn fcntl_lock_fd(
        &mut self,
        fd: Fd,
        _exclusive: bool,
        _blocking: bool,
    ) -> Result<bool, SysError> {
        if !self.fds.contains_key(&fd) {
            return Err(SysError::new(libc::EBADF, "fcntl(F_SETLK)"));
        }
        Ok(true)
    }
}
