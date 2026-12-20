//! Linux reusable-stack `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)` spawn fast path.
//!
//! Avoids glibc `posix_spawn`'s per-spawn `mmap(32 KiB)` / `munmap(32 KiB)` helper stack
//! allocation and skips `rt_sigprocmask` when no `SigDisp::Catch` handler is installed.
//! Runs the child strictly on its own guard-paged stack (never raw `vfork()` sharing the
//! parent's Rust stack frame) and does not pass `CLONE_SIGHAND`, `CLONE_FILES`, or `CLONE_FS`.

use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};

use osh_core::{NulFreeBytes, Pid};

use crate::signal::errno_ptr;
use crate::types::{SpawnSpec, SysError};
use crate::unix::raw_errno;
use crate::unix::spawn::{
    PreparedFdAction, SpawnScratch, apply_exec_prep, fill_cstr_ptrs_mut, is_shell_text,
    script_shell_argv,
};

const DEFAULT_PAGE_SIZE: usize = 4096;
const MIN_STACK_SIZE: usize = 32 * 1024;
const PR_SET_VMA: libc::c_int = 0x5356_4d41;
const PR_SET_VMA_ANON_NAME: libc::c_ulong = 0;

/// Guard-paged reusable child stack owned by `UnixWorld` and kept across spawns.
pub(super) struct ReusableSpawnStack {
    base: *mut libc::c_void,
    total_len: usize,
    stack_top: *mut libc::c_void,
}

impl std::fmt::Debug for ReusableSpawnStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReusableSpawnStack")
            .field("base", &self.base)
            .field("total_len", &self.total_len)
            .finish()
    }
}

impl ReusableSpawnStack {
    fn new() -> Result<Self, SysError> {
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        let page_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = if page_raw > 0 {
            page_raw as usize
        } else {
            DEFAULT_PAGE_SIZE
        };
        let guard_size = page_size;
        let stack_size = MIN_STACK_SIZE.max(page_size);
        let total_len = guard_size
            .checked_add(stack_size)
            .ok_or_else(|| SysError::new(libc::ENOMEM, "mmap(spawn_stack)"))?;

        // SAFETY: Anonymous private mapping with `MAP_STACK`; checked against `MAP_FAILED`.
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(SysError::last_os_error("mmap(spawn_stack)"));
        }

        // SAFETY: `base` covers `total_len >= guard_size` bytes from `mmap` above.
        if unsafe { libc::mprotect(base, guard_size, libc::PROT_NONE) } != 0 {
            let err = SysError::last_os_error("mprotect(spawn_stack_guard)");
            // SAFETY: Mapping is exclusively owned here and not yet returned.
            unsafe {
                let _ = libc::munmap(base, total_len);
            }
            return Err(err);
        }

        // Best-effort VMA naming for `/proc/self/maps` observability (Linux >= 5.17).
        // SAFETY: Valid anonymous range and static NUL-terminated ASCII name.
        unsafe {
            let _ = libc::prctl(
                PR_SET_VMA,
                PR_SET_VMA_ANON_NAME,
                base as libc::c_ulong,
                total_len as libc::c_ulong,
                c"osh-spawn-stack".as_ptr() as libc::c_ulong,
            );
        }

        // SAFETY: `base + total_len` is one-past-end of the writable stack region and page-aligned.
        let stack_top = unsafe { base.add(total_len) };
        Ok(Self {
            base,
            total_len,
            stack_top,
        })
    }
}

impl Drop for ReusableSpawnStack {
    fn drop(&mut self) {
        // SAFETY: `base`/`total_len` originate from `mmap` in `new`, and `CLONE_VFORK`
        // guarantees no child is still executing on this stack when `drop` runs.
        unsafe {
            let _ = libc::munmap(self.base, self.total_len);
        }
    }
}

/// Outcome of attempting the Linux reusable-stack `clone` fast path.
pub(super) enum CloneSpawnResult {
    Spawned(Pid),
    Failed(SysError),
    Unsupported,
}

#[repr(C)]
struct CloneArgs {
    program: *const libc::c_char,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
    cwd: Option<*const libc::c_char>,
    pgid: Option<libc::c_int>,
    reset_mask: u64,
    actions_ptr: *const PreparedFdAction,
    actions_len: usize,
    restore_sigmask: bool,
    saved_mask: libc::sigset_t,
    err: AtomicI32,
}

