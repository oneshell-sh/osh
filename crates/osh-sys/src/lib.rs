//! Sole OS syscall, process, file descriptor, and async-signal-safe signal boundary for `osh`.
//!
//! All other crates outside `osh-sys` and `osh-jit` enforce `#![forbid(unsafe_code)]`
//! and interact with the operating system strictly through [`OsWorld`].

mod collate;
pub mod dir_trust;
pub mod locale;
pub mod mmap;
pub mod mock;
#[cfg(unix)]
mod read_buf;
#[cfg(unix)]
#[path = "unix/resource.rs"]
pub mod resource;
pub mod signal;
pub mod types;
#[cfg(unix)]
mod tz;
#[cfg(unix)]
pub mod unix;
mod util;

pub use dir_trust::{TrustedDir, TrustedDirEntry};
pub use locale::{
    CollateLocale, LocalCivilTime, encode_unicode_for_locale, format_strftime_with_tz,
    local_civil_time, locale_decimal_point, u32_to_utf8_bytes,
};
pub use mmap::ReadOnlyMmap;
pub use mock::{MockSpawnHook, MockWorld};
pub use signal::SignalBridge;
/// Origin for [`FdIo::seek_fd`] (`SEEK_SET`, `SEEK_CUR`, `SEEK_END`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SeekWhence {
    Start,
    Current,
    End,
}

/// File kind reported directly by `readdir` (`d_type`) without an extra `stat`/`lstat`.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub enum DirEntryKind {
    File,
    Dir,
    Symlink,
    Other,
    #[default]
    Unknown,
}

#[cfg(unix)]
pub use resource::{
    CtypeLocale, MbStep, RlimitKind, eaccess_exec, get_rlimit as get_resource_limit,
    set_rlimit as set_resource_limit,
};
pub use types::{
    CpuTimes, DirEntry, FdAction, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, NetOps,
    OpenFlags, OsWorld, PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet,
    SignalSetIter, SpawnSpec, SysError, SysErrorKind, TcpEndpointInfo, TtyOps, WaitOpts,
    WaitStatus, errno_from_name,
};
#[cfg(unix)]
pub use unix::dl::{BashStrmatchFn, LoadedBuiltins, register_bash_strmatch};
pub use unix::{
    AgentCaptureOutcome, MAX_INLINE_CAPTURE, UnixWorld, os_environ_count, stack_bounds,
    visit_os_environ,
};
#[cfg(unix)]
pub use unix::{user_home_for_name, username_for_uid};
#[cfg(not(unix))]
#[must_use]
pub fn username_for_uid(_uid: u32) -> Option<Vec<u8>> {
    None
}
#[cfg(not(unix))]
#[must_use]
pub fn user_home_for_name(_name: &[u8]) -> Option<Vec<u8>> {
    None
}
#[cfg(unix)]
pub use util::{absolutize_path, write_all_fd};

