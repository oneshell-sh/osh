//! `fork` + `execve`, for what `posix_spawn` cannot do.

use std::io::Read;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

use osh_core::{NulFreeBytes, Pid};

use crate::signal::errno_ptr;
use crate::types::{SpawnSpec, SysError};
use crate::unix::raw_errno;
use crate::unix::spawn::{
    PreparedFdAction, SpawnScratch, apply_exec_prep, fill_cstr_ptrs_mut, is_shell_text,
    script_shell_argv,
};

/// Opens a pipe on which the child reports why it could not start. A successful `execve` closes
/// it. The write end lies above every descriptor that `actions` touch.
fn error_pipe(actions: &[PreparedFdAction]) -> Result<(std::io::PipeReader, OwnedFd), SysError> {
    let pipe_error = |err: std::io::Error| SysError::new(err.raw_os_error().unwrap_or(0), "pipe");
    let (reader, writer) = std::io::pipe().map_err(pipe_error)?;
    let above = actions
        .iter()
        .map(|action| match *action {
            PreparedFdAction::Open { fd, .. } | PreparedFdAction::Close(fd) => fd,
            PreparedFdAction::Dup2 { from, to } => from.max(to),
        })
        .max()
        .map_or(0, |highest| highest.saturating_add(1));
    // SAFETY: `writer` is open, and the call touches no memory.
    let raw = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_DUPFD_CLOEXEC, above) };
    if raw < 0 {
        return Err(SysError::last_os_error("fcntl(F_DUPFD_CLOEXEC)"));
    }
    // SAFETY: `fcntl` just returned `raw`, and nothing else owns it.
    Ok((reader, unsafe { OwnedFd::from_raw_fd(raw) }))
}

/// Starts `spec`, and returns an error if the child could not reach `execve` or it failed.
pub(super) fn spawn_via_fork_exec(
    spec: &SpawnSpec,
    envp: &[NulFreeBytes],
    scratch: &mut SpawnScratch,
) -> Result<Pid, SysError> {
    // Everything the child needs is built before `fork`, so it allocates and drops nothing.
    let program_ptr = spec.program.as_c_str().as_ptr();
    fill_cstr_ptrs_mut(&mut scratch.argv_ptrs, &spec.argv, Some(&spec.program));
    fill_cstr_ptrs_mut(&mut scratch.envp_ptrs, envp, None);
    let (shell_prog, shell_argv) =
        script_shell_argv(spec, spec.program.as_c_str(), &scratch.argv_ptrs);
    let cwd_ptr = spec.cwd.as_ref().map(|p| p.as_c_str().as_ptr());
    let reset_mask = spec.reset_signals.as_raw();
    scratch.fill_fd_actions(&spec.fd_actions);
    let envp_ptr = scratch.envp_ptrs.as_ptr().cast::<*const libc::c_char>();
    let (mut reader, writer) = error_pipe(&scratch.fd_actions)?;
    let writer_fd = writer.as_raw_fd();

    // SAFETY: `osh` is single-threaded; child path executes only async-signal-safe syscalls.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(SysError::last_os_error("fork"));
    }
    if pid == 0 {
        // SAFETY: Every pointer refers to memory inherited across `fork`, which stays valid until
        // `execve`. Each call is async-signal-safe, and `_exit` runs no destructors.
        unsafe {
            // The leader of the group may have gone already. Then the child leads its own.
            let grouped = spec.pgid.is_none_or(|group| {
                libc::setpgid(0, group.0) == 0
                    || (group.0 != 0
                        && matches!(*errno_ptr(), libc::EPERM | libc::ESRCH)
                        && libc::setpgid(0, 0) == 0)
            });
            if grouped && apply_exec_prep(reset_mask, cwd_ptr, &scratch.fd_actions) {
                libc::execve(program_ptr, scratch.argv_ptrs.as_ptr().cast(), envp_ptr);
                if *errno_ptr() == libc::ENOEXEC && is_shell_text(spec.program.as_c_str()) {
                    libc::execve(shell_prog.as_ptr(), shell_argv.as_ptr().cast(), envp_ptr);
                }
            }
            let errno = (*errno_ptr()).to_ne_bytes();
            let _ = libc::write(writer_fd, errno.as_ptr().cast(), errno.len());
            libc::_exit(127);
        }
    }
    drop(writer);
    let mut errno = [0; size_of::<libc::c_int>()];
    if reader.read_exact(&mut errno).is_err() {
        return Ok(Pid(pid));
    }
    let mut status = 0;
    // SAFETY: `status` is writable. The child is ours and exits at once.
    while unsafe { libc::waitpid(pid, &raw mut status, 0) } < 0 && raw_errno() == libc::EINTR {}
    Err(SysError::new(
        libc::c_int::from_ne_bytes(errno),
        "fork_exec",
    ))
}

