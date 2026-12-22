//! Unit tests for Phase 3 `FileMeta` enrichment and `OsWorld` identity, time,
//! job-control, and TTY/raw-mode operations.

use std::path::PathBuf;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid};

#[cfg(unix)]
use crate::UnixWorld;
use crate::{
    FdIo, ForkOutcome, FsOps, HostInfo, MockWorld, PollReady, ProcessOps, SignalOps, TtyOps,
    WaitOpts, WaitStatus,
};

fn nfb(s: &str) -> NulFreeBytes {
    NulFreeBytes::new(s).expect("test literal has no interior NUL")
}

#[cfg(unix)]
#[test]
fn unix_stat_populates_extended_metadata_on_bin_true() {
    use std::os::unix::fs::MetadataExt;

    let world = UnixWorld::new();
    let path = "/usr/bin/true";
    let std_meta = std::fs::metadata(path).expect("std::fs::metadata on true");
    let meta = world.stat(&nfb(path)).expect("UnixWorld::stat on true");

    assert!(meta.is_file);
    assert!(!meta.is_dir);
    assert!(!meta.is_symlink);
    assert_eq!(meta.size, std_meta.size());
    assert_eq!(meta.dev, std_meta.dev());
    assert_eq!(meta.ino, std_meta.ino());
    assert_eq!(meta.nlink, std_meta.nlink());
    assert_eq!(meta.uid, std_meta.uid());
    assert_eq!(meta.gid, std_meta.gid());
    assert_eq!(meta.atime_sec, std_meta.atime());
    assert_eq!(meta.mtime_sec, std_meta.mtime());
    assert_eq!(meta.mtime_nsec, std_meta.mtime_nsec());
    assert_eq!(meta.ctime_sec, std_meta.ctime());
    assert!(meta.ino > 0);
    assert!(meta.nlink >= 1);
    assert!(meta.mtime_sec > 0);
}

