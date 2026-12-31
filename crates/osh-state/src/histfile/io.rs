//! Stateless `$HISTFILE` disk inspection, incremental reading, formatting, and atomic rewrite.

use std::collections::HashSet;

use osh_core::{Fd, NulFreeBytes};
use osh_sys::{OpenFlags, OsWorld, SysError};

use crate::zsh_tables::{HistoryEntry, HistoryStore};

pub(crate) type FileStamp = (u64, u64, i64, i64);

/// Explicit three-state classification of `$HISTFILE` on disk.
pub(crate) enum DiskHistState {
    Missing,
    Readable {
        bytes: Vec<u8>,
        total: u64,
        stamp: FileStamp,
    },
    Unreadable {
        file_id: Option<(u64, u64)>,
    },
}

pub(crate) fn inspect_disk_hist<W: OsWorld>(world: &mut W, path: &NulFreeBytes) -> DiskHistState {
    let fd = match world.open_fd(path, OpenFlags::READ_ONLY_NONBLOCK, 0) {
        Ok(fd) => fd,
        Err(e) if e.is_not_found() => return DiskHistState::Missing,
        Err(_) => {
            let file_id = world.stat(path).ok().map(|m| (m.dev, m.ino));
            return DiskHistState::Unreadable { file_id };
        }
    };
    let meta = match world.fstat_fd(fd) {
        Ok(m) => m,
        Err(_) => {
            let _ = world.close_fd(fd);
            return DiskHistState::Unreadable { file_id: None };
        }
    };
    let file_id = Some((meta.dev, meta.ino));
    if !meta.is_file {
        let _ = world.close_fd(fd);
        return DiskHistState::Unreadable { file_id };
    }
    let read_res = read_fd_from_offset(world, fd, 0);
    let _ = world.close_fd(fd);
    match read_res {
        Ok((bytes, total)) => DiskHistState::Readable {
            bytes,
            total,
            stamp: (meta.dev, meta.ino, meta.mtime_sec, meta.mtime_nsec),
        },
        Err(_) => DiskHistState::Unreadable { file_id },
    }
}

pub(crate) fn disk_matches_imported<W: OsWorld>(
    world: &W,
    path: &NulFreeBytes,
    imported_stamp: Option<FileStamp>,
    imported_size: u64,
) -> bool {
    match world.stat(path) {
        Ok(m) => {
            m.is_file
                && imported_stamp == Some((m.dev, m.ino, m.mtime_sec, m.mtime_nsec))
                && m.size == imported_size
        }
        Err(e) if e.is_not_found() => imported_stamp.is_none() && imported_size == 0,
        Err(_) => false,
    }
}

pub(crate) fn select_entries_for_save(
    entries: &[HistoryEntry],
    savehist: usize,
    no_dups: bool,
) -> Vec<&HistoryEntry> {
    let mut out: Vec<&HistoryEntry> = if no_dups {
        let mut seen = HashSet::with_capacity(entries.len());
        let mut rev: Vec<_> = entries
            .iter()
            .rev()
            .filter(|e| seen.insert(e.command.as_bytes()))
            .collect();
        rev.reverse();
        rev
    } else {
        entries.iter().collect()
    };
    if out.len() > savehist {
        out.drain(..out.len() - savehist);
    }
    out
}

pub(crate) fn format_entries(entries: &[&HistoryEntry], extended: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len().saturating_mul(32));
    for e in entries {
        HistoryStore::format_entry_for_file(e, extended, &mut out);
    }
    out
}

pub(crate) fn suffix_prefix_overlap(existing: &[HistoryEntry], incoming: &[HistoryEntry]) -> usize {
    (1..=existing.len().min(incoming.len()))
        .rev()
        .find(|&k| {
            existing[existing.len() - k..]
                .iter()
                .zip(&incoming[..k])
                .all(|(a, b)| a.command == b.command)
        })
        .unwrap_or(0)
}

