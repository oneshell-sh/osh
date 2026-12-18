//! Directory-descriptor-anchored `=(...)` tempfile creation and cleanup (`openat`/`unlinkat`).

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use osh_core::{Fd, NulFreeBytes, SmallBytes};
use osh_state::ShellState;
use osh_sys::{OpenFlags, OsWorld};

use crate::error::VmError;
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Owned `=(...)` temporary file anchored to its creation directory descriptor (`O_CLOEXEC`).
///
/// Retaining a shared atomic `dirfd` lets user redirections relocate the anchor FD safely if a
/// command explicitly redirects the same descriptor number (e.g. `10>out`), while ensuring
/// `unlink_at(dirfd, leaf)` removes the exact created inode even across `cd` or dir rename.
#[derive(Debug)]
pub(crate) struct OwnedTempFile {
    pub(crate) dirfd: Arc<AtomicI32>,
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

/// Exclusively creates and populates a `=(...)` tempfile anchored by an `O_CLOEXEC` `dirfd`.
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
    let dirfd = ctx.world.open_dir_fd(&parent_dir).map_err(VmError::Sys)?;
    let pid = ctx.world.pid().0;

    for attempt in 0..MAX_ATTEMPTS {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let suffix = format!("{pid}-{seq}-{:04x}", ctx.vm.next_random());
        let mut leaf_bytes = Vec::with_capacity(file_prefix.len() + suffix.len());
        leaf_bytes.extend_from_slice(file_prefix);
        leaf_bytes.extend_from_slice(suffix.as_bytes());
        let Ok(leaf) = NulFreeBytes::new(leaf_bytes) else {
            let _ = ctx.world.close_fd(dirfd);
            return Err(VmError::Runtime("invalid temp path".to_owned()));
        };
        match ctx.world.open_fd_at(dirfd, &leaf, EXCL_FLAGS, 0o600) {
            Ok(fd) => {
                let write_res = write_all_fd(ctx.world, fd, data);
                let close_res = ctx.world.close_fd(fd);
                if let Err(err) = write_res.and(close_res) {
                    let _ = ctx.world.unlink_at(dirfd, &leaf);
                    let _ = ctx.world.close_fd(dirfd);
                    return Err(VmError::Sys(err));
                }
                ctx.vm.record_temp_file(
                    ctx.state,
                    OwnedTempFile {
                        dirfd: Arc::new(AtomicI32::new(dirfd.as_raw())),
                        leaf,
                    },
                );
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
                let _ = ctx.world.close_fd(dirfd);
                return Err(VmError::Sys(err));
            }
        }
    }
    let _ = ctx.world.close_fd(dirfd);
    Err(VmError::Runtime(
        "failed to create unique temp file".to_owned(),
    ))
}

/// Relocates any live internal `=(...)` directory anchor occupying `target` to a fresh high
/// `O_CLOEXEC` descriptor before a user redirection overwrites, duplicates, or closes `target`.
pub(crate) fn relocate_live_temp_dirfd<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    target: Fd,
) -> Result<(), VmError> {
    let target_raw = target.as_raw();
    let Some(handle) = state
        .live_temp_dirfds
        .iter()
        .find(|h| h.load(Ordering::Relaxed) == target_raw)
        .cloned()
    else {
        return Ok(());
    };
    let preferred = Fd::new(target_raw.saturating_add(1).max(10))
        .unwrap_or_else(|_| Fd::new(10).expect("10 is non-negative"));
    let fallback = Fd::new(10).expect("10 is non-negative");
    let new_fd = world
        .dup_high_cloexec(target, preferred)
        .or_else(|_| world.dup_high_cloexec(target, fallback))?;
    handle.store(new_fd.as_raw(), Ordering::Relaxed);
    let _ = world.close_fd(target);
    Ok(())
}

/// Closes every inherited `=(...)` directory descriptor tracked on `state` in a forked child
/// without unlinking parent-owned tempfiles.
pub fn discard_live_temp_dirfds<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    for handle in state.live_temp_dirfds.drain(..) {
        if let Ok(fd) = Fd::new(handle.swap(-1, Ordering::Relaxed)) {
            let _ = world.close_fd(fd);
        }
    }
}

impl crate::vm::ShellVm {
    /// Unlinks each tracked `=(...)` tempfile through its anchored `dirfd`, removes its
    /// descriptor handle from `state.live_temp_dirfds`, and closes `dirfd`.
    pub(crate) fn cleanup_temp_files<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        temps: Vec<OwnedTempFile>,
    ) {
        for entry in temps {
            if let Some(pos) = state
                .live_temp_dirfds
                .iter()
                .rposition(|h| Arc::ptr_eq(h, &entry.dirfd))
            {
                state.live_temp_dirfds.swap_remove(pos);
            }
            if let Ok(fd) = Fd::new(entry.dirfd.swap(-1, Ordering::Relaxed)) {
                let _ = world.unlink_at(fd, &entry.leaf);
                let _ = world.close_fd(fd);
            }
        }
    }

    /// Closes every inherited `=(...)` directory descriptor in a forked child without unlinking
    /// the parent's tempfiles (covering scope-owned, `CallFrame`-owned, and enclosing `eval`/`source` descriptors).
    pub(crate) fn discard_inherited_temp_files<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
    ) {
        self.temp_file_scopes.clear();
        discard_live_temp_dirfds(state, world);
    }
}