/// Replaces the current process image with `spec` using `envp` (returns only on error).
///
/// Signals listed in `spec.reset_signals` are saved before being reset to `SIG_DFL` and restored
/// if `apply_exec_prep` or `execve` fails, so callers that stay alive (e.g. Bash `execfail`) keep
/// their interactive signal dispositions intact.
pub(super) fn exec_replace_with_envp(
    spec: &SpawnSpec,
    envp: &[NulFreeBytes],
    scratch: &mut SpawnScratch,
) -> Result<(), SysError> {
    let program_ptr = spec.program.as_c_str().as_ptr();
    fill_cstr_ptrs_mut(&mut scratch.argv_ptrs, &spec.argv, Some(&spec.program));
    fill_cstr_ptrs_mut(&mut scratch.envp_ptrs, envp, None);
    let (shell_prog, shell_argv) =
        script_shell_argv(spec, spec.program.as_c_str(), &scratch.argv_ptrs);
    let cwd_ptr = spec.cwd.as_ref().map(|p| p.as_c_str().as_ptr());
    let mut reset_mask = spec.reset_signals.as_raw();
    scratch.fill_fd_actions(&spec.fd_actions);

    // SAFETY: All pointer arrays remain valid until `execve` replaces the process image or returns
    // an error. Every saved `sigaction` is initialized by `libc::sigaction` before being restored.
    unsafe {
        let mut saved_sigs: [MaybeUninit<(libc::c_int, libc::sigaction)>; 64] =
            [const { MaybeUninit::uninit() }; 64];
        let mut saved_len = 0usize;
        while reset_mask != 0 && saved_len < saved_sigs.len() {
            let sig = reset_mask.trailing_zeros() as libc::c_int;
            reset_mask &= reset_mask - 1;
            let mut dfl = MaybeUninit::<libc::sigaction>::zeroed();
            let dfl_ptr = dfl.as_mut_ptr();
            if libc::sigemptyset(&raw mut (*dfl_ptr).sa_mask) == 0 {
                let mut dfl = dfl.assume_init();
                dfl.sa_flags = 0;
                dfl.sa_sigaction = libc::SIG_DFL;
                let mut prev = MaybeUninit::<libc::sigaction>::zeroed();
                if libc::sigaction(sig, &raw const dfl, prev.as_mut_ptr()) == 0 {
                    saved_sigs[saved_len].write((sig, prev.assume_init()));
                    saved_len += 1;
                }
            }
        }

        let restore_saved = |saved: &[MaybeUninit<(libc::c_int, libc::sigaction)>]| {
            for entry in saved {
                let (sig, prev) = entry.assume_init_read();
                let _ = libc::sigaction(sig, &raw const prev, ptr::null_mut());
            }
        };

        if !apply_exec_prep(0, cwd_ptr, &scratch.fd_actions) {
            let err = SysError::last_os_error("exec_prep");
            restore_saved(&saved_sigs[..saved_len]);
            return Err(err);
        }
        libc::execve(
            program_ptr,
            scratch.argv_ptrs.as_ptr().cast::<*const libc::c_char>(),
            scratch.envp_ptrs.as_ptr().cast::<*const libc::c_char>(),
        );
        let mut err = SysError::last_os_error("execve");
        if err.errno() == libc::ENOEXEC && is_shell_text(spec.program.as_c_str()) {
            libc::execve(
                shell_prog.as_ptr(),
                shell_argv.as_ptr().cast::<*const libc::c_char>(),
                scratch.envp_ptrs.as_ptr().cast::<*const libc::c_char>(),
            );
            err = SysError::last_os_error("execve");
        }
        restore_saved(&saved_sigs[..saved_len]);
        Err(err)
    }
}

#[cfg(test)]
mod tests {
    use osh_core::{Fd, NulFreeBytes, Pgid, Pid};

