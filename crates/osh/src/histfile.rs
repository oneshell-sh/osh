//! Automatic `$HISTFILE` loading, incremental append, cross-session sharing,
//! and atomic exit persistence for interactive `osh` sessions.

use std::collections::HashSet;

use osh_core::{Fd, NulFreeBytes, SmallBytes};
use osh_state::{HistoryEntry, HistoryStore, ShellState, Value};
use osh_sys::{OpenFlags, OsWorld, SysError};

type FileStamp = (u64, u64, i64, i64);

/// Explicit three-state classification of `$HISTFILE` on disk.
enum DiskHistState {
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

/// Tracks `$HISTFILE` synchronization state across one interactive `osh` session.
#[derive(Clone, Debug, Default)]
pub(crate) struct HistFileTracker {
    /// Highest history entry ID guaranteed to be persisted on disk (or imported from disk).
    last_persisted_id: u64,
    /// Highest history entry ID imported from disk.
    last_imported_id: u64,
    /// Entry IDs `> last_persisted_id` imported from disk while earlier local entries were
    /// still unsaved, preventing failed writes from re-emitting foreign entries.
    imported_ids: HashSet<u64>,
    /// File byte offset and metadata stamp last completely imported from disk.
    imported_file_size: u64,
    imported_file_stamp: Option<FileStamp>,
    /// Local commands appended after a failed pre-append sync so the next successful sync
    /// skips echoing them back into memory.
    unsynced_local_cmds: Vec<SmallBytes>,
    tracked_path: Option<SmallBytes>,
    file_entry_count: usize,
    startup_read_failed: bool,
    startup_failed_inode: Option<(u64, u64)>,
    started: bool,
    /// Filesystem identities `(dev, ino)` whose history read failed in this session and have
    /// not yet been read cleanly; persists across `$HISTFILE` reassignments so `fc -W` (via
    /// any path alias, symlink, or hardlink) and `NO_APPEND_HISTORY` exit never truncate them.
    protected_unreadable_inodes: HashSet<(u64, u64)>,
    /// Raw-path fallback used ONLY when `stat(2)`/`fstat(2)` also failed to yield `(dev, ino)`.
    protected_unreadable_paths: HashSet<SmallBytes>,
}

impl HistFileTracker {
    /// Lazily runs [`Self::on_startup`] once, deferring `$HISTFILE` I/O until after prompt #1.
    pub(crate) fn ensure_started<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        if !self.started {
            self.on_startup(state, world);
        }
    }

