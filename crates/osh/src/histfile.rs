//! Automatic `$HISTFILE` loading, incremental append, cross-session sharing,
//! and atomic exit persistence for interactive `osh` sessions.

use std::collections::HashSet;

use osh_core::{Fd, NulFreeBytes, SmallBytes};
use osh_state::{HistoryEntry, HistoryStore, ShellState, Value};
use osh_sys::{OpenFlags, OsWorld, SysError};

type FileStamp = (u64, u64, i64, i64);

/// Tracks `$HISTFILE` synchronization state across one interactive `osh` session.
#[derive(Clone, Debug, Default)]
pub(crate) struct HistFileTracker {
    last_saved_id: u64,
    last_file_size: u64,
    last_file_stamp: Option<FileStamp>,
    tracked_path: Option<SmallBytes>,
    file_entry_count: usize,
}

impl HistFileTracker {
    /// Applies `$HISTSIZE` and loads existing `$HISTFILE` entries once at startup.
    pub(crate) fn on_startup<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        sync_histsize(state);
        let Some(path) = self.resolve_path(state) else {
            return;
        };
        if let Ok(m) = world.stat(&path)
            && m.is_file
            && let Ok((bytes, total)) = read_from_offset(world, &path, 0)
        {
            self.file_entry_count = state.history.load_from_bytes(&bytes);
            self.last_saved_id = state.history.last_id();
            self.last_file_size = total;
            self.last_file_stamp = Some((m.dev, m.ino, m.mtime_sec, m.mtime_nsec));
        }
    }

    /// Imports foreign entries appended to `$HISTFILE` before prompting under `SHARE_HISTORY`.
    pub(crate) fn on_pre_prompt<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        sync_histsize(state);
        if !opt(state, "sharehistory") {
            return;
        }
        let Some(path) = self.resolve_path(state) else {
            return;
        };
        if let Ok(fd) = open_hist_lock(world, &path, false) {
            let mut lock = HistFileLock::from_fd(world, fd);
            self.sync_locked(state, lock.world_mut(), &path, None);
        } else {
            self.sync_locked(state, world, &path, None);
        }
    }

    /// Appends newly recorded commands under `INC_APPEND_HISTORY*` or `SHARE_HISTORY`.
    pub(crate) fn on_post_command<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        sync_histsize(state);
        if state.history.last_id() <= self.last_saved_id {
            return;
        }
        let share = opt(state, "sharehistory");
        let inc = share || opt(state, "incappendhistory") || opt(state, "incappendhistorytime");
        if !inc || lookup_usize(state, b"SAVEHIST").is_none_or(|n| n == 0) {
            return;
        }
        let Some(path) = self.resolve_path(state) else {
            return;
        };
        let unsaved = unsaved_since(&state.history, self.last_saved_id);
        if unsaved.is_empty() {
            return;
        }
        let payload = format_entries(&unsaved, opt(state, "extendedhistory"));
        let unsaved_count = unsaved.len();
        let prev_saved_id = self.last_saved_id;

        let Ok(mut lock) = HistFileLock::acquire(world, &path) else {
            return;
        };
        if share {
            self.sync_locked(state, lock.world_mut(), &path, Some(prev_saved_id));
        }
        if write_file(lock.world_mut(), &path, OpenFlags::WRITE_APPEND, &payload).is_err() {
            return;
        }
        self.last_saved_id = state.history.last_id();
        self.file_entry_count += unsaved_count;
        if let Ok(a) = lock.world().stat(&path) {
            self.last_file_size = a.size;
            self.last_file_stamp = Some((a.dev, a.ino, a.mtime_sec, a.mtime_nsec));
        }
    }

    /// Persists remaining entries on exit, enforcing `$SAVEHIST` and `HIST_SAVE_NO_DUPS`.
    pub(crate) fn on_exit<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        sync_histsize(state);
        let Some(savehist) = lookup_usize(state, b"SAVEHIST").filter(|&n| n > 0) else {
            return;
        };
        let Some(path) = self.resolve_path(state) else {
            return;
        };
        let ext = opt(state, "extendedhistory");
        let no_dups = opt(state, "histsavenodups");
        let append_mode = state.get_zsh_option("appendhistory").unwrap_or(true)
            || opt(state, "incappendhistory")
            || opt(state, "incappendhistorytime")
            || opt(state, "sharehistory");
        let Ok(mut lock) = HistFileLock::acquire(world, &path) else {
            return;
        };
        let unsaved = unsaved_since(&state.history, self.last_saved_id);
        let mut merged = HistoryStore::new();
        let mut disk_n = 0usize;
        let mut file_exists = false;
        if append_mode {
            let unchanged = match lock.world().stat(&path) {
                Ok(m) => {
                    if !m.is_file {
                        return;
                    }
                    file_exists = true;
                    self.last_file_stamp == Some((m.dev, m.ino, m.mtime_sec, m.mtime_nsec))
                        && m.size == self.last_file_size
                }
                Err(e) if e.is_not_found() => {
                    self.last_file_stamp.is_none() && self.file_entry_count == 0
                }
                Err(_) => return,
            };
            let append_total =
                if !no_dups && unchanged && self.file_entry_count + unsaved.len() <= savehist {
                    Some(self.file_entry_count + unsaved.len())
                } else {
                    match read_from_offset(lock.world_mut(), &path, 0) {
                        Ok((b, _)) => {
                            file_exists = true;
                            if !b.is_empty() {
                                disk_n = merged.load_from_bytes(&b);
                            }
                        }
                        Err(e) if e.is_not_found() => {}
                        Err(_) => return,
                    }
                    (!no_dups && disk_n > 0 && disk_n + unsaved.len() <= savehist)
                        .then_some(disk_n + unsaved.len())
                };
            if let Some(total) = append_total {
                let data = format_entries(&unsaved, ext);
                if !data.is_empty()
                    && write_file(lock.world_mut(), &path, OpenFlags::WRITE_APPEND, &data).is_ok()
                {
                    self.finish_sync(state, lock.world(), &path, total);
                }
                return;
            }
        }

        let source: &[HistoryEntry] = if !append_mode || (disk_n == 0 && self.last_saved_id > 0) {
            state.history.entries()
        } else {
            unsaved.iter().for_each(|e| {
                merged.push(e.timestamp, e.command.clone());
            });
            merged.entries()
        };
        let selected = select_entries_for_save(source, savehist, no_dups);
        let unchanged_disk = append_mode
            && disk_n > 0
            && unsaved.is_empty()
            && selected.len() == disk_n
            && source.len() == disk_n;
        let skip = unchanged_disk
            || (selected.is_empty()
                && disk_n == 0
                && !file_exists
                && lock.world().stat(&path).is_err());
        if !skip && atomic_rewrite(lock.world_mut(), &path, &format_entries(&selected, ext)).is_ok()
        {
            self.finish_sync(state, lock.world(), &path, selected.len());
        }
    }

    fn sync_locked<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        path: &NulFreeBytes,
        saved_id_cutoff: Option<u64>,
    ) {
        let Ok(m) = world.stat(path) else {
            return;
        };
        let cur = (m.dev, m.ino, m.mtime_sec, m.mtime_nsec);
        if !m.is_file || (self.last_file_stamp == Some(cur) && m.size == self.last_file_size) {
            return;
        }
        let same_ino = self
            .last_file_stamp
            .is_some_and(|(d, i, _, _)| d == m.dev && i == m.ino);
        if same_ino
            && m.size > self.last_file_size
            && let Ok((tail, total)) = read_from_offset(world, path, self.last_file_size)
            && total >= self.last_file_size
        {
            if !tail.is_empty() {
                self.file_entry_count += state.history.load_from_bytes(&tail);
                if saved_id_cutoff.is_none() {
                    self.last_saved_id = state.history.last_id();
                }
            }
            self.last_file_size = total;
            self.last_file_stamp = Some(cur);
            return;
        }
        let Ok((bytes, total)) = read_from_offset(world, path, 0) else {
            return;
        };
        let mut incoming = HistoryStore::new();
        let loaded = incoming.load_from_bytes(&bytes);
        let existing = state.history.entries();
        let compare_len = match saved_id_cutoff {
            Some(cutoff) => existing.partition_point(|e| e.id <= cutoff),
            None => existing.len(),
        };
        let skip = suffix_prefix_overlap(&existing[..compare_len], incoming.entries());
        for entry in &incoming.entries()[skip..] {
            state.history.push(entry.timestamp, entry.command.clone());
        }
        if saved_id_cutoff.is_none() {
            self.last_saved_id = state.history.last_id();
        }
        self.last_file_size = total;
        self.last_file_stamp = Some(cur);
        self.file_entry_count = loaded;
    }

    fn resolve_path(&mut self, state: &ShellState) -> Option<NulFreeBytes> {
        let sym = state.interner.lookup(b"HISTFILE")?;
        let val = state
            .scopes
            .get(sym, state.policy.scope_mode)?
            .value
            .as_ref()?;
        let sb = val.to_scalar_bytes(b' ');
        let nfb = (!sb.is_empty()).then(|| NulFreeBytes::new(sb.as_bytes()).ok())??;
        if self.tracked_path.as_ref() != Some(&sb) {
            self.tracked_path = Some(sb);
            self.last_file_size = 0;
            self.last_file_stamp = None;
            self.file_entry_count = 0;
        }
        Some(nfb)
    }

    fn finish_sync<W: OsWorld>(
        &mut self,
        state: &ShellState,
        world: &W,
        path: &NulFreeBytes,
        n: usize,
    ) {
        self.last_saved_id = state.history.last_id();
        self.file_entry_count = n;
        if let Ok(m) = world.stat(path) {
            self.last_file_size = m.size;
            self.last_file_stamp = Some((m.dev, m.ino, m.mtime_sec, m.mtime_nsec));
        }
    }
}