#[cfg(test)]
mod tests_ext;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::ptr;

    use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal};

    use super::*;

    fn nfb(s: &str) -> NulFreeBytes {
        NulFreeBytes::new(s).expect("test literal has no interior NUL")
    }

    fn read_to_eof<W: OsWorld>(world: &mut W, fd: Fd) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            match world.read_fd(fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.is_interrupted() => continue,
                Err(e) => panic!("unexpected read_fd error: {e}"),
            }
        }
        out
    }

    #[test]
    fn signal_set_bitmask_operations_and_ordering() {
        let mut set = SignalSet::EMPTY;
        assert!(set.is_empty());
        assert_eq!(set.as_raw(), 0);

        set.insert(Signal(0));
        set.insert(Signal(-1));
        set.insert(Signal(64));
        assert!(set.is_empty());

        set.insert(Signal(15));
        set.insert(Signal(2));
        set.insert(Signal(63));
        assert!(!set.is_empty());
        assert!(set.contains(Signal(2)));
        assert!(set.contains(Signal(15)));
        assert!(set.contains(Signal(63)));
        assert!(!set.contains(Signal(9)));
        assert_eq!(
            set.iter().collect::<Vec<_>>(),
            vec![Signal(2), Signal(15), Signal(63)]
        );

        set.remove(Signal(15));
        assert!(!set.contains(Signal(15)));
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![Signal(2), Signal(63)]);

        // Reserved bit 0 is always masked off.
        assert_eq!(SignalSet::from_raw(1).as_raw(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn unix_pipe_cloexec_read_write_and_eof() {
        let mut world = UnixWorld::new();
        let (rfd, wfd) = world.pipe_cloexec().expect("pipe_cloexec");

        // Verify FD_CLOEXEC is set on both ends.
        // SAFETY: `rfd` and `wfd` are valid open descriptors returned by `pipe_cloexec`.
        unsafe {
            assert_ne!(
                libc::fcntl(rfd.as_raw(), libc::F_GETFD) & libc::FD_CLOEXEC,
                0
            );
            assert_ne!(
                libc::fcntl(wfd.as_raw(), libc::F_GETFD) & libc::FD_CLOEXEC,
                0
            );
        }

        let payload = b"hello osh-sys pipe";
        let written = world.write_fd(wfd, payload).expect("write_fd");
        assert_eq!(written, payload.len());
        world.close_fd(wfd).expect("close write end");

        let received = read_to_eof(&mut world, rfd);
        assert_eq!(received, payload);
        world.close_fd(rfd).expect("close read end");
    }

    #[cfg(unix)]
    #[test]
    fn unix_dup_high_cloexec_and_dup2_restore() {
        let mut world = UnixWorld::new();
        let (r1, w1) = world.pipe_cloexec().expect("pipe 1");
        let (r2, w2) = world.pipe_cloexec().expect("pipe 2");

        // Save `w1` to a high FD >= 10 with CLOEXEC.
        let min_fd = Fd::new(10).expect("valid fd");
        let saved = world
            .dup_high_cloexec(w1, min_fd)
            .expect("dup_high_cloexec");
        assert!(saved.as_raw() >= 10);
        // SAFETY: `saved` is an open descriptor just created by `dup_high_cloexec`.
        unsafe {
            assert_ne!(
                libc::fcntl(saved.as_raw(), libc::F_GETFD) & libc::FD_CLOEXEC,
                0
            );
        }

        // Redirect `w1` onto `w2`, write, then restore `w1` from `saved`.
        world.dup2(w2, w1).expect("redirect w1 -> w2");
        assert_eq!(world.write_fd(w1, b"to_p2").expect("write redirected"), 5);

        world.dup2(saved, w1).expect("restore w1 from saved");
        assert_eq!(world.write_fd(w1, b"to_p1").expect("write restored"), 5);

        world.close_fd(saved).expect("close saved");
        world.close_fd(w1).expect("close w1");
        world.close_fd(w2).expect("close w2");

        assert_eq!(read_to_eof(&mut world, r1), b"to_p1");
        assert_eq!(read_to_eof(&mut world, r2), b"to_p2");
        world.close_fd(r1).expect("close r1");
        world.close_fd(r2).expect("close r2");
    }

    #[cfg(unix)]
    #[test]
    fn unix_spawn_external_posix_spawn_and_fork_exec() {
        let mut world = UnixWorld::new();

        // 1. Fast path (`posix_spawn`): `/bin/true`
        let true_spec = SpawnSpec {
            program: nfb("/usr/bin/true"),
            argv: vec![nfb("/usr/bin/true")],
            envp: Vec::new(),
            cwd: None,
            fd_actions: Vec::new(),
            pgid: None,
            reset_signals: SignalSet::EMPTY,
            script_shell: None,
        };
        let pid = world.spawn_external(&true_spec).expect("spawn /bin/true");
        let status = world
            .wait_pid(pid, WaitOpts::default())
            .expect("wait /bin/true");
        assert_eq!(status, WaitStatus::Exited(ExitStatus::SUCCESS));

        // 2. Fast path (`posix_spawn`) with FD redirection: `/bin/echo hello-osh`
        let (rfd, wfd) = world.pipe_cloexec().expect("echo pipe");
        let echo_spec = SpawnSpec {
            program: nfb("/bin/echo"),
            argv: vec![nfb("/bin/echo"), nfb("hello-osh")],
            envp: Vec::new(),
            cwd: None,
            fd_actions: vec![
                FdAction::Dup2 {
                    from: wfd,
                    to: Fd::STDOUT,
                },
                FdAction::Close(rfd),
                FdAction::Close(wfd),
            ],
            pgid: None,
            reset_signals: SignalSet::EMPTY,
            script_shell: None,
        };
        let pid = world.spawn_external(&echo_spec).expect("spawn /bin/echo");
        world.close_fd(wfd).expect("close parent write end");
        let out = read_to_eof(&mut world, rfd);
        world.close_fd(rfd).expect("close parent read end");
        let status = world
            .wait_pid(pid, WaitOpts::default())
            .expect("wait /bin/echo");
        assert_eq!(status, WaitStatus::Exited(ExitStatus::SUCCESS));
        assert_eq!(out, b"hello-osh\n");

        // 3. General path (`fork` + `execve` with `cwd` and `reset_signals`): `/bin/pwd`
        let (rfd, wfd) = world.pipe_cloexec().expect("pwd pipe");
        let mut reset = SignalSet::EMPTY;
        reset.insert(Signal(libc::SIGINT));
        let pwd_spec = SpawnSpec {
            program: nfb("/bin/pwd"),
            argv: vec![nfb("/bin/pwd")],
            envp: Vec::new(),
            cwd: Some(nfb("/usr")),
            fd_actions: vec![
                FdAction::Dup2 {
                    from: wfd,
                    to: Fd::STDOUT,
                },
                FdAction::Close(rfd),
                FdAction::Close(wfd),
            ],
            pgid: Some(Pgid(0)),
            reset_signals: reset,
            script_shell: None,
        };
        let pid = world.spawn_external(&pwd_spec).expect("spawn /bin/pwd");
        world.close_fd(wfd).expect("close parent write end");
        let out = read_to_eof(&mut world, rfd);
        world.close_fd(rfd).expect("close parent read end");
        let status = world
            .wait_pid(pid, WaitOpts::default())
            .expect("wait /bin/pwd");
        assert_eq!(status, WaitStatus::Exited(ExitStatus::SUCCESS));
        assert_eq!(out, b"/usr\n");
    }

    #[cfg(unix)]
    #[test]
    fn unix_fork_subshell_isolates_exit_status() {
        let mut world = UnixWorld::new();
        match world.fork_subshell().expect("fork_subshell") {
            ForkOutcome::Child => {
                world.exit_subshell(ExitStatus(42));
            }
            ForkOutcome::Parent { child } => {
                let status = world
                    .wait_pid(child, WaitOpts::default())
                    .expect("wait subshell");
                assert_eq!(status, WaitStatus::Exited(ExitStatus(42)));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_signal_bridge_catches_sigusr1_and_exposes_volatile_ptr() {
        let mut world = UnixWorld::new();
        let wake_rfd = world
            .signal_bridge_mut()
            .install_self_pipe()
            .expect("install_self_pipe");

        let sigusr1 = Signal(libc::SIGUSR1);
        world
            .set_signal_disposition(sigusr1, SigDisp::Catch)
            .expect("catch SIGUSR1");

        // Clear any stale bits before sending.
        let _ = world.take_pending_signals();

        // Use `raise` so the signal is delivered synchronously to this test thread
        // even under `libtest`'s multi-threaded test harness.
        // SAFETY: `SIGUSR1` is caught by our async-signal-safe handler installed above.
        assert_eq!(unsafe { libc::raise(libc::SIGUSR1) }, 0);

        // Verify Forge JIT's volatile load of `pending_signals_ptr()` observes the bit.
        let mask_ptr = world.pending_signals_ptr();
        // SAFETY: `pending_signals_ptr()` points to the static `AtomicU64` pending mask,
        // valid for the lifetime of the process and aligned for 64-bit volatile reads.
        let raw_mask = unsafe { ptr::read_volatile(mask_ptr) };
        assert!(SignalSet::from_raw(raw_mask).contains(sigusr1));

        // Verify the self-pipe received a wakeup byte.
        let mut wake_byte = [0u8; 8];
        let n = world
            .read_fd(wake_rfd, &mut wake_byte)
            .expect("read wake pipe");
        assert!(n >= 1);
        assert_eq!(wake_byte[0], (libc::SIGUSR1 & 0xff) as u8);

        let drained = world.take_pending_signals();
        assert!(drained.contains(sigusr1));

        // SAFETY: Same static pending mask pointer; verify it was atomically cleared.
        let after = unsafe { ptr::read_volatile(mask_ptr) };
        assert_eq!(after, 0);

        // Also exercise `UnixWorld::send_signal` against a real forked child.
        match world.fork_subshell().expect("fork signal target") {
            ForkOutcome::Child => {
                // SAFETY: Pause until terminated by parent's `SIGTERM`.
                unsafe {
                    libc::pause();
                    libc::_exit(0);
                }
            }
            ForkOutcome::Parent { child } => {
                world
                    .send_signal(KillTarget::Pid(child), Signal(libc::SIGTERM))
                    .expect("send SIGTERM to child");
                let status = world
                    .wait_pid(child, WaitOpts::default())
                    .expect("wait signaled child");
                assert_eq!(status, WaitStatus::Signaled(Signal(libc::SIGTERM)));
            }
        }

        world
            .set_signal_disposition(sigusr1, SigDisp::Default)
            .expect("restore SIGUSR1 default");
    }

    #[cfg(unix)]
    #[test]
    fn unix_multio_tee_and_cat_and_fs_ops() {
        let mut world = UnixWorld::new();

        // Multio tee: 1 input -> 2 outputs
        let (in_r, in_w) = world.pipe_cloexec().expect("in pipe");
        let (o1_r, o1_w) = world.pipe_cloexec().expect("out1 pipe");
        let (o2_r, o2_w) = world.pipe_cloexec().expect("out2 pipe");

        let tee_pid = world
            .spawn_multio_tee(in_r, &[o1_w, o2_w])
            .expect("spawn_multio_tee");
        world.close_fd(in_r).expect("close parent in_r");
        world.close_fd(o1_w).expect("close parent o1_w");
        world.close_fd(o2_w).expect("close parent o2_w");

        assert_eq!(world.write_fd(in_w, b"fanout-data").expect("write"), 11);
        world.close_fd(in_w).expect("close in_w");

        assert_eq!(read_to_eof(&mut world, o1_r), b"fanout-data");
        assert_eq!(read_to_eof(&mut world, o2_r), b"fanout-data");
        world.close_fd(o1_r).expect("close o1_r");
        world.close_fd(o2_r).expect("close o2_r");
        assert_eq!(
            world
                .wait_pid(tee_pid, WaitOpts::default())
                .expect("wait tee"),
            WaitStatus::Exited(ExitStatus::SUCCESS)
        );

        // Multio cat: 2 inputs -> 1 output
        let (i1_r, i1_w) = world.pipe_cloexec().expect("cat in1");
        let (i2_r, i2_w) = world.pipe_cloexec().expect("cat in2");
        let (out_r, out_w) = world.pipe_cloexec().expect("cat out");

        assert_eq!(world.write_fd(i1_w, b"first-").expect("w1"), 6);
        world.close_fd(i1_w).expect("close i1_w");
        assert_eq!(world.write_fd(i2_w, b"second").expect("w2"), 6);
        world.close_fd(i2_w).expect("close i2_w");

        let cat_pid = world
            .spawn_multio_cat(&[i1_r, i2_r], out_w)
            .expect("spawn_multio_cat");
        world.close_fd(i1_r).expect("close parent i1_r");
        world.close_fd(i2_r).expect("close parent i2_r");
        world.close_fd(out_w).expect("close parent out_w");

        assert_eq!(read_to_eof(&mut world, out_r), b"first-second");
        world.close_fd(out_r).expect("close out_r");
        assert_eq!(
            world
                .wait_pid(cat_pid, WaitOpts::default())
                .expect("wait cat"),
            WaitStatus::Exited(ExitStatus::SUCCESS)
        );

        // Filesystem metadata + read_dir on a fresh temp directory.
        let dir = PathBuf::from(format!("/tmp/osh-sys-test-{}", world.pid().0));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("alpha.txt"), b"12345").expect("write temp file");
        std::fs::create_dir(dir.join("subdir")).expect("create subdir");

        let dir_nfb = nfb(dir.to_str().expect("utf8 path"));
        let file_nfb = nfb(dir.join("alpha.txt").to_str().expect("utf8 path"));

        let dir_meta = world.stat(&dir_nfb).expect("stat dir");
        assert!(dir_meta.is_dir);
        assert!(!dir_meta.is_file);

        let file_meta = world.stat(&file_nfb).expect("stat file");
        assert!(file_meta.is_file);
        assert_eq!(file_meta.size, 5);

        let mut entries = world.read_dir(&dir_nfb).expect("read_dir");
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "alpha.txt");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[1].name, "subdir");
        assert!(entries[1].is_dir);

        assert!(!world.getcwd().expect("getcwd").is_empty());
        let current_mask = world.umask(None);
        assert_eq!(world.umask(Some(current_mask)), current_mask);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mock_world_pipes_fds_signals_fs_and_spawn() {
        let mut world = MockWorld::new();
        assert_eq!(world.pid(), Pid(1000));
        assert_eq!(world.getcwd().unwrap().as_bytes(), b"/");

        // Pipes + dup_high_cloexec + dup2 + EOF / EPIPE
        let (rfd, wfd) = world.pipe_cloexec().expect("mock pipe");
        assert_eq!(world.is_fd_cloexec(rfd), Some(true));
        assert_eq!(world.is_fd_cloexec(wfd), Some(true));

        let saved = world
            .dup_high_cloexec(wfd, Fd::new(10).unwrap())
            .expect("mock dup_high");
        assert!(saved.as_raw() >= 10);
        assert_eq!(world.is_fd_cloexec(saved), Some(true));

        assert_eq!(world.write_fd(wfd, b"abc").unwrap(), 3);
        assert_eq!(world.write_fd(saved, b"def").unwrap(), 3);
        world.close_fd(wfd).unwrap();
        world.close_fd(saved).unwrap();
        assert_eq!(read_to_eof(&mut world, rfd), b"abcdef");
        world.close_fd(rfd).unwrap();

        // Broken pipe returns EPIPE
        let (r2, w2) = world.pipe_cloexec().unwrap();
        world.close_fd(r2).unwrap();
        assert_eq!(world.write_fd(w2, b"x").unwrap_err().errno(), libc::EPIPE);
        world.close_fd(w2).unwrap();

        // Signal injection + pending_signals_ptr parity
        let sigint = Signal(libc::SIGINT);
        world
            .set_signal_disposition(sigint, SigDisp::Catch)
            .unwrap();
        world.inject_signal(sigint);
        let ptr = world.pending_signals_ptr();
        // SAFETY: `MockWorld::pending_signals_ptr()` points to a boxed `AtomicU64`
        // owned by `world` and remains valid for `&world`.
        let bits = unsafe { ptr::read_volatile(ptr) };
        assert!(SignalSet::from_raw(bits).contains(sigint));
        assert!(world.take_pending_signals().contains(sigint));
        assert!(world.take_pending_signals().is_empty());

        // Virtual FS: files, dirs, symlinks, chdir, open/write/read, read_dir
        world.add_dir("/work/sub");
        world.add_file("/work/hello.txt", b"initial".to_vec());
        world.add_symlink("/work/link", "hello.txt");
        world.chdir(&nfb("/work")).unwrap();
        assert_eq!(world.getcwd().unwrap().as_bytes(), b"/work");

        let link_lstat = world.lstat(&nfb("link")).unwrap();
        assert!(link_lstat.is_symlink);
        let link_stat = world.stat(&nfb("link")).unwrap();
        assert!(link_stat.is_file);
        assert_eq!(link_stat.size, 7);

        let f = world
            .open_fd(&nfb("out.txt"), OpenFlags::WRITE_TRUNC, 0o644)
            .unwrap();
        world.write_fd(f, b"written").unwrap();
        world.close_fd(f).unwrap();
        assert_eq!(
            world.virtual_file("/work/out.txt"),
            Some(b"written".as_slice())
        );

        let mut dir_entries = world.read_dir(&nfb("/work")).unwrap();
        dir_entries.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<&[u8]> = dir_entries.iter().map(|e| e.name.as_bytes()).collect();
        assert_eq!(
            names,
            vec![
                b"hello.txt".as_slice(),
                b"link".as_slice(),
                b"out.txt".as_slice(),
                b"sub".as_slice()
            ]
        );

        // Spawn hooks + wait_pid
        world.set_spawn_hook(Box::new(|spec| {
            if spec.program.as_bytes() == b"/bin/false" {
                Ok(WaitStatus::Exited(ExitStatus::FAILURE))
            } else {
                Ok(WaitStatus::Exited(ExitStatus::SUCCESS))
            }
        }));
        let spec = SpawnSpec {
            program: nfb("/bin/false"),
            argv: vec![nfb("/bin/false")],
            envp: Vec::new(),
            cwd: None,
            fd_actions: Vec::new(),
            pgid: None,
            reset_signals: SignalSet::EMPTY,
            script_shell: None,
        };
        let child = world.spawn_external(&spec).unwrap();
        assert_eq!(world.spawned().len(), 1);
        assert_eq!(
            world.wait_pid(child, WaitOpts::default()).unwrap(),
            WaitStatus::Exited(ExitStatus::FAILURE)
        );
        assert_eq!(
            world
                .wait_pid(child, WaitOpts::default())
                .unwrap_err()
                .errno(),
            libc::ECHILD
        );

        // Mock multio tee & cat + dup2 + umask
        let (tr, tw) = world.pipe_cloexec().unwrap();
        let (o1r, o1w) = world.pipe_cloexec().unwrap();
        let (o2r, o2w) = world.pipe_cloexec().unwrap();
        world.write_fd(tw, b"tee-payload").unwrap();
        world.close_fd(tw).unwrap();
        let tee_child = world.spawn_multio_tee(tr, &[o1w, o2w]).unwrap();
        world.close_fd(o1w).unwrap();
        world.close_fd(o2w).unwrap();
        assert_eq!(read_to_eof(&mut world, o1r), b"tee-payload");
        assert_eq!(read_to_eof(&mut world, o2r), b"tee-payload");
        assert_eq!(
            world.wait_pid(tee_child, WaitOpts::default()).unwrap(),
            WaitStatus::Exited(ExitStatus::SUCCESS)
        );

        let (c1r, c1w) = world.pipe_cloexec().unwrap();
        let (c2r, c2w) = world.pipe_cloexec().unwrap();
        let (cor, cow) = world.pipe_cloexec().unwrap();
        world.write_fd(c1w, b"ab").unwrap();
        world.close_fd(c1w).unwrap();
        world.write_fd(c2w, b"cd").unwrap();
        world.close_fd(c2w).unwrap();
        let cat_child = world.spawn_multio_cat(&[c1r, c2r], cow).unwrap();
        world.close_fd(cow).unwrap();
        assert_eq!(read_to_eof(&mut world, cor), b"abcd");
        assert_eq!(
            world.wait_pid(cat_child, WaitOpts::default()).unwrap(),
            WaitStatus::Exited(ExitStatus::SUCCESS)
        );

        // dup2 onto STDOUT redirects writes away from initial stdout buffer
        let (sr, sw) = world.pipe_cloexec().unwrap();
        let saved_out = world
            .dup_high_cloexec(Fd::STDOUT, Fd::new(10).unwrap())
            .unwrap();
        world.dup2(sw, Fd::STDOUT).unwrap();
        world.write_fd(Fd::STDOUT, b"captured").unwrap();
        world.dup2(saved_out, Fd::STDOUT).unwrap();
        world.close_fd(saved_out).unwrap();
        world.close_fd(sw).unwrap();
        assert_eq!(read_to_eof(&mut world, sr), b"captured");
        world.write_fd(Fd::STDOUT, b"restored").unwrap();
        assert_eq!(world.stdout_bytes(), b"restored");

        assert_eq!(world.umask(None), 0o022);
        assert_eq!(world.umask(Some(0o077)), 0o022);
        assert_eq!(world.umask(None), 0o077);
    }
}