/// Stores `errno` into shared `CloneArgs::err` and immediately terminates the child.
///
/// # Safety
/// Must only execute inside a `CLONE_VM | CLONE_VFORK` child while `args` is live in the parent.
unsafe fn record_errno_and_exit(args: &CloneArgs) -> ! {
    // SAFETY: `errno_ptr` returns thread-local `errno`; `_exit` never unwinds or runs drops.
    unsafe {
        let e = *errno_ptr();
        args.err
            .store(if e != 0 { e } else { libc::EIO }, Ordering::Release);
        libc::_exit(127);
    }
}

/// Entry point executed on the child's dedicated `ReusableSpawnStack`.
///
/// Uses only async-signal-safe syscalls, performs zero heap allocations, never drops Rust values,
/// and communicates errors solely through `CloneArgs::err`.
extern "C" fn clone_child_entry(raw: *mut libc::c_void) -> libc::c_int {
    // SAFETY: Parent passes a valid `&mut CloneArgs` kept alive until `execve` or `_exit`
    // because `CLONE_VFORK` blocks the parent until then.
    unsafe {
        let args = &*raw.cast::<CloneArgs>();

        if let Some(pg) = args.pgid
            && libc::setpgid(0, pg) != 0
        {
            if pg != 0 && matches!(*errno_ptr(), libc::EPERM | libc::ESRCH) {
                let _ = libc::setpgid(0, 0);
            } else {
                record_errno_and_exit(args);
            }
        }

        let actions = if args.actions_len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(args.actions_ptr, args.actions_len)
        };
        if !apply_exec_prep(args.reset_mask, args.cwd, actions, false) {
            record_errno_and_exit(args);
        }

        // Restore the parent's original signal mask only AFTER `apply_exec_prep` resets all
        // caught signals to `SIG_DFL`, so the child never executes the parent's handler and
        // starts `execve` with the expected signal mask.
        if args.restore_sigmask {
            let _ = libc::sigprocmask(
                libc::SIG_SETMASK,
                &raw const args.saved_mask,
                ptr::null_mut(),
            );
        }

        libc::execve(args.program, args.argv, args.envp);
        record_errno_and_exit(args);
    }
}

struct CloneExecCtx<'a> {
    stack_top: *mut libc::c_void,
    envp: *const *const libc::c_char,
    cwd: Option<*const libc::c_char>,
    pgid: Option<libc::c_int>,
    actions: &'a [PreparedFdAction],
    child_reset_mask: u64,
    need_sigmask: bool,
}

fn clone_once(
    ctx: &CloneExecCtx<'_>,
    program: *const libc::c_char,
    argv: *const *const libc::c_char,
) -> Result<Pid, (i32, bool)> {
    // SAFETY: Zeroed `sigset_t` is valid; overwritten by `sigprocmask` whenever `ctx.need_sigmask`.
    let mut saved_mask = unsafe { MaybeUninit::<libc::sigset_t>::zeroed().assume_init() };
    if ctx.need_sigmask {
        let mut all = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: Valid `sigset_t` pointers for `sigfillset` and `sigprocmask`.
        unsafe {
            if libc::sigfillset(all.as_mut_ptr()) != 0 {
                return Err((raw_errno(), false));
            }
            let all = all.assume_init();
            if libc::sigprocmask(libc::SIG_SETMASK, &raw const all, &raw mut saved_mask) != 0 {
                return Err((raw_errno(), false));
            }
        }
    }

    let mut args = CloneArgs {
        program,
        argv,
        envp: ctx.envp,
        cwd: ctx.cwd,
        pgid: ctx.pgid,
        reset_mask: ctx.child_reset_mask,
        actions_ptr: ctx.actions.as_ptr(),
        actions_len: ctx.actions.len(),
        restore_sigmask: ctx.need_sigmask,
        saved_mask,
        err: AtomicI32::new(0),
    };

    let flags = libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD;
    // SAFETY: `ctx.stack_top` is page-aligned top of a valid guard-paged writable mapping owned by
    // `UnixWorld`, `clone_child_entry` runs only async-signal-safe syscalls and never returns
    // without calling `execve` or `_exit`, and `CLONE_VFORK` suspends this parent until then so
    // `args` and all borrowed pointers remain valid and unaliased.
    let rc = unsafe {
        libc::clone(
            clone_child_entry,
            ctx.stack_top,
            flags,
            (&raw mut args).cast::<libc::c_void>(),
        )
    };
    if rc < 0 {
        let e = raw_errno();
        if ctx.need_sigmask {
            // SAFETY: Restores the mask captured immediately before `clone`.
            unsafe {
                let _ =
                    libc::sigprocmask(libc::SIG_SETMASK, &raw const saved_mask, ptr::null_mut());
            }
        }
        let unsupported = matches!(e, libc::ENOSYS | libc::EPERM | libc::EINVAL);
        return Err((e, unsupported));
    }

    let exec_err = args.err.load(Ordering::Acquire);
    if exec_err != 0 {
        let mut status: libc::c_int = 0;
        loop {
            // SAFETY: Reaps the failed `CLONE_VFORK` child so no zombie leaks.
            let w = unsafe { libc::waitpid(rc, &raw mut status, 0) };
            if w >= 0 || raw_errno() != libc::EINTR {
                break;
            }
        }
        if ctx.need_sigmask {
            // SAFETY: Restores the mask captured immediately before `clone`.
            unsafe {
                let _ =
                    libc::sigprocmask(libc::SIG_SETMASK, &raw const saved_mask, ptr::null_mut());
            }
        }
        return Err((exec_err, false));
    }

    if ctx.need_sigmask {
        // SAFETY: Restores the mask captured immediately before `clone`.
        unsafe {
            let _ = libc::sigprocmask(libc::SIG_SETMASK, &raw const saved_mask, ptr::null_mut());
        }
    }
    Ok(Pid(rc))
}