#[cfg(unix)]
#[test]
fn unix_lstat_vs_stat_symlink_inode_and_dev() {
    let world = UnixWorld::new();
    let dir = PathBuf::from(format!("/tmp/osh-sys-meta-test-{}", world.pid().0));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let target = dir.join("target.txt");
    let link = dir.join("link.txt");
    std::fs::write(&target, b"payload").expect("write target");
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");

    let target_meta = world
        .stat(&nfb(target.to_str().expect("utf8")))
        .expect("stat target");
    let link_stat = world
        .stat(&nfb(link.to_str().expect("utf8")))
        .expect("stat link");
    let link_lstat = world
        .lstat(&nfb(link.to_str().expect("utf8")))
        .expect("lstat link");

    assert_eq!(link_stat.dev, target_meta.dev);
    assert_eq!(link_stat.ino, target_meta.ino);
    assert!(link_lstat.is_symlink);
    assert_ne!(link_lstat.ino, target_meta.ino);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn unix_identity_time_tty_and_job_control() {
    let mut world = UnixWorld::new();

    // Process identity
    assert!(world.ppid().0 > 0);
    // SAFETY: `getuid`/`geteuid`/`getgid`/`getegid` are always safe and infallible on POSIX.
    unsafe {
        assert_eq!(world.uid(), libc::getuid());
        assert_eq!(world.euid(), libc::geteuid());
        assert_eq!(world.gid(), libc::getgid());
        assert_eq!(world.egid(), libc::getegid());
    }

    let host = world.hostname();
    assert!(!host.is_empty());

    // Wall-clock time
    let (sec1, nsec1) = world.realtime_now();
    assert!(sec1 > 1_700_000_000, "unexpected epoch seconds: {sec1}");
    assert!(nsec1 < 1_000_000_000, "nanoseconds out of range: {nsec1}");
    let (sec2, nsec2) = world.realtime_now();
    assert!(sec2 > sec1 || (sec2 == sec1 && nsec2 >= nsec1));

    // Pipe FD is never a TTY
    let (rfd, wfd) = world.pipe_cloexec().expect("pipe_cloexec");
    assert!(!world.isatty(rfd));
    assert_eq!(world.ttyname(rfd), None);
    assert_eq!(world.term_size(rfd), None);
    assert_eq!(world.tcgetpgrp(rfd).unwrap_err().errno(), libc::ENOTTY);
    assert_eq!(
        world
            .tcsetpgrp(rfd, Pgid(world.pid().0))
            .unwrap_err()
            .errno(),
        libc::ENOTTY
    );
    assert_eq!(world.raw_mode_enter(rfd).unwrap_err().errno(), libc::ENOTTY);
    world.close_fd(rfd).expect("close rfd");
    world.close_fd(wfd).expect("close wfd");

    // Exercise setpgid on a real forked child
    let (sync_r, sync_w) = world.pipe_cloexec().expect("sync pipe");
    match world.fork_subshell().expect("fork for setpgid") {
        ForkOutcome::Child => {
            let _ = world.close_fd(sync_w);
            let mut b = [0u8; 1];
            let _ = world.read_fd(sync_r, &mut b);
            world.exit_subshell(ExitStatus::SUCCESS);
        }
        ForkOutcome::Parent { child } => {
            world.close_fd(sync_r).expect("close parent sync_r");
            world
                .setpgid(child, Pgid(child.0))
                .expect("setpgid on child");
            world.close_fd(sync_w).expect("release child");
            assert_eq!(
                world
                    .wait_pid(child, WaitOpts::default())
                    .expect("wait child"),
                WaitStatus::Exited(ExitStatus::SUCCESS)
            );
        }
    }
}

#[test]
fn mock_world_extended_file_meta_and_identity_and_tty() {
    let mut world = MockWorld::new();

    // Defaults
    assert_eq!(world.ppid(), Pid(1));
    assert_eq!(world.uid(), 1000);
    assert_eq!(world.euid(), 1000);
    assert_eq!(world.gid(), 1000);
    assert_eq!(world.egid(), 1000);
    assert_eq!(world.hostname(), "mockhost");
    assert_eq!(world.realtime_now(), (1_700_000_000, 0));

    // Custom identity & clock
    world.set_ppid(Pid(42));
    world.set_ids(500, 0, 500, 10);
    world.set_hostname("osh-box");
    world.set_realtime(1_750_000_123, 456_789_000);
    assert_eq!(world.ppid(), Pid(42));
    assert_eq!(world.uid(), 500);
    assert_eq!(world.euid(), 0);
    assert_eq!(world.gid(), 500);
    assert_eq!(world.egid(), 10);
    assert_eq!(world.hostname(), "osh-box");
    assert_eq!(world.realtime_now(), (1_750_000_123, 456_789_000));

    // Extended FileMeta preservation (dev, ino, nlink, uid, gid, mtime)
    world.add_file("/a.txt", b"old".to_vec());
    world.add_file("/b.txt", b"new".to_vec());
    world.add_symlink("/a.link", "/a.txt");

    assert!(world.set_file_mtime("/a.txt", 1_700_000_010, 111));
    assert!(world.set_file_mtime("/b.txt", 1_700_000_020, 222));
    assert!(world.set_file_dev_ino("/a.txt", 7, 999));
    assert!(world.set_file_owner("/a.txt", 1001, 1002));
    assert!(world.set_file_nlink("/a.txt", 3));
    assert!(!world.set_file_mtime("/missing", 0, 0));

    let meta_a = world.stat(&nfb("/a.txt")).expect("stat /a.txt");
    let meta_b = world.stat(&nfb("/b.txt")).expect("stat /b.txt");
    let meta_link_follow = world.stat(&nfb("/a.link")).expect("stat /a.link");
    let meta_link_raw = world.lstat(&nfb("/a.link")).expect("lstat /a.link");

    assert_eq!(meta_a.dev, 7);
    assert_eq!(meta_a.ino, 999);
    assert_eq!(meta_a.nlink, 3);
    assert_eq!(meta_a.uid, 1001);
    assert_eq!(meta_a.gid, 1002);
    assert_eq!(meta_a.mtime_sec, 1_700_000_010);
    assert_eq!(meta_a.mtime_nsec, 111);

    assert_eq!(meta_b.mtime_sec, 1_700_000_020);
    assert_eq!(meta_b.mtime_nsec, 222);
    assert_ne!(meta_a.ino, meta_b.ino);

    // Symlink stat matches target dev/ino; lstat has its own inode
    assert_eq!(meta_link_follow.dev, meta_a.dev);
    assert_eq!(meta_link_follow.ino, meta_a.ino);
    assert!(meta_link_raw.is_symlink);
    assert_ne!(meta_link_raw.ino, meta_a.ino);

    // Virtual TTY, term_size, tcgetpgrp/tcsetpgrp, setpgid, raw mode
    assert!(!world.isatty(Fd::STDIN));
    assert_eq!(world.ttyname(Fd::STDIN), None);
    assert_eq!(world.term_size(Fd::STDIN), None);
    assert_eq!(
        world.tcgetpgrp(Fd::STDIN).unwrap_err().errno(),
        libc::ENOTTY
    );
    assert_eq!(
        world.raw_mode_enter(Fd::STDIN).unwrap_err().errno(),
        libc::ENOTTY
    );

    world.set_tty(Fd::STDIN, "/dev/pts/7");
    world.set_term_size(Fd::STDIN, 120, 40);
    assert!(world.isatty(Fd::STDIN));
    assert_eq!(
        world.ttyname(Fd::STDIN).as_ref().map(|b| b.as_bytes()),
        Some(b"/dev/pts/7".as_slice())
    );
    assert_eq!(world.term_size(Fd::STDIN), Some((120, 40)));

    // Default foreground pgrp is the shell's own pid
    assert_eq!(world.tcgetpgrp(Fd::STDIN).expect("tcgetpgrp"), Pgid(1000));
    world.tcsetpgrp(Fd::STDIN, Pgid(2050)).expect("tcsetpgrp");
    assert_eq!(world.tcgetpgrp(Fd::STDIN).expect("tcgetpgrp"), Pgid(2050));

    // setpgid with explicit and 0 shorthands
    world.setpgid(Pid(0), Pgid(0)).expect("setpgid self");
    assert_eq!(world.pgid_of(Pid(1000)), Some(Pgid(1000)));
    world.setpgid(Pid(1050), Pgid(2050)).expect("setpgid child");
    assert_eq!(world.pgid_of(Pid(1050)), Some(Pgid(2050)));

    // Raw mode enter + restore
    assert!(!world.is_raw_mode(Fd::STDIN));
    let saved = world.raw_mode_enter(Fd::STDIN).expect("raw_mode_enter");
    assert!(world.is_raw_mode(Fd::STDIN));
    assert!(!format!("{saved:?}").is_empty());
    world
        .raw_mode_restore(Fd::STDIN, &saved)
        .expect("raw_mode_restore");
    assert!(!world.is_raw_mode(Fd::STDIN));

    // Closing an FD clears its virtual TTY state
    let (rfd, wfd) = world.pipe_cloexec().expect("pipe");
    world.set_tty(rfd, "/dev/pts/9");
    world.set_term_size(rfd, 80, 24);
    assert!(world.isatty(rfd));
    assert_eq!(world.term_size(rfd), Some((80, 24)));
    world.close_fd(rfd).expect("close rfd");
    world.close_fd(wfd).expect("close wfd");
    assert!(!world.isatty(rfd));
    assert_eq!(world.term_size(rfd), None);
    assert_eq!(world.tcgetpgrp(rfd).unwrap_err().errno(), libc::EBADF);
}

#[test]
fn mock_world_poll_readable_pipe_eof_and_invalid_fd() {
    let mut world = MockWorld::new();
    let (rfd, wfd) = world.pipe_cloexec().expect("pipe");

    // Empty open pipe is not ready.
    assert!(
        world
            .poll_readable(&[rfd], 0)
            .expect("poll empty")
            .is_empty()
    );

    // Writing makes it readable.
    world.write_fd(wfd, b"hi").expect("write");
    assert_eq!(
        world.poll_readable(&[rfd], 0).expect("poll readable"),
        vec![PollReady {
            fd: rfd,
            readable: true,
            hangup: false,
            error: false,
        }]
    );

    // Draining returns to non-ready while writer is open.
    let mut buf = [0u8; 8];
    assert_eq!(world.read_fd(rfd, &mut buf).expect("read"), 2);
    assert!(
        world
            .poll_readable(&[rfd], 0)
            .expect("poll drained")
            .is_empty()
    );

    // Closing write end reports hangup EOF.
    world.close_fd(wfd).expect("close wfd");
    assert_eq!(
        world.poll_readable(&[rfd], 0).expect("poll hup"),
        vec![PollReady {
            fd: rfd,
            readable: false,
            hangup: true,
            error: false,
        }]
    );

    // Closing read end reports POLLNVAL-style error.
    world.close_fd(rfd).expect("close rfd");
    assert_eq!(
        world.poll_readable(&[rfd], 0).expect("poll closed"),
        vec![PollReady {
            fd: rfd,
            readable: false,
            hangup: false,
            error: true,
        }]
    );
}

#[cfg(unix)]
#[test]
fn unix_world_poll_readable_pipe_hup_and_nval() {
    let mut world = UnixWorld::new();
    let (rfd, wfd) = world.pipe_cloexec().expect("pipe");

    // Empty open pipe times out immediately with timeout_ms = 0.
    assert!(
        world
            .poll_readable(&[rfd], 0)
            .expect("poll empty")
            .is_empty()
    );

    // Write makes rfd readable.
    assert_eq!(world.write_fd(wfd, b"ping").expect("write"), 4);
    let ready = world.poll_readable(&[rfd], 50).expect("poll readable");
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].fd, rfd);
    assert!(ready[0].readable);
    assert!(!ready[0].error);

    let mut buf = [0u8; 8];
    assert_eq!(world.read_fd(rfd, &mut buf).expect("read"), 4);

    // Closing write end produces hangup.
    world.close_fd(wfd).expect("close wfd");
    let hup = world.poll_readable(&[rfd], 50).expect("poll hup");
    assert_eq!(hup.len(), 1);
    assert_eq!(hup[0].fd, rfd);
    assert!(hup[0].hangup);

    // Closed fd reports error (POLLNVAL).
    world.close_fd(rfd).expect("close rfd");
    let invalid = world.poll_readable(&[rfd], 0).expect("poll nval");
    assert_eq!(invalid.len(), 1);
    assert_eq!(invalid[0].fd, rfd);
    assert!(invalid[0].error);
}

