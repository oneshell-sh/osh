//! Process spawning (`posix_spawn` fast path + async-signal-safe `fork`/`execve`) and
//! single-threaded forked `multios` tee/cat helpers for [`crate::UnixWorld`].

use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::ptr;

use osh_core::{Fd, NulFreeBytes, Pid};

use crate::signal::SignalBridge;
use crate::types::{FdAction, SignalSet, SpawnSpec, SysError};
use crate::unix::raw_errno;

const MULTIO_BUF_SIZE: usize = 8192;

/// Reusable parent-side scratch buffers for spawning external processes.
#[derive(Debug, Default)]
pub(super) struct SpawnScratch {
    pub(super) argv_ptrs: Vec<*mut libc::c_char>,
    pub(super) envp_ptrs: Vec<*mut libc::c_char>,
    pub(super) fd_actions: Vec<PreparedFdAction>,
    #[cfg(target_os = "linux")]
    pub(super) stack: Option<super::clone_spawn::ReusableSpawnStack>,
}

impl SpawnScratch {
    #[inline]
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            argv_ptrs: Vec::new(),
            envp_ptrs: Vec::new(),
            fd_actions: Vec::new(),
            #[cfg(target_os = "linux")]
            stack: None,
        }
    }

    pub(super) fn fill_fd_actions(&mut self, actions: &[FdAction]) {
        self.fd_actions.clear();
        if self.fd_actions.capacity() < actions.len() {
            self.fd_actions
                .reserve(actions.len() - self.fd_actions.capacity());
        }
        for a in actions {
            self.fd_actions.push(match a {
                FdAction::Open {
                    fd,
                    path,
                    flags,
                    mode,
                } => PreparedFdAction::Open {
                    fd: fd.as_raw(),
                    path: path.as_c_str().as_ptr(),
                    oflags: flags.to_libc_flags(),
                    mode: *mode as libc::c_uint,
                },
                FdAction::Dup2 { from, to } => PreparedFdAction::Dup2 {
                    from: from.as_raw(),
                    to: to.as_raw(),
                },
                FdAction::Close(fd) => PreparedFdAction::Close(fd.as_raw()),
            });
        }
    }
}