/// Attempts to spawn `spec` using Linux `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)` on a
/// reusable guard-paged stack. Returns `CloneSpawnResult::Unsupported` only when stack
/// allocation or `clone` itself is rejected by the kernel/sandbox.
pub(super) fn try_spawn_via_clone(
    spec: &SpawnSpec,
    envp: &[NulFreeBytes],
    scratch: &mut SpawnScratch,
    caught_mask: u64,
) -> CloneSpawnResult {
    fill_cstr_ptrs_mut(&mut scratch.argv_ptrs, &spec.argv, Some(&spec.program));
    fill_cstr_ptrs_mut(&mut scratch.envp_ptrs, envp, None);
    scratch.fill_fd_actions(&spec.fd_actions);

    if scratch.stack.is_none() {
        match ReusableSpawnStack::new() {
            Ok(stack) => scratch.stack = Some(stack),
            Err(_) => return CloneSpawnResult::Unsupported,
        }
    }
    let Some(stack_top) = scratch.stack.as_ref().map(|s| s.stack_top) else {
        return CloneSpawnResult::Unsupported;
    };

    let ctx = CloneExecCtx {
        stack_top,
        envp: scratch.envp_ptrs.as_ptr().cast::<*const libc::c_char>(),
        cwd: spec.cwd.as_ref().map(|p| p.as_c_str().as_ptr()),
        pgid: spec.pgid.map(|p| p.0),
        actions: &scratch.fd_actions,
        child_reset_mask: spec.reset_signals.as_raw() | caught_mask,
        need_sigmask: caught_mask != 0,
    };
    let program: &CStr = spec.program.as_c_str();

    match clone_once(
        &ctx,
        program.as_ptr(),
        scratch.argv_ptrs.as_ptr().cast::<*const libc::c_char>(),
    ) {
        Ok(pid) => CloneSpawnResult::Spawned(pid),
        Err((_, true)) => CloneSpawnResult::Unsupported,
        Err((libc::ENOEXEC, false)) if is_shell_text(program) => {
            let (shell_prog, shell_argv) = script_shell_argv(spec, program, &scratch.argv_ptrs);
            match clone_once(
                &ctx,
                shell_prog.as_ptr(),
                shell_argv.as_ptr().cast::<*const libc::c_char>(),
            ) {
                Ok(pid) => CloneSpawnResult::Spawned(pid),
                Err((_, true)) => CloneSpawnResult::Unsupported,
                Err((e, false)) => CloneSpawnResult::Failed(SysError::new(e, "clone_spawn")),
            }
        }
        Err((err, false)) => CloneSpawnResult::Failed(SysError::new(err, "clone_spawn")),
    }
}