#[cfg(unix)]
#[test]
fn unix_clone_spawn_reuse_enoent_enoexec_and_signals() {
    use std::os::unix::fs::PermissionsExt;

    let nfb = |s: &str| osh_core::NulFreeBytes::new(s.as_bytes()).expect("nfb");
    let mut world = UnixWorld::new();
    let spec_for = |prog: &str, argv: &[&str]| crate::SpawnSpec {
        program: nfb(prog),
        argv: argv.iter().map(|a| nfb(a)).collect(),
        envp: Vec::new(),
        cwd: None,
        fd_actions: Vec::new(),
        pgid: None,
        reset_signals: crate::SignalSet::EMPTY,
        script_shell: None,
    };

    // 1. Repeated spawns reusing the dedicated child stack.
    let true_spec = spec_for("/usr/bin/true", &["/usr/bin/true"]);
    for _ in 0..20 {
        let pid = world
            .spawn_external(&true_spec)
            .expect("spawn /usr/bin/true");
        assert_eq!(
            world
                .wait_pid(pid, crate::WaitOpts::default())
                .expect("wait"),
            crate::WaitStatus::Exited(ExitStatus::SUCCESS)
        );
    }

    // 2. ENOENT reports exact errno and leaves no zombie child.
    let missing_spec = spec_for(
        "/nonexistent/osh_missing_bin",
        &["/nonexistent/osh_missing_bin"],
    );
    let err = world
        .spawn_external(&missing_spec)
        .expect_err("missing bin must fail");
    assert_eq!(err.errno(), libc::ENOENT);
    let mut st: libc::c_int = 0;
    // SAFETY: Non-blocking reap check expects no lingering child process.
    let reaped = unsafe { libc::waitpid(-1, &raw mut st, libc::WNOHANG) };
    assert!(reaped <= 0, "unexpected unreaped child pid={reaped}");

    // 3. ENOEXEC falls back to script shell for `#!`-less executable text file.
    let tmp_dir = std::env::temp_dir().join(format!("osh_clone_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let script_path = tmp_dir.join("no_shebang.sh");
    std::fs::write(&script_path, "exit 7\n").expect("write script");
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let script_str = script_path.to_str().expect("utf8 path");
    let script_spec = spec_for(script_str, &[script_str]);
    let pid = world.spawn_external(&script_spec).expect("spawn script");
    assert_eq!(
        world
            .wait_pid(pid, crate::WaitOpts::default())
            .expect("wait script"),
        crate::WaitStatus::Exited(ExitStatus(7))
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // 4. Caught signal is reset to SIG_DFL and unblocked in child, while remaining caught in parent.
    let sigusr1 = osh_core::Signal(libc::SIGUSR1);
    let _ = world.take_pending_signals();
    world
        .set_signal_disposition(sigusr1, crate::SigDisp::Catch)
        .expect("catch SIGUSR1");
    let self_kill = spec_for("/bin/sh", &["/bin/sh", "-c", "kill -USR1 $$"]);
    let pid = world.spawn_external(&self_kill).expect("spawn self-kill");
    assert_eq!(
        world
            .wait_pid(pid, crate::WaitOpts::default())
            .expect("wait self-kill"),
        crate::WaitStatus::Signaled(sigusr1)
    );
    assert!(
        !world.take_pending_signals().contains(sigusr1),
        "child SIGUSR1 must not fire parent handler"
    );
    // Parent handler must still work (use `raise` for synchronous delivery to this test thread).
    // SAFETY: `SIGUSR1` is caught by our async-signal-safe handler installed above.
    assert_eq!(unsafe { libc::raise(libc::SIGUSR1) }, 0);
    assert!(world.take_pending_signals().contains(sigusr1));
    world
        .set_signal_disposition(sigusr1, crate::SigDisp::Default)
        .expect("restore SIGUSR1");
}

#[cfg(unix)]
fn simple_spawn_spec(prog: &str) -> crate::SpawnSpec {
    let nfb = |s: &str| osh_core::NulFreeBytes::new(s.as_bytes()).expect("nfb");
    crate::SpawnSpec {
        program: nfb(prog),
        argv: vec![nfb(prog)],
        envp: Vec::new(),
        cwd: None,
        fd_actions: Vec::new(),
        pgid: None,
        reset_signals: crate::SignalSet::EMPTY,
        script_shell: None,
    }
}

#[cfg(target_os = "linux")]
fn open_fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("read /proc/self/fd")
        .count()
}

#[cfg(unix)]
#[test]
fn unix_clone_spawn_survives_concurrent_signal_flood() {
    let mut world = UnixWorld::new();
    let sigusr1 = osh_core::Signal(libc::SIGUSR1);
    world
        .set_signal_disposition(sigusr1, crate::SigDisp::Catch)
        .expect("catch SIGUSR1");
    let _ = world.take_pending_signals();
    let parent_pid = world.pid();

    match world.fork_subshell().expect("fork signaler") {
        crate::ForkOutcome::Child => {
            for _ in 0..60 {
                // SAFETY: Sends caught `SIGUSR1` to the parent shell test process.
                let _ = unsafe { libc::kill(parent_pid.0, libc::SIGUSR1) };
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            world.exit_subshell(ExitStatus::SUCCESS);
        }
        crate::ForkOutcome::Parent { child } => {
            let spec = simple_spawn_spec("/usr/bin/true");
            let wait_reap = |w: &mut UnixWorld, pid: osh_core::Pid| loop {
                match w.wait_pid(pid, crate::WaitOpts::default()) {
                    Ok(st) => break st,
                    Err(e) if e.is_interrupted() => continue,
                    Err(e) => panic!("waitpid failed: {e:?}"),
                }
            };
            for _ in 0..40 {
                let pid = world.spawn_external(&spec).expect("spawn during flood");
                assert_eq!(
                    wait_reap(&mut world, pid),
                    crate::WaitStatus::Exited(ExitStatus::SUCCESS)
                );
            }
            assert_eq!(
                wait_reap(&mut world, child),
                crate::WaitStatus::Exited(ExitStatus::SUCCESS)
            );
            assert!(
                world.take_pending_signals().contains(sigusr1),
                "expected at least one SIGUSR1 delivered during spawn flood"
            );
            let mut cur = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
            // SAFETY: Queries the current thread's signal mask without modifying it.
            let unblocked = unsafe {
                libc::sigprocmask(libc::SIG_SETMASK, std::ptr::null(), cur.as_mut_ptr()) == 0
                    && libc::sigismember(cur.as_ptr(), libc::SIGUSR1) == 0
            };
            assert!(unblocked, "SIGUSR1 must not remain blocked after spawn");
            world
                .set_signal_disposition(sigusr1, crate::SigDisp::Default)
                .expect("restore SIGUSR1");
        }
    }
}

#[cfg(unix)]
#[test]
fn unix_clone_spawn_works_after_fork_subshell_cow_stack() {
    let mut world = UnixWorld::new();
    let spec = simple_spawn_spec("/usr/bin/true");
    let pid = world.spawn_external(&spec).expect("warm spawn stack");
    assert_eq!(
        world
            .wait_pid(pid, crate::WaitOpts::default())
            .expect("wait"),
        crate::WaitStatus::Exited(ExitStatus::SUCCESS)
    );

    match world.fork_subshell().expect("fork subshell") {
        crate::ForkOutcome::Child => {
            for _ in 0..10 {
                let Ok(cpid) = world.spawn_external(&spec) else {
                    world.exit_subshell(ExitStatus(1));
                };
                if !matches!(
                    world.wait_pid(cpid, crate::WaitOpts::default()),
                    Ok(crate::WaitStatus::Exited(ExitStatus::SUCCESS))
                ) {
                    world.exit_subshell(ExitStatus(2));
                }
            }
            world.exit_subshell(ExitStatus::SUCCESS);
        }
        crate::ForkOutcome::Parent { child } => {
            for _ in 0..10 {
                let ppid = world.spawn_external(&spec).expect("parent spawn");
                assert_eq!(
                    world
                        .wait_pid(ppid, crate::WaitOpts::default())
                        .expect("wait"),
                    crate::WaitStatus::Exited(ExitStatus::SUCCESS)
                );
            }
            assert_eq!(
                world
                    .wait_pid(child, crate::WaitOpts::default())
                    .expect("wait subshell"),
                crate::WaitStatus::Exited(ExitStatus::SUCCESS)
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn unix_clone_spawn_error_paths_leave_zero_zombies_and_zero_leaked_fds() {
    let nfb = |s: &str| osh_core::NulFreeBytes::new(s.as_bytes()).expect("nfb");
    let mut world = UnixWorld::new();
    #[cfg(target_os = "linux")]
    let fds_before = open_fd_count();

    let mut bad_open = simple_spawn_spec("/usr/bin/true");
    bad_open.fd_actions.push(crate::FdAction::Open {
        fd: Fd::STDOUT,
        path: nfb("/nonexistent/osh_missing_dir/file"),
        flags: crate::OpenFlags::READ_ONLY,
        mode: 0,
    });
    let err = world
        .spawn_external(&bad_open)
        .expect_err("missing open target must fail");
    assert_eq!(err.errno(), libc::ENOENT);

    let mut bad_cwd = simple_spawn_spec("/usr/bin/true");
    bad_cwd.cwd = Some(nfb("/nonexistent/osh_missing_dir"));
    let err = world
        .spawn_external(&bad_cwd)
        .expect_err("missing cwd must fail");
    assert_eq!(err.errno(), libc::ENOENT);

    let mut st: libc::c_int = 0;
    // SAFETY: Non-blocking reap check expects no lingering zombie children.
    let reaped = unsafe { libc::waitpid(-1, &raw mut st, libc::WNOHANG) };
    assert!(reaped <= 0, "unexpected unreaped child pid={reaped}");

    #[cfg(target_os = "linux")]
    assert_eq!(
        open_fd_count(),
        fds_before,
        "spawn errors must not leak FDs"
    );
}

#[cfg(unix)]
#[test]
fn unix_clone_spawn_handles_dead_pgid_leader_race() {
    let mut world = UnixWorld::new();
    let mut leader_spec = simple_spawn_spec("/usr/bin/true");
    leader_spec.pgid = Some(osh_core::Pgid(0));
    let leader_pid = world.spawn_external(&leader_spec).expect("spawn leader");
    assert_eq!(
        world
            .wait_pid(leader_pid, crate::WaitOpts::default())
            .expect("wait leader"),
        crate::WaitStatus::Exited(ExitStatus::SUCCESS)
    );

    let mut member_spec = simple_spawn_spec("/usr/bin/true");
    member_spec.pgid = Some(osh_core::Pgid(leader_pid.0));
    let member_pid = world
        .spawn_external(&member_spec)
        .expect("spawn with dead leader pgid");
    assert_eq!(
        world
            .wait_pid(member_pid, crate::WaitOpts::default())
            .expect("wait member"),
        crate::WaitStatus::Exited(ExitStatus::SUCCESS)
    );
}

#[test]
fn mock_world_rename_and_unlink_enforce_posix_errors() {
    let mut world = MockWorld::new();
    world.add_dir("/box");
    world.add_dir("/box/sub");
    world.add_file("/box/src.tmp", b"new-body".to_vec());
    world.add_file("/box/dst.zwc", b"old-body".to_vec());

    let src = NulFreeBytes::new("/box/src.tmp").expect("src");
    let dst = NulFreeBytes::new("/box/dst.zwc").expect("dst");
    let sub = NulFreeBytes::new("/box/sub").expect("sub");
    let missing = NulFreeBytes::new("/box/nope").expect("missing");
    let missing_parent = NulFreeBytes::new("/no-such-dir/out").expect("missing parent");

    assert_eq!(
        world.rename_path(&missing, &dst).unwrap_err().errno(),
        libc::ENOENT
    );
    assert_eq!(
        world
            .rename_path(&src, &missing_parent)
            .unwrap_err()
            .errno(),
        libc::ENOENT
    );
    assert_eq!(
        world.rename_path(&src, &sub).unwrap_err().errno(),
        libc::EISDIR
    );

    world.rename_path(&src, &dst).expect("atomic rename");
    assert_eq!(world.virtual_file("/box/dst.zwc"), Some(&b"new-body"[..]));
    assert_eq!(world.stat(&src).unwrap_err().errno(), libc::ENOENT);

    assert_eq!(world.unlink_path(&sub).unwrap_err().errno(), libc::EISDIR);
    world.unlink_path(&dst).expect("unlink file");
    assert_eq!(world.stat(&dst).unwrap_err().errno(), libc::ENOENT);
    let entries = world
        .read_dir(&NulFreeBytes::new("/box").expect("box"))
        .expect("read_dir");
    assert!(entries.iter().all(|e| e.name.as_bytes() != b"dst.zwc"));
    assert_eq!(world.unlink_path(&dst).unwrap_err().errno(), libc::ENOENT);
}