    use super::spawn_via_fork_exec;
    use crate::types::{FdAction, OpenFlags, SignalSet, SpawnSpec};
    use crate::unix::spawn::SpawnScratch;

    fn path(text: &str) -> NulFreeBytes {
        NulFreeBytes::new(text.as_bytes()).expect("no NUL")
    }

    fn spec(program: &str) -> SpawnSpec {
        SpawnSpec {
            program: path(program),
            argv: vec![path(program)],
            envp: Vec::new(),
            script_shell: None,
            fd_actions: Vec::new(),
            cwd: None,
            pgid: None,
            reset_signals: SignalSet::default(),
        }
    }

    fn errno(spec: &SpawnSpec) -> Option<i32> {
        let started = spawn_via_fork_exec(spec, &[], &mut SpawnScratch::new());
        started.map(wait).map_err(|err| err.errno()).err()
    }

    fn wait(pid: Pid) -> i32 {
        let mut status = 0;
        // SAFETY: `status` is writable, and the caller started `pid`.
        assert_eq!(unsafe { libc::waitpid(pid.0, &raw mut status, 0) }, pid.0);
        status
    }

    #[test]
    fn the_parent_learns_why_a_child_did_not_start() {
        assert_eq!(errno(&spec("/nonexistent")), Some(libc::ENOENT));
        assert_eq!(errno(&spec("/")), Some(libc::EACCES));
        let mut no_cwd = spec("/usr/bin/true");
        no_cwd.cwd = Some(path("/nonexistent"));
        assert_eq!(errno(&no_cwd), Some(libc::ENOENT));
        let mut no_file = spec("/usr/bin/true");
        no_file.fd_actions.push(FdAction::Open {
            fd: Fd::STDOUT,
            path: path("/nonexistent/file"),
            flags: OpenFlags::READ_ONLY,
            mode: 0,
        });
        assert_eq!(errno(&no_file), Some(libc::ENOENT));
    }

    #[test]
    fn a_child_starts_when_the_leader_of_its_group_is_gone() {
        let mut leader = spec("/usr/bin/true");
        leader.pgid = Some(Pgid(0));
        let pid = spawn_via_fork_exec(&leader, &[], &mut SpawnScratch::new()).expect("leader");
        assert_eq!(wait(pid), 0);
        let mut member = spec("/usr/bin/true");
        member.pgid = Some(Pgid(pid.0));
        let pid = spawn_via_fork_exec(&member, &[], &mut SpawnScratch::new()).expect("member");
        assert_eq!(wait(pid), 0);
    }

    #[test]
    fn exec_replace_failure_restores_ignored_signals() {
        use std::mem::MaybeUninit;

        use osh_core::Signal;

        use super::exec_replace_with_envp;

        // SAFETY: Installs and queries process disposition for `SIGUSR2` within this test and
        // restores `SIG_DFL` before returning.
        unsafe {
            let mut ign = MaybeUninit::<libc::sigaction>::zeroed();
            let ign_ptr = ign.as_mut_ptr();
            assert_eq!(libc::sigemptyset(&raw mut (*ign_ptr).sa_mask), 0);
            let mut ign = ign.assume_init();
            ign.sa_flags = 0;
            ign.sa_sigaction = libc::SIG_IGN;
            let mut old_before = MaybeUninit::<libc::sigaction>::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &raw const ign, old_before.as_mut_ptr()),
                0
            );

            let mut fail_spec = spec("/nonexistent");
            fail_spec.reset_signals.insert(Signal(libc::SIGUSR2));
            let err = exec_replace_with_envp(&fail_spec, &[], &mut SpawnScratch::new())
                .expect_err("execve /nonexistent must fail");
            assert_eq!(err.errno(), libc::ENOENT);

            let mut after = MaybeUninit::<libc::sigaction>::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, std::ptr::null(), after.as_mut_ptr()),
                0
            );
            let after_handler = after.assume_init().sa_sigaction;

            let old_before = old_before.assume_init();
            let _ = libc::sigaction(libc::SIGUSR2, &raw const old_before, std::ptr::null_mut());
            assert_eq!(
                after_handler,
                libc::SIG_IGN,
                "SIGUSR2 disposition must be restored after failed exec_replace"
            );
        }
    }
}
