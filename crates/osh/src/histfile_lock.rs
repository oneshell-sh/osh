//! Sibling-lockfile advisory `flock(2)` guard for `$HISTFILE` cross-session synchronization.

use osh_core::Fd;
use osh_core::NulFreeBytes;
use osh_sys::{OpenFlags, OsWorld, SysError};

pub(crate) struct HistFileLock<'w, W: OsWorld> {
    world: &'w mut W,
    fd: Option<Fd>,
}

impl<'w, W: OsWorld> HistFileLock<'w, W> {
    pub(crate) fn acquire(world: &'w mut W, hist_path: &NulFreeBytes) -> Result<Self, SysError> {
        Ok(Self {
            fd: Some(open_hist_lock(world, hist_path, true)?),
            world,
        })
    }

    pub(crate) fn from_fd(world: &'w mut W, fd: Fd) -> Self {
        Self {
            world,
            fd: Some(fd),
        }
    }

    #[inline]
    pub(crate) fn world(&self) -> &W {
        self.world
    }

    #[inline]
    pub(crate) fn world_mut(&mut self) -> &mut W {
        self.world
    }
}

impl<W: OsWorld> Drop for HistFileLock<'_, W> {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            let _ = self.world.close_fd(fd);
        }
    }
}

pub(crate) fn open_hist_lock<W: OsWorld>(
    world: &mut W,
    hist_path: &NulFreeBytes,
    exclusive: bool,
) -> Result<Fd, SysError> {
    let mut lock_bytes = Vec::with_capacity(hist_path.len() + 9);
    lock_bytes.extend_from_slice(hist_path.as_bytes());
    lock_bytes.extend_from_slice(b".osh.lock");
    let lock_path = NulFreeBytes::new(lock_bytes).map_err(|_| {
        SysError::from_io(
            std::io::Error::from(std::io::ErrorKind::InvalidInput),
            "open",
        )
    })?;
    let flags = OpenFlags::WRITE_CREATE;
    // Dedicated sibling lockfile is intentionally never unlinked so concurrent sessions
    // serialize on the exact same inode across atomic `$HISTFILE` renames.
    let fd = world.open_fd(&lock_path, flags, 0o600)?;
    if let Err(err) = world.flock_fd(fd, exclusive) {
        let _ = world.close_fd(fd);
        return Err(err);
    }
    Ok(fd)
}