struct HistFileLock<'w, W: OsWorld> {
    world: &'w mut W,
    fd: Option<Fd>,
}

impl<'w, W: OsWorld> HistFileLock<'w, W> {
    fn acquire(world: &'w mut W, hist_path: &NulFreeBytes) -> Result<Self, SysError> {
        let fd = open_hist_lock(world, hist_path, true)?;
        Ok(Self {
            world,
            fd: Some(fd),
        })
    }

    fn from_fd(world: &'w mut W, fd: Fd) -> Self {
        Self {
            world,
            fd: Some(fd),
        }
    }

    #[inline]
    fn world(&self) -> &W {
        self.world
    }

    #[inline]
    fn world_mut(&mut self) -> &mut W {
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

fn open_hist_lock<W: OsWorld>(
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
    let flags = OpenFlags {
        read: false,
        write: true,
        create: true,
        trunc: false,
        append: false,
        excl: false,
        cloexec: true,
    };
    // Dedicated sibling lockfile is intentionally never unlinked so concurrent sessions
    // serialize on the exact same inode across atomic `$HISTFILE` renames.
    let fd = world.open_fd(&lock_path, flags, 0o600)?;
    if let Err(err) = world.flock_fd(fd, exclusive) {
        let _ = world.close_fd(fd);
        return Err(err);
    }
    Ok(fd)
}

fn opt(state: &ShellState, name: &str) -> bool {
    state.get_zsh_option(name).unwrap_or(false)
}

fn unsaved_since(h: &HistoryStore, id: u64) -> Vec<&HistoryEntry> {
    h.entries().iter().filter(|e| e.id > id).collect()
}

fn lookup_usize(state: &ShellState, name: &[u8]) -> Option<usize> {
    let sym = state.interner.lookup(name)?;
    match state
        .scopes
        .get(sym, state.policy.scope_mode)?
        .value
        .as_ref()?
    {
        Value::Integer(n) => usize::try_from(*n).ok(),
        v => std::str::from_utf8(v.to_scalar_bytes(b' ').as_bytes())
            .ok()?
            .trim()
            .parse()
            .ok(),
    }
}

fn sync_histsize(state: &mut ShellState) {
    if let Some(n) = lookup_usize(state, b"HISTSIZE")
        && n > 0
    {
        state.history.set_max_entries(n);
    }
}

fn select_entries_for_save(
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

fn format_entries(entries: &[&HistoryEntry], extended: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len().saturating_mul(32));
    for e in entries {
        if extended {
            out.extend_from_slice(format!(": {}:0;", e.timestamp.max(0)).as_bytes());
        }
        for &b in e.command.as_bytes() {
            if b == b'\n' {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.push(b'\n');
    }
    out
}

fn suffix_prefix_overlap(existing: &[HistoryEntry], incoming: &[HistoryEntry]) -> usize {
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

fn read_from_offset<W: OsWorld>(
    world: &mut W,
    path: &NulFreeBytes,
    offset: u64,
) -> Result<(Vec<u8>, u64), SysError> {
    let fd = world.open_fd(path, OpenFlags::READ_ONLY, 0)?;
    let (mut out, mut buf, mut total) = (Vec::new(), [0u8; 8192], 0u64);
    let res = loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                let end = total.saturating_add(n as u64);
                if end > offset {
                    out.extend_from_slice(&buf[offset.saturating_sub(total) as usize..n]);
                }
                total = end;
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => break Err(e),
        }
    };
    let _ = world.close_fd(fd);
    res.map(|()| (out, total))
}

fn write_file<W: OsWorld>(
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
            Ok(0) => break Err(SysError::new(32, "write")),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => break Err(e),
        }
    };
    res.and(world.close_fd(fd))
}

fn atomic_rewrite<W: OsWorld>(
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
            .map_err(|_| SysError::new(22, "open"))?;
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