/// Spawns an external process using Linux reusable-stack `clone(CLONE_VM | CLONE_VFORK)` when
/// available, otherwise `posix_spawn` or async-signal-safe `fork` + `execve`.
pub(super) fn spawn_external_with_envp(
    spec: &SpawnSpec,
    envp: &[NulFreeBytes],
    scratch: &mut SpawnScratch,
    signals: &SignalBridge,
) -> Result<Pid, SysError> {
    #[cfg(target_os = "linux")]
    {
        let caught_mask = signals.caught_mask();
        match super::clone_spawn::try_spawn_via_clone(spec, envp, scratch, caught_mask) {
            super::clone_spawn::CloneSpawnResult::Spawned(pid) => return Ok(pid),
            super::clone_spawn::CloneSpawnResult::Failed(err) => return Err(err),
            super::clone_spawn::CloneSpawnResult::Unsupported => {}
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = signals;

    if spec.cwd.is_none() && spec.pgid.is_none() {
        spawn_via_posix_spawn(spec, envp, &mut scratch.argv_ptrs, &mut scratch.envp_ptrs)
    } else {
        super::fork_exec::spawn_via_fork_exec(spec, envp, scratch)
    }
}

/// Spawns a single-threaded forked child copying `input` to all `outputs`.
pub(super) fn spawn_multio_tee(input: Fd, outputs: &[Fd]) -> Result<Pid, SysError> {
    let keep = sorted_keep_fds(input, outputs);
    // SAFETY: `osh` is single-threaded; forked child uses only stack memory and raw syscalls.
    let rc = unsafe { libc::fork() };
    if rc < 0 {
        return Err(SysError::last_os_error("fork(multio_tee)"));
    }
    if rc > 0 {
        return Ok(Pid(rc));
    }

    // Close every inherited descriptor except `input` and `outputs` so write ends
    // held by the parent do not prevent EOF on `input`.
    close_all_except(&keep);

    let mut buf = [0u8; MULTIO_BUF_SIZE];
    let mut exit_code: libc::c_int = 0;
    loop {
        // SAFETY: `buf` is valid stack storage; `read` is async-signal-safe.
        let n = unsafe {
            libc::read(
                input.as_raw(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n == 0 {
            break;
        }
        if n < 0 {
            if raw_errno() == libc::EINTR {
                continue;
            }
            exit_code = 1;
            break;
        }
        let chunk = &buf[..n as usize];
        for &out_fd in outputs {
            if !write_all_raw(out_fd, chunk) {
                exit_code = 1;
            }
        }
    }
    // SAFETY: Best-effort close of relay descriptors before immediate `_exit`.
    unsafe {
        let _ = libc::close(input.as_raw());
        for &out_fd in outputs {
            let _ = libc::close(out_fd.as_raw());
        }
        libc::_exit(exit_code);
    }
}

/// Spawns a single-threaded forked child concatenating `inputs` sequentially to `output`.
pub(super) fn spawn_multio_cat(inputs: &[Fd], output: Fd) -> Result<Pid, SysError> {
    let keep = sorted_keep_fds(output, inputs);
    // SAFETY: `osh` is single-threaded; forked child uses only stack memory and raw syscalls.
    let rc = unsafe { libc::fork() };
    if rc < 0 {
        return Err(SysError::last_os_error("fork(multio_cat)"));
    }
    if rc > 0 {
        return Ok(Pid(rc));
    }

    // Close every inherited descriptor except `inputs` and `output` so writer ends
    // do not block EOF on any input pipe.
    close_all_except(&keep);

    let mut buf = [0u8; MULTIO_BUF_SIZE];
    let mut exit_code: libc::c_int = 0;
    for &in_fd in inputs {
        loop {
            // SAFETY: `buf` is valid stack storage; `read` is async-signal-safe.
            let n = unsafe {
                libc::read(
                    in_fd.as_raw(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n == 0 {
                break;
            }
            if n < 0 {
                if raw_errno() == libc::EINTR {
                    continue;
                }
                exit_code = 1;
                break;
            }
            if !write_all_raw(output, &buf[..n as usize]) {
                exit_code = 1;
                break;
            }
        }
        // SAFETY: Close finished input descriptor in child before moving to next input.
        let _ = unsafe { libc::close(in_fd.as_raw()) };
    }
    // SAFETY: Close output descriptor and terminate child via `_exit`.
    unsafe {
        let _ = libc::close(output.as_raw());
        libc::_exit(exit_code);
    }
}

fn sorted_keep_fds(single: Fd, slice: &[Fd]) -> Vec<u32> {
    let mut keep = Vec::with_capacity(1 + slice.len());
    keep.push(single.as_u32());
    for &fd in slice {
        keep.push(fd.as_u32());
    }
    keep.sort_unstable();
    keep.dedup();
    keep
}

/// Closes every file descriptor not present in sorted slice `keep`.
///
/// Async-signal-safe and allocation-free; intended solely for forked relay children.
fn close_all_except(keep: &[u32]) {
    #[cfg(target_os = "linux")]
    if close_all_via_close_range(keep) || close_all_via_proc_self_fd(keep) {
        return;
    }
    close_all_via_rlimit_loop(keep);
}

#[cfg(target_os = "linux")]
fn close_all_via_close_range(keep: &[u32]) -> bool {
    let range = |lo: u32, hi: u32| {
        // SAFETY: `SYS_close_range` closes descriptors in `[lo, hi]` with flags `0`.
        unsafe { libc::syscall(libc::SYS_close_range, lo, hi, 0 as libc::c_uint) == 0 }
    };
    let mut next_lo: u32 = 0;
    for &fd in keep {
        if next_lo < fd && !range(next_lo, fd - 1) {
            return false;
        }
        next_lo = fd.saturating_add(1);
    }
    next_lo == u32::MAX || range(next_lo, u32::MAX)
}

#[cfg(target_os = "linux")]
fn close_all_via_proc_self_fd(keep: &[u32]) -> bool {
    const FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    let (mut buf, mut batch) = ([0u8; 4096], [0 as libc::c_int; 256]);
    loop {
        // SAFETY: Static NUL-terminated path; `O_CLOEXEC` prevents leaking `dir_fd`.
        let dir_fd = unsafe { libc::open(c"/proc/self/fd".as_ptr(), FLAGS) };
        if dir_fd < 0 {
            return false;
        }
        let (mut count, mut overflow) = (0usize, false);
        let read_ok = 'scan: loop {
            // SAFETY: `dir_fd` is open and `buf` is valid writable stack storage.
            let n =
                unsafe { libc::syscall(libc::SYS_getdents64, dir_fd, buf.as_mut_ptr(), buf.len()) };
            if n <= 0 {
                if n < 0 && raw_errno() == libc::EINTR {
                    continue;
                }
                break 'scan n == 0;
            }
            let (mut off, end) = (0usize, n as usize);
            while off + 20 <= end {
                let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
                if reclen < 20 || off + reclen > end {
                    break 'scan false;
                }
                let name = &buf[off + 19..off + reclen];
                let parsed = (name[0] != 0)
                    .then(|| {
                        name.iter()
                            .take_while(|&&b| b != 0)
                            .try_fold(0u32, |acc, &b| {
                                let d = b.is_ascii_digit().then(|| u32::from(b - b'0'))?;
                                acc.checked_mul(10)?.checked_add(d)
                            })
                    })
                    .flatten();
                if let Some(fd) = parsed
                    && fd != dir_fd as u32
                    && keep.binary_search(&fd).is_err()
                    && let Ok(raw) = libc::c_int::try_from(fd)
                {
                    if count < batch.len() {
                        batch[count] = raw;
                        count += 1;
                    } else {
                        overflow = true;
                    }
                }
                off += reclen;
            }
        };
        // SAFETY: `dir_fd` was opened above and is excluded from `batch`.
        let _ = unsafe { libc::close(dir_fd) };
        if !read_ok {
            return false;
        }
        // SAFETY: Best-effort close of unused descriptors in forked child.
        let closed = batch[..count]
            .iter()
            .filter(|&&raw| unsafe { libc::close(raw) } == 0)
            .count();
        if !overflow || closed == 0 {
            return true;
        }
    }
}

fn close_all_via_rlimit_loop(keep: &[u32]) {
    // Bounded fallback when neither `close_range` nor `/proc/self/fd` is available (e.g. macOS
    // or restricted chroots). Capped at 65536 so huge soft limits cannot stall the forked child.
    let mut rlim = MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: `rlim` is valid writable storage for `getrlimit(RLIMIT_NOFILE, ...)`.
    let cap = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, rlim.as_mut_ptr()) } == 0 {
        // SAFETY: `getrlimit` returned 0 so `rlim` is initialized.
        let cur = unsafe { rlim.assume_init().rlim_cur };
        u32::try_from(cur).unwrap_or(65536).clamp(4096, 65536)
    } else {
        4096
    };
    let mut next_lo: u32 = 0;
    for &fd in keep.iter().chain(std::iter::once(&cap.saturating_add(1))) {
        if next_lo < fd {
            for raw in next_lo..=(fd - 1).min(cap) {
                // SAFETY: Best-effort close of unused descriptor in forked child.
                let _ = unsafe { libc::close(raw as libc::c_int) };
            }
        }
        next_lo = fd.saturating_add(1);
    }
}

struct SpawnFileActions(libc::posix_spawn_file_actions_t);

impl SpawnFileActions {
    fn new() -> Result<Self, SysError> {
        let mut raw = MaybeUninit::<libc::posix_spawn_file_actions_t>::uninit();
        // SAFETY: `raw` is valid uninitialized storage for `posix_spawn_file_actions_init`.
        let rc = unsafe { libc::posix_spawn_file_actions_init(raw.as_mut_ptr()) };
        if rc != 0 {
            return Err(SysError::new(rc, "posix_spawn_file_actions_init"));
        }
        // SAFETY: `posix_spawn_file_actions_init` returned 0 so `raw` is initialized.
        Ok(Self(unsafe { raw.assume_init() }))
    }

    fn add_action(&mut self, action: &FdAction) -> Result<(), SysError> {
        let rc = match action {
            FdAction::Open {
                fd,
                path,
                flags,
                mode,
            } => {
                // SAFETY: `self.0` is initialized and `path.as_c_str()` is NUL-terminated.
                unsafe {
                    libc::posix_spawn_file_actions_addopen(
                        &raw mut self.0,
                        fd.as_raw(),
                        path.as_c_str().as_ptr(),
                        flags.to_libc_flags(),
                        *mode as libc::mode_t,
                    )
                }
            }
            FdAction::Dup2 { from, to } => {
                // SAFETY: `self.0` is initialized and descriptors are non-negative integers.
                unsafe {
                    libc::posix_spawn_file_actions_adddup2(
                        &raw mut self.0,
                        from.as_raw(),
                        to.as_raw(),
                    )
                }
            }
            FdAction::Close(fd) => {
                // SAFETY: `self.0` is initialized and `fd` is a non-negative integer.
                unsafe { libc::posix_spawn_file_actions_addclose(&raw mut self.0, fd.as_raw()) }
            }
        };
        if rc != 0 {
            return Err(SysError::new(rc, "posix_spawn_file_actions"));
        }
        Ok(())
    }

    fn as_ptr(&self) -> *const libc::posix_spawn_file_actions_t {
        &raw const self.0
    }
}

impl Drop for SpawnFileActions {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by `posix_spawn_file_actions_init`.
        let _ = unsafe { libc::posix_spawn_file_actions_destroy(&raw mut self.0) };
    }
}

struct SpawnAttr(libc::posix_spawnattr_t);

impl SpawnAttr {
    fn for_reset_signals(reset: SignalSet) -> Result<Self, SysError> {
        let mut raw = MaybeUninit::<libc::posix_spawnattr_t>::uninit();
        // SAFETY: `raw` is valid uninitialized storage for `posix_spawnattr_init`.
        let rc = unsafe { libc::posix_spawnattr_init(raw.as_mut_ptr()) };
        if rc != 0 {
            return Err(SysError::new(rc, "posix_spawnattr_init"));
        }
        // SAFETY: `posix_spawnattr_init` returned 0 so `raw` is initialized.
        let mut attr = Self(unsafe { raw.assume_init() });

        let mut sigset = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: `sigset` is valid uninitialized storage for `sigemptyset`.
        if unsafe { libc::sigemptyset(sigset.as_mut_ptr()) } != 0 {
            return Err(SysError::last_os_error("sigemptyset"));
        }
        // SAFETY: `sigemptyset` returned 0 so `sigset` is initialized.
        let mut sigset = unsafe { sigset.assume_init() };
        for sig in reset {
            // SAFETY: `sigset` is initialized and `sig.0` is in `1..=63`.
            let _ = unsafe { libc::sigaddset(&raw mut sigset, sig.0 as libc::c_int) };
        }

        // SAFETY: `attr.0` and `sigset` are initialized.
        let rc = unsafe { libc::posix_spawnattr_setsigdefault(&raw mut attr.0, &raw const sigset) };
        if rc != 0 {
            return Err(SysError::new(rc, "posix_spawnattr_setsigdefault"));
        }
        // SAFETY: `attr.0` is initialized and `POSIX_SPAWN_SETSIGDEF` is a valid flag.
        let rc = unsafe {
            libc::posix_spawnattr_setflags(
                &raw mut attr.0,
                libc::POSIX_SPAWN_SETSIGDEF as libc::c_short,
            )
        };
        if rc != 0 {
            return Err(SysError::new(rc, "posix_spawnattr_setflags"));
        }
        Ok(attr)
    }

    fn as_ptr(&self) -> *const libc::posix_spawnattr_t {
        &raw const self.0
    }
}

impl Drop for SpawnAttr {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by `posix_spawnattr_init`.
        let _ = unsafe { libc::posix_spawnattr_destroy(&raw mut self.0) };
    }
}

/// Pre-validated POD FD action allocated before `fork` so the child performs zero allocations.
#[derive(Debug)]
pub(super) enum PreparedFdAction {
    Open {
        fd: libc::c_int,
        path: *const libc::c_char,
        oflags: libc::c_int,
        mode: libc::c_uint,
    },
    Dup2 {
        from: libc::c_int,
        to: libc::c_int,
    },
    Close(libc::c_int),
}

pub(super) fn fill_cstr_ptrs_mut(
    ptrs: &mut Vec<*mut libc::c_char>,
    items: &[NulFreeBytes],
    fallback: Option<&NulFreeBytes>,
) {
    ptrs.clear();
    let needed = items.len().max(1) + 1;
    if ptrs.capacity() < needed {
        ptrs.reserve(needed - ptrs.capacity());
    }
    if items.is_empty() {
        if let Some(first) = fallback {
            ptrs.push(first.as_c_str().as_ptr().cast_mut());
        }
    } else {
        for item in items {
            ptrs.push(item.as_c_str().as_ptr().cast_mut());
        }
    }
    ptrs.push(ptr::null_mut());
}

fn spawn_via_posix_spawn(
    spec: &SpawnSpec,
    envp: &[NulFreeBytes],
    argv_ptrs: &mut Vec<*mut libc::c_char>,
    envp_ptrs: &mut Vec<*mut libc::c_char>,
) -> Result<Pid, SysError> {
    fill_cstr_ptrs_mut(argv_ptrs, &spec.argv, Some(&spec.program));
    fill_cstr_ptrs_mut(envp_ptrs, envp, None);

    let mut actions = if spec.fd_actions.is_empty() {
        None
    } else {
        let mut fa = SpawnFileActions::new()?;
        for action in &spec.fd_actions {
            fa.add_action(action)?;
        }
        Some(fa)
    };

    let attr = if spec.reset_signals.is_empty() {
        None
    } else {
        Some(SpawnAttr::for_reset_signals(spec.reset_signals)?)
    };

    let actions_ptr = actions.as_mut().map_or(ptr::null(), |fa| fa.as_ptr());
    let attr_ptr = attr.as_ref().map_or(ptr::null(), SpawnAttr::as_ptr);
    let mut child_pid: libc::pid_t = 0;

    let mut spawn = |program: &CStr, argv: &[*mut libc::c_char]| {
        // SAFETY: `program`, `argv`, and `envp_ptrs` hold valid NUL-terminated C strings kept alive
        // across the call, terminated by null pointers. `actions_ptr` and `attr_ptr` are either
        // null or point to initialized `posix_spawn` objects kept alive across the call. POSIX
        // guarantees `posix_spawn` does not mutate `argv` or `envp` string contents.
        unsafe {
            libc::posix_spawn(
                &raw mut child_pid,
                program.as_ptr(),
                actions_ptr,
                attr_ptr,
                argv.as_ptr(),
                envp_ptrs.as_ptr(),
            )
        }
    };
    let program = spec.program.as_c_str();
    let mut rc = spawn(program, argv_ptrs);
    if rc == libc::ENOEXEC && is_shell_text(program) {
        let (shell_prog, shell_argv) = script_shell_argv(spec, program, argv_ptrs);
        rc = spawn(shell_prog, &shell_argv);
    }
    if rc != 0 {
        return Err(SysError::new(rc, "posix_spawn"));
    }
    Ok(Pid(child_pid))
}

/// Runs executable files that have no `#!` line.
const SCRIPT_SHELL: &CStr = c"/bin/sh";

/// The executable and arguments that run `program` when it lacks a `#!` line.
pub(super) fn script_shell_argv<'a>(
    spec: &'a SpawnSpec,
    program: &'a CStr,
    argv: &[*mut libc::c_char],
) -> (&'a CStr, Vec<*mut libc::c_char>) {
    let mut shell_argv = Vec::with_capacity(argv.len() + 4);
    let shell_prog = if let Some((exe, child_argv0)) = spec.script_shell.as_ref() {
        let argv0 = if child_argv0.as_bytes().is_empty() {
            exe
        } else {
            child_argv0
        };
        shell_argv.push(argv0.as_c_str().as_ptr().cast_mut());
        shell_argv.push(c"--".as_ptr().cast_mut());
        exe.as_c_str()
    } else {
        shell_argv.push(SCRIPT_SHELL.as_ptr().cast_mut());
        if matches!(program.to_bytes().first(), Some(b'-' | b'+')) {
            shell_argv.push(c"--".as_ptr().cast_mut());
        }
        SCRIPT_SHELL
    };
    shell_argv.push(program.as_ptr().cast_mut());
    shell_argv.extend_from_slice(&argv[1..]);
    (shell_prog, shell_argv)
}

/// Whether a file that the kernel does not recognize can be a shell script: its first line must
/// not have a NUL byte. Makes only async-signal-safe calls.
pub(super) fn is_shell_text(program: &CStr) -> bool {
    let mut head = [0u8; 128];
    // SAFETY: `program` is NUL-terminated, `head` is valid storage, and the descriptor is closed
    // before it can be used for anything else.
    let len = unsafe {
        let fd = libc::open(program.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return false;
        }
        let len = libc::read(fd, head.as_mut_ptr().cast::<libc::c_void>(), head.len());
        let _ = libc::close(fd);
        len
    };
    let Ok(len) = usize::try_from(len) else {
        return false;
    };
    !head[..len]
        .iter()
        .take_while(|&&byte| byte != b'\n')
        .any(|&byte| byte == 0)
}

/// Replaces the current process image with `spec` using `envp` (returns only on error).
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
    let reset_mask = spec.reset_signals.as_raw();
    scratch.fill_fd_actions(&spec.fd_actions);

    // SAFETY: All pointer arrays remain valid until `execve` replaces the process image.
    unsafe {
        if !apply_exec_prep(reset_mask, cwd_ptr, &scratch.fd_actions) {
            return Err(SysError::last_os_error("exec_prep"));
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
        Err(err)
    }
}

/// Applies signal resets, `chdir`, and FD actions prior to `execve`. Returns `false` with `errno`
/// set by the first step that failed.
pub(super) unsafe fn apply_exec_prep(
    mut reset_mask: u64,
    cwd_ptr: Option<*const libc::c_char>,
    actions: &[PreparedFdAction],
) -> bool {
    // SAFETY: Caller guarantees `cwd_ptr` and `actions` pointers are valid NUL-terminated C strings.
    unsafe {
        while reset_mask != 0 {
            let sig = reset_mask.trailing_zeros() as libc::c_int;
            reset_mask &= reset_mask - 1;
            let mut sa = MaybeUninit::<libc::sigaction>::zeroed();
            let ptr = sa.as_mut_ptr();
            if libc::sigemptyset(&raw mut (*ptr).sa_mask) == 0 {
                let mut sa = sa.assume_init();
                sa.sa_flags = 0;
                sa.sa_sigaction = libc::SIG_DFL;
                let _ = libc::sigaction(sig, &raw const sa, ptr::null_mut());
            }
        }
        if let Some(cwd) = cwd_ptr
            && libc::chdir(cwd) != 0
        {
            return false;
        }
        for action in actions {
            match *action {
                PreparedFdAction::Open {
                    fd,
                    path,
                    oflags,
                    mode,
                } => {
                    let opened = loop {
                        let res = libc::open(path, oflags, mode);
                        if res >= 0 {
                            break res;
                        }
                        if *crate::signal::errno_ptr() != libc::EINTR {
                            return false;
                        }
                    };
                    if opened != fd {
                        loop {
                            if libc::dup2(opened, fd) >= 0 {
                                break;
                            }
                            if *crate::signal::errno_ptr() != libc::EINTR {
                                return false;
                            }
                        }
                        let _ = libc::close(opened);
                    }
                }
                PreparedFdAction::Dup2 { from, to } => {
                    if from == to {
                        let cur = libc::fcntl(to, libc::F_GETFD);
                        if cur < 0 {
                            return false;
                        }
                        if (cur & libc::FD_CLOEXEC) != 0
                            && libc::fcntl(to, libc::F_SETFD, cur & !libc::FD_CLOEXEC) < 0
                        {
                            return false;
                        }
                    } else {
                        loop {
                            if libc::dup2(from, to) >= 0 {
                                break;
                            }
                            if *crate::signal::errno_ptr() != libc::EINTR {
                                return false;
                            }
                        }
                    }
                }
                PreparedFdAction::Close(fd) => {
                    let _ = libc::close(fd);
                }
            }
        }
        true
    }
}

fn write_all_raw(fd: Fd, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        // SAFETY: `data` is a valid readable slice; `libc::write` is async-signal-safe.
        let n = unsafe {
            libc::write(
                fd.as_raw(),
                data.as_ptr().cast::<libc::c_void>(),
                data.len(),
            )
        };
        if n > 0 {
            data = &data[n as usize..];
        } else if n < 0 && raw_errno() == libc::EINTR {
            continue;
        } else {
            return false;
        }
    }
    true
}
