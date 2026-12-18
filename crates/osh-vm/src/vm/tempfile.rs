//! Directory-descriptor-anchored `=(...)` tempfile creation and cleanup (`openat`/`unlinkat`).

use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{NulFreeBytes, SmallBytes};
use osh_state::{PrivateFdHandle, PrivateFdKind, ShellState};
use osh_sys::{OpenFlags, OsWorld};

use crate::error::VmError;
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::fd_ops::{ForkChildPolicy, promote_private_fd};

/// Owned `=(...)` temporary file anchored to its creation directory descriptor (`O_CLOEXEC`).
///
/// Retaining a generational [`PrivateFdHandle`] lets user redirections relocate the anchor FD
/// safely while ensuring `unlink_at(dirfd, leaf)` removes the exact created entry even across
/// `cd` or directory rename.
#[derive(Debug)]
pub(crate) struct OwnedTempFile {
    pub(crate) dirfd: PrivateFdHandle,
    pub(crate) leaf: NulFreeBytes,
}

/// Splits a `TMPPREFIX` byte slice into `(parent_dir, file_prefix)`.
pub(crate) fn split_tmpprefix(pfx: &[u8]) -> (&[u8], &[u8]) {
    match pfx.iter().rposition(|&b| b == b'/') {
        None => (b".", pfx),
        Some(0) => (b"/", &pfx[1..]),
        Some(slash) => (&pfx[..slash], &pfx[slash + 1..]),
    }
}

/// Exclusively creates and populates a `=(...)` tempfile anchored by an unreserved `O_CLOEXEC`
/// `dirfd` registered in `state.private_fds`.
///
/// Both `write_all_fd` and `close_fd` errors are checked before registering the tempfile; on
/// either failure the file is immediately unlinked via `unlink_at`, `dirfd` is closed, and
/// nothing is registered in `temp_file_scopes`.
pub(crate) fn create_proc_subst_tempfile<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    data: &[u8],
) -> Result<SmallBytes, VmError> {
    static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
    const MAX_ATTEMPTS: usize = 64;
    const EXCL_FLAGS: OpenFlags = OpenFlags {
        excl: true,
        ..OpenFlags::WRITE_CREATE
    };

    let prefix = ctx
        .state
        .interner
        .lookup(b"TMPPREFIX")
        .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '))
        .filter(|s| !s.is_empty());
    let pfx = prefix
        .as_ref()
        .map_or(b"/tmp/zsh".as_slice(), SmallBytes::as_bytes);
    let (parent_dir_bytes, file_prefix) = split_tmpprefix(pfx);
    if file_prefix.contains(&0) {
        return Err(VmError::Runtime("invalid temp path".to_owned()));
    }
    let parent_dir = NulFreeBytes::new(parent_dir_bytes)
        .map_err(|_| VmError::Runtime("invalid temp path".to_owned()))?;
    let raw_dirfd = ctx.world.open_dir_fd(&parent_dir).map_err(VmError::Sys)?;
    let dirfd_handle = promote_private_fd(
        ctx.state,
        ctx.world,
        raw_dirfd,
        PrivateFdKind::TempDirAnchor,
    )?;
    let Some(dirfd) = dirfd_handle.current() else {
        return Err(VmError::Runtime("invalid temp dir anchor".to_owned()));
    };
    let pid = ctx.world.pid().0;

    for attempt in 0..MAX_ATTEMPTS {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let suffix = format!("{pid}-{seq}-{:04x}", ctx.vm.next_random());
        let mut leaf_bytes = Vec::with_capacity(file_prefix.len() + suffix.len());
        leaf_bytes.extend_from_slice(file_prefix);
        leaf_bytes.extend_from_slice(suffix.as_bytes());
        let Ok(leaf) = NulFreeBytes::new(leaf_bytes) else {
            crate::vm::fd_ops::close_private_handle(ctx.state, ctx.world, &dirfd_handle);
            return Err(VmError::Runtime("invalid temp path".to_owned()));
        };
        match ctx.world.open_fd_at(dirfd, &leaf, EXCL_FLAGS, 0o600) {
            Ok(fd) => {
                let write_res = write_all_fd(ctx.world, fd, data);
                let close_res = ctx.world.close_fd(fd);
                if let Err(err) = write_res.and(close_res) {
                    let _ = ctx.world.unlink_at(dirfd, &leaf);
                    crate::vm::fd_ops::close_private_handle(ctx.state, ctx.world, &dirfd_handle);
                    return Err(VmError::Sys(err));
                }
                ctx.vm.record_temp_file(OwnedTempFile {
                    dirfd: dirfd_handle,
                    leaf,
                });
                let mut full_path = Vec::with_capacity(pfx.len() + suffix.len());
                full_path.extend_from_slice(pfx);
                full_path.extend_from_slice(suffix.as_bytes());
                return Ok(SmallBytes::from(full_path));
            }
            Err(err)
                if err.to_io_error().kind() == std::io::ErrorKind::AlreadyExists
                    && attempt + 1 < MAX_ATTEMPTS =>
            {
                continue;
            }
            Err(err) => {
                crate::vm::fd_ops::close_private_handle(ctx.state, ctx.world, &dirfd_handle);
                return Err(VmError::Sys(err));
            }
        }
    }
    crate::vm::fd_ops::close_private_handle(ctx.state, ctx.world, &dirfd_handle);
    Err(VmError::Runtime(
        "failed to create unique temp file".to_owned(),
    ))
}

impl crate::vm::ShellVm {
    /// Unlinks each tracked `=(...)` tempfile through its anchored `dirfd`, unregisters its
    /// handle from `state.private_fds`, and closes `dirfd`.
    pub(crate) fn cleanup_temp_files<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        temps: Vec<OwnedTempFile>,
    ) {
        for entry in temps {
            state.private_fds.unregister(&entry.dirfd);
            if let Some(fd) = entry.dirfd.take() {
                let _ = world.unlink_at(fd, &entry.leaf);
                let _ = world.close_fd(fd);
            }
        }
    }

    /// Closes inherited parent-private descriptors in a forked child without unlinking
    /// parent-owned tempfiles.
    pub(crate) fn discard_inherited_temp_files<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
    ) {
        self.prepare_forked_child(state, world, ForkChildPolicy::SUBSHELL);
    }
}
