//! Stateless `$HISTFILE` disk inspection, incremental reading, formatting, and atomic rewrite.

use std::collections::HashSet;

use osh_core::{Fd, NulFreeBytes};
use osh_sys::{OpenFlags, OsWorld, SysError};

use crate::zsh_ext::{HistoryEntry, HistoryStore};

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

pub(crate) fn write_file<W: OsWorld>(
    world: &mut W,
    path: &NulFreeBytes,
    flags: OpenFlags,
    mut buf: &[u8],
) -> Result<(), SysError> {
    let fd: Fd = world.open_fd(path, flags, 0o600)?;
    let res = loop {
        if buf.is_empty() {
            break Ok(());
        }
        match world.write_fd(fd, buf) {
            Ok(0) => break Err(SysError::broken_pipe("write")),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => break Err(e),
        }
    };
    res.and(world.close_fd(fd))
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
        use std::os::unix::ffi::OsStrExt;
        let sfx = format!(".osh.tmp.{}", world.pid().0);
        let tmp = NulFreeBytes::new([path.as_bytes(), sfx.as_bytes()].concat())
            .map_err(|_| SysError::invalid("open"))?;
        let tmp_os = OsStr::from_bytes(tmp.as_bytes());
        write_file(world, &tmp, OpenFlags::WRITE_TRUNC, data)
            .and_then(|()| {
                std::fs::rename(tmp_os, OsStr::from_bytes(path.as_bytes()))
                    .map_err(|e| SysError::from_io(e, "rename"))
            })
            .inspect_err(|_| {
                let _ = std::fs::remove_file(tmp_os);
            })
    }
    #[cfg(not(unix))]
    write_file(world, path, OpenFlags::WRITE_TRUNC, data)
}