pub(crate) fn read_fd_from_offset<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    offset: u64,
) -> Result<(Vec<u8>, u64), SysError> {
    let (mut out, mut buf, mut total) = (Vec::new(), [0u8; 8192], 0u64);
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => return Ok((out, total)),
            Ok(n) => {
                let end = total.saturating_add(n as u64);
                if end > offset {
                    out.extend_from_slice(&buf[offset.saturating_sub(total) as usize..n]);
                }
                total = end;
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn write_fd_all<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    mut buf: &[u8],
) -> Result<(), SysError> {
    loop {
        if buf.is_empty() {
            return Ok(());
        }
        match world.write_fd(fd, buf) {
            Ok(0) => return Err(SysError::broken_pipe("write")),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn write_file<W: OsWorld>(
    world: &mut W,
    path: &NulFreeBytes,
    flags: OpenFlags,
    buf: &[u8],
) -> Result<(), SysError> {
    let fd: Fd = world.open_fd(path, flags, 0o600)?;
    write_fd_all(world, fd, buf).and(world.close_fd(fd))
}

pub(crate) type FileId = (u64, u64);

pub(crate) fn open_append_regular_checked<W: OsWorld>(
    world: &mut W,
    path: &NulFreeBytes,
) -> Result<(Fd, Option<FileId>), Option<FileId>> {
    if let Ok(meta) = world.stat(path)
        && !meta.is_file
    {
        return Err(Some((meta.dev, meta.ino)));
    }
    let flags = OpenFlags {
        nonblock: true,
        ..OpenFlags::WRITE_APPEND
    };
    let Ok(fd) = world.open_fd(path, flags, 0o600) else {
        return Err(world.stat(path).ok().map(|m| (m.dev, m.ino)));
    };
    let Ok(meta) = world.fstat_fd(fd) else {
        let _ = world.close_fd(fd);
        return Err(None);
    };
    if !meta.is_file {
        let _ = world.close_fd(fd);
        return Err(Some((meta.dev, meta.ino)));
    }
    Ok((fd, Some((meta.dev, meta.ino))))
}

#[cfg(unix)]
fn split_parent_and_leaf(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        None => (b".", path),
        Some(0) => (b"/", &path[1..]),
        Some(slash) => (&path[..slash], &path[slash + 1..]),
    }
}

pub(crate) fn atomic_rewrite<W: OsWorld>(
    world: &mut W,
    path: &NulFreeBytes,
    data: &[u8],
) -> Result<(), SysError> {
    if !world.spawn_validates_program() {
        return write_file(world, path, OpenFlags::WRITE_TRUNC, data);
    }
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::io::ErrorKind;
        use std::os::unix::ffi::OsStrExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        const EXCL_FLAGS: OpenFlags = OpenFlags {
            excl: true,
            ..OpenFlags::WRITE_CREATE
        };
        let (dir_bytes, base_bytes) = split_parent_and_leaf(path.as_bytes());
        let dir_nfb = NulFreeBytes::new(dir_bytes).map_err(|_| SysError::invalid("open"))?;
        let dirfd = world.open_dir_fd(&dir_nfb)?;
        let pid = world.pid().0;
        let mut chosen = None;
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let now = world.realtime_now();
            let leaf = [
                base_bytes,
                format!(".osh.tmp.{pid}.{seq}.{:x}", now.1).as_bytes(),
            ]
            .concat();
            let leaf_nfb = match NulFreeBytes::new(leaf) {
                Ok(n) => n,
                Err(_) => {
                    let _ = world.close_fd(dirfd);
                    return Err(SysError::invalid("open"));
                }
            };
            match world.open_fd_at(dirfd, &leaf_nfb, EXCL_FLAGS, 0o600) {
                Ok(fd) => {
                    chosen = Some((fd, leaf_nfb));
                    break;
                }
                Err(e) if e.to_io_error().kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    let _ = world.close_fd(dirfd);
                    return Err(e);
                }
            }
        }
        let Some((fd, leaf_nfb)) = chosen else {
            let _ = world.close_fd(dirfd);
            return Err(SysError::from_io(ErrorKind::AlreadyExists.into(), "open"));
        };
        let write_res = write_fd_all(world, fd, data).and(world.close_fd(fd));
        if let Err(e) = write_res {
            let _ = world.unlink_at(dirfd, &leaf_nfb);
            let _ = world.close_fd(dirfd);
            return Err(e);
        }
        let sep = if dir_bytes.ends_with(b"/") {
            b"".as_slice()
        } else {
            b"/".as_slice()
        };
        let tmp_path = [dir_bytes, sep, leaf_nfb.as_bytes()].concat();
        let rename_res = std::fs::rename(
            OsStr::from_bytes(&tmp_path),
            OsStr::from_bytes(path.as_bytes()),
        )
        .map_err(|e| SysError::from_io(e, "rename"));
        if rename_res.is_err() {
            let _ = world.unlink_at(dirfd, &leaf_nfb);
        }
        let _ = world.close_fd(dirfd);
        rename_res
    }
    #[cfg(not(unix))]
    write_file(world, path, OpenFlags::WRITE_TRUNC, data)
}