    /// Ensures deferred `$HISTFILE` startup loading has completed for the active execution scope.
    ///
    /// Inside logical subshells (`MockWorld`, where `SessionHost` is shared with the parent),
    /// loads into a cloned tracker so the parent session still performs its own startup load,
    /// while preserving any discovered unreadable file identities.
    pub(crate) fn ensure_started_for_scope<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
    ) {
        if state.subshell_depth > 0 && !world.spawn_validates_program() {
            if !self.started && state.history.last_id() == 0 {
                let mut sub_tracker = self.clone();
                sub_tracker.on_startup(state, world);
                self.protected_unreadable_inodes
                    .extend(sub_tracker.protected_unreadable_inodes);
                self.protected_unreadable_paths
                    .extend(sub_tracker.protected_unreadable_paths);
            }
            return;
        }
        if !self.started || (self.startup_read_failed && state.history.last_id() == 0) {
            self.on_startup(state, world);
        }
    }

    pub(crate) fn record_unreadable(&mut self, file_id: Option<(u64, u64)>, path: &[u8]) {
        if let Some(id) = file_id {
            self.protected_unreadable_inodes.insert(id);
        } else {
            self.protected_unreadable_paths
                .insert(SmallBytes::from_slice(path));
        }
    }

    pub(crate) fn clear_unreadable(&mut self, file_id: Option<(u64, u64)>, path: &[u8]) {
        if let Some(id) = file_id {
            self.protected_unreadable_inodes.remove(&id);
            if self.startup_read_failed && self.startup_failed_inode == Some(id) {
                self.startup_read_failed = false;
                self.startup_failed_inode = None;
            }
        }
        self.protected_unreadable_paths.remove(path);
        if self.startup_read_failed
            && self.startup_failed_inode.is_none()
            && self.tracked_path.as_ref().map(SmallBytes::as_bytes) == Some(path)
        {
            self.startup_read_failed = false;
        }
    }

    #[must_use]
    pub(crate) fn is_write_protected(&self, file_id: Option<(u64, u64)>, path: &[u8]) -> bool {
        file_id.is_some_and(|id| self.protected_unreadable_inodes.contains(&id))
            || self.protected_unreadable_paths.contains(path)
    }

    /// Applies `$HISTSIZE` and loads existing `$HISTFILE` entries once at startup.
    pub(crate) fn on_startup<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        self.started = true;
        sync_histsize(state);
        let Some(path) = self.resolve_path(state) else {
            return;
        };
        match inspect_disk_hist(world, &path) {
            DiskHistState::Readable {
                bytes,
                total,
                stamp,
            } => {
                self.startup_read_failed = false;
                self.startup_failed_inode = None;
                self.clear_unreadable(Some((stamp.0, stamp.1)), path.as_bytes());
                self.file_entry_count = state.history.load_from_bytes(&bytes);
                let last = state.history.last_id();
                self.last_persisted_id = last;
                self.last_imported_id = last;
                self.imported_ids.clear();
                self.imported_file_size = total;
                self.imported_file_stamp = Some(stamp);
            }
            DiskHistState::Missing => {
                self.startup_read_failed = false;
                self.startup_failed_inode = None;
            }
            DiskHistState::Unreadable { file_id } => {
                self.startup_read_failed = true;
                self.startup_failed_inode = file_id;
                self.record_unreadable(file_id, path.as_bytes());
            }
        }
    }

    /// Imports foreign entries appended to `$HISTFILE` before prompting under `SHARE_HISTORY`.
    pub(crate) fn on_pre_prompt<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        if !self.started {
            return;
        }
        sync_histsize(state);
        if !opt(state, "sharehistory") {
            return;
        }
        let Some(path) = self.resolve_path(state) else {
            return;
        };
        let cutoff =
            (state.history.last_id() > self.last_persisted_id).then_some(self.last_persisted_id);
        if let Ok(fd) = open_hist_lock(world, &path, false) {
            let mut lock = HistFileLock::from_fd(world, fd);
            let _ = self.sync_locked(state, lock.world_mut(), &path, cutoff);
        } else {
            let _ = self.sync_locked(state, world, &path, cutoff);
        }
    }

    /// Appends newly recorded commands under `INC_APPEND_HISTORY*` or `SHARE_HISTORY`.
    pub(crate) fn on_post_command<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        self.ensure_started(state, world);
        sync_histsize(state);
        if state.history.last_id() <= self.last_persisted_id {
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
        let unsaved = self.unsaved_entries(&state.history);
        if unsaved.is_empty() {
            self.last_persisted_id = state.history.last_id();
            self.imported_ids.clear();
            return;
        }
        let payload = format_entries(&unsaved, opt(state, "extendedhistory"));
        let unsaved_cmds: Vec<SmallBytes> = unsaved.iter().map(|e| e.command.clone()).collect();
        let unsaved_count = unsaved.len();
        let prev_persisted_id = self.last_persisted_id;

        let Ok(mut lock) = HistFileLock::acquire(world, &path) else {
            return;
        };
        let sync_ok = if share {
            self.sync_locked(state, lock.world_mut(), &path, Some(prev_persisted_id))
        } else {
            disk_matches_imported(
                lock.world(),
                &path,
                self.imported_file_stamp,
                self.imported_file_size,
            )
        };
        if write_file(lock.world_mut(), &path, OpenFlags::WRITE_APPEND, &payload).is_err() {
            return;
        }
        self.last_persisted_id = state.history.last_id();
        self.imported_ids.clear();
        self.file_entry_count += unsaved_count;
        if sync_ok {
            if let Ok(a) = lock.world().stat(&path) {
                self.imported_file_size = a.size;
                self.imported_file_stamp = Some((a.dev, a.ino, a.mtime_sec, a.mtime_nsec));
            }
        } else {
            self.unsynced_local_cmds.extend(unsaved_cmds);
        }
    }

    /// Persists remaining entries on exit, enforcing `$SAVEHIST` and `HIST_SAVE_NO_DUPS`.
    pub(crate) fn on_exit<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        if !self.started && state.history.last_id() == 0 {
            return;
        }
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
        let (file_exists, disk_bytes, disk_size, disk_stamp) =
            match inspect_disk_hist(lock.world_mut(), &path) {
                DiskHistState::Unreadable { file_id } => {
                    self.record_unreadable(file_id, path.as_bytes());
                    return;
                }
                DiskHistState::Missing => (false, None, 0, None),
                DiskHistState::Readable {
                    bytes,
                    total,
                    stamp,
                } => (true, Some(bytes), total, Some(stamp)),
            };
        if !append_mode
            && file_exists
            && (self.startup_read_failed
                || self.is_write_protected(disk_stamp.map(|s| (s.0, s.1)), path.as_bytes()))
        {
            return;
        }
        let unsaved = self.unsaved_entries(&state.history);
        let mut merged = HistoryStore::new();
        let mut disk_n = 0usize;
        if append_mode {
            let unchanged = if file_exists {
                self.imported_file_stamp == disk_stamp && disk_size == self.imported_file_size
            } else {
                self.imported_file_stamp.is_none() && self.file_entry_count == 0
            };
            let append_total =
                if !no_dups && unchanged && self.file_entry_count + unsaved.len() <= savehist {
                    Some(self.file_entry_count + unsaved.len())
                } else {
                    if let Some(ref b) = disk_bytes
                        && !b.is_empty()
                    {
                        disk_n = merged.load_from_bytes(b);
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

        let source: &[HistoryEntry] = if !append_mode
            || (disk_n == 0 && self.last_persisted_id.max(self.last_imported_id) > 0)
        {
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
        let skip = unchanged_disk || (selected.is_empty() && disk_n == 0 && !file_exists);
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
    ) -> bool {
        let fd = match world.open_fd(path, OpenFlags::READ_ONLY_NONBLOCK, 0) {
            Ok(fd) => fd,
            Err(e) if e.is_not_found() => return true,
            Err(_) => {
                let fid = world.stat(path).ok().map(|m| (m.dev, m.ino));
                self.record_unreadable(fid, path.as_bytes());
                return false;
            }
        };
        let Ok(m) = world.fstat_fd(fd) else {
            let _ = world.close_fd(fd);
            self.record_unreadable(None, path.as_bytes());
            return false;
        };
        let fid = Some((m.dev, m.ino));
        if !m.is_file {
            let _ = world.close_fd(fd);
            self.record_unreadable(fid, path.as_bytes());
            return false;
        }
        let cur = (m.dev, m.ino, m.mtime_sec, m.mtime_nsec);
        if self.imported_file_stamp == Some(cur) && m.size == self.imported_file_size {
            let _ = world.close_fd(fd);
            self.clear_unreadable(fid, path.as_bytes());
            return true;
        }
        let same_ino = self
            .imported_file_stamp
            .is_some_and(|(d, i, _, _)| d == m.dev && i == m.ino);
        if same_ino && m.size > self.imported_file_size {
            let tail_res = read_fd_from_offset(world, fd, self.imported_file_size);
            if let Ok((tail, total)) = tail_res
                && total >= self.imported_file_size
            {
                let _ = world.close_fd(fd);
                if !tail.is_empty() {
                    let mut incoming = HistoryStore::new();
                    let loaded = incoming.load_from_bytes(&tail);
                    self.push_incoming_entries(state, incoming.entries());
                    self.file_entry_count += loaded;
                }
                self.imported_file_size = total;
                self.imported_file_stamp = Some(cur);
                self.clear_unreadable(fid, path.as_bytes());
                return true;
            }
            let _ = world.close_fd(fd);
            self.record_unreadable(fid, path.as_bytes());
            return false;
        }
        let read_res = read_fd_from_offset(world, fd, 0);
        let _ = world.close_fd(fd);
        let Ok((bytes, total)) = read_res else {
            self.record_unreadable(fid, path.as_bytes());
            return false;
        };
        self.clear_unreadable(fid, path.as_bytes());
        let mut incoming = HistoryStore::new();
        let loaded = incoming.load_from_bytes(&bytes);
        let existing = state.history.entries();
        let compare_len = match saved_id_cutoff {
            Some(cutoff) => existing.partition_point(|e| e.id <= cutoff),
            None => existing.len(),
        };
        let skip = suffix_prefix_overlap(&existing[..compare_len], incoming.entries());
        self.push_incoming_entries(state, &incoming.entries()[skip..]);
        self.imported_file_size = total;
        self.imported_file_stamp = Some(cur);
        self.file_entry_count = loaded;
        true
    }

    fn push_incoming_entries(&mut self, state: &mut ShellState, entries: &[HistoryEntry]) {
        let before_id = state.history.last_id();
        let mut skip_cursor = 0usize;
        for entry in entries {
            if let Some(local_cmd) = self.unsynced_local_cmds.get(skip_cursor)
                && *local_cmd == entry.command
            {
                skip_cursor += 1;
                continue;
            }
            state.history.push(entry.timestamp, entry.command.clone());
        }
        self.unsynced_local_cmds.clear();
        let after_id = state.history.last_id();
        if after_id > before_id {
            self.last_imported_id = after_id;
            if before_id == self.last_persisted_id && self.imported_ids.is_empty() {
                self.last_persisted_id = after_id;
            } else {
                self.imported_ids.extend((before_id + 1)..=after_id);
            }
        }
    }

    fn unsaved_entries<'a>(&self, history: &'a HistoryStore) -> Vec<&'a HistoryEntry> {
        history
            .entries()
            .iter()
            .filter(|e| e.id > self.last_persisted_id && !self.imported_ids.contains(&e.id))
            .collect()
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
            self.imported_file_size = 0;
            self.imported_file_stamp = None;
            self.unsynced_local_cmds.clear();
            self.file_entry_count = 0;
            self.startup_read_failed = false;
            self.startup_failed_inode = None;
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
        self.last_persisted_id = state.history.last_id();
        self.imported_ids.clear();
        self.unsynced_local_cmds.clear();
        self.file_entry_count = n;
        if let Ok(m) = world.stat(path) {
            self.imported_file_size = m.size;
            self.imported_file_stamp = Some((m.dev, m.ino, m.mtime_sec, m.mtime_nsec));
        }
    }
}

fn inspect_disk_hist<W: OsWorld>(world: &mut W, path: &NulFreeBytes) -> DiskHistState {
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

fn disk_matches_imported<W: OsWorld>(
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

struct HistFileLock<'w, W: OsWorld> {
    world: &'w mut W,
    fd: Option<Fd>,
}

impl<'w, W: OsWorld> HistFileLock<'w, W> {
    fn acquire(world: &'w mut W, hist_path: &NulFreeBytes) -> Result<Self, SysError> {
        Ok(Self {
            fd: Some(open_hist_lock(world, hist_path, true)?),
            world,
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

fn opt(state: &ShellState, name: &str) -> bool {
    state.get_zsh_option(name).unwrap_or(false)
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

fn read_fd_from_offset<W: OsWorld>(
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
