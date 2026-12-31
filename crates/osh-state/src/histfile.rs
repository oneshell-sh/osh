//! Automatic `$HISTFILE` loading, incremental append, cross-session sharing,
//! and atomic exit persistence for interactive `osh` sessions.

mod io;
mod lock;
pub mod trace;

use std::collections::HashSet;

use osh_core::{NulFreeBytes, OptId, SmallBytes};
use osh_sys::{OpenFlags, OsWorld};

use crate::core_state::CoreState;
use crate::value::Value;
use crate::zsh_tables::{HistoryEntry, HistoryStore};

use self::io::{
    DiskHistState, FileStamp, atomic_rewrite, disk_matches_imported, format_entries,
    inspect_disk_hist, open_append_regular_checked, read_fd_from_offset, select_entries_for_save,
    suffix_prefix_overlap, write_fd_all, write_file,
};
use self::lock::{HistFileLock, open_hist_lock};
use self::trace::emit;
pub use self::trace::{HistDiskKind, HistObserver, HistObserverSlot, HistTraceEvent};

/// Tracks `$HISTFILE` synchronization state across one interactive `osh` session.
#[derive(Clone, Debug, Default)]
pub struct HistFileTracker {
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
    /// Whether deferred interactive `$HISTFILE` startup loading is armed for this session.
    interactive_enabled: bool,
    /// Filesystem identities `(dev, ino)` whose history read failed in this session and have
    /// not yet been read cleanly; persists across `$HISTFILE` reassignments so `fc -W` (via
    /// any path alias, symlink, or hardlink) and `NO_APPEND_HISTORY` exit never truncate them.
    protected_unreadable_inodes: HashSet<(u64, u64)>,
    /// Raw-path fallback used ONLY when `stat(2)`/`fstat(2)` also failed to yield `(dev, ino)`.
    protected_unreadable_paths: HashSet<SmallBytes>,
    /// In-memory-only history entry IDs (e.g. `zshaddhistory` returning `2`).
    ephemeral_ids: HashSet<u64>,
    observer: HistObserverSlot,
}

impl HistFileTracker {
    /// Marks a history entry ID as ephemeral (excluded from `$HISTFILE` writes).
    pub fn mark_ephemeral(&mut self, id: u64) {
        self.ephemeral_ids.insert(id);
    }

    /// Installs or clears an optional trace observer on this tracker.
    pub fn set_observer(&mut self, observer: Option<HistObserver>) {
        self.observer.0 = observer;
    }

    /// Returns the currently installed trace observer, if any.
    #[must_use]
    pub fn observer(&self) -> Option<HistObserver> {
        self.observer.0.clone()
    }

    /// Enables or disables deferred interactive `$HISTFILE` startup loading for this session.
    pub fn set_interactive_enabled(&mut self, enabled: bool) {
        self.interactive_enabled = enabled;
    }

    /// Ensures deferred interactive `$HISTFILE` loading has run when armed for this session.
    pub fn ensure_started_if_interactive<W: OsWorld>(
        &mut self,
        core: &CoreState,
        history: &mut HistoryStore,
        world: &mut W,
    ) {
        if self.interactive_enabled {
            self.ensure_started_for_scope(core, history, world);
        }
    }

    /// Lazily runs [`Self::on_startup`] once, deferring `$HISTFILE` I/O until after prompt #1.
    pub fn ensure_started<W: OsWorld>(
        &mut self,
        core: &CoreState,
        history: &mut HistoryStore,
        world: &mut W,
    ) {
        if !self.started {
            self.on_startup(core, history, world);
        }
    }

    /// Ensures deferred `$HISTFILE` startup loading has completed for the active execution scope.
    ///
    /// Inside logical subshells (`MockWorld`, where `SessionHost` is shared with the parent),
    /// loads into a cloned tracker so the parent session still performs its own startup load,
    /// while preserving any discovered unreadable file identities.
    pub fn ensure_started_for_scope<W: OsWorld>(
        &mut self,
        core: &CoreState,
        history: &mut HistoryStore,
        world: &mut W,
    ) {
        if core.subshell_depth > 0 && !world.spawn_validates_program() {
            if !self.started && history.last_id() == 0 {
                let mut sub_tracker = self.clone();
                sub_tracker.on_startup(core, history, world);
                self.protected_unreadable_inodes
                    .extend(sub_tracker.protected_unreadable_inodes);
                self.protected_unreadable_paths
                    .extend(sub_tracker.protected_unreadable_paths);
            }
            return;
        }
        if !self.started || (self.startup_read_failed && history.last_id() == 0) {
            self.on_startup(core, history, world);
        }
    }

    /// Records a file identity/path as unreadable so destructive history writes refuse to run.
    pub fn record_unreadable(&mut self, file_id: Option<(u64, u64)>, path: &[u8]) {
        if let Some(id) = file_id {
            self.protected_unreadable_inodes.insert(id);
        } else {
            self.protected_unreadable_paths
                .insert(SmallBytes::from_slice(path));
        }
    }

    /// Clears write protection for a file identity/path once read cleanly.
    pub fn clear_unreadable(&mut self, file_id: Option<(u64, u64)>, path: &[u8]) {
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

    /// Returns `true` if `file_id`/`path` is protected due to an earlier unreadable failure.
    #[must_use]
    pub fn is_write_protected(&self, file_id: Option<(u64, u64)>, path: &[u8]) -> bool {
        file_id.is_some_and(|id| self.protected_unreadable_inodes.contains(&id))
            || self.protected_unreadable_paths.contains(path)
    }

    /// Applies `$HISTSIZE` and loads existing `$HISTFILE` entries once at startup.
    pub fn on_startup<W: OsWorld>(
        &mut self,
        core: &CoreState,
        history: &mut HistoryStore,
        world: &mut W,
    ) {
        self.started = true;
        sync_histsize(core, history);
        let Some(path) = self.resolve_path(core) else {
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
                self.file_entry_count = history.load_from_bytes(&bytes);
                let last = history.last_id();
                self.last_persisted_id = last;
                self.last_imported_id = last;
                self.imported_ids.clear();
                self.imported_file_size = total;
                self.imported_file_stamp = Some(stamp);
                emit(
                    &self.observer,
                    HistTraceEvent::Startup {
                        disk: HistDiskKind::Readable,
                        disk_entries: self.file_entry_count,
                        last_persisted_id: self.last_persisted_id,
                        imported_file_size: self.imported_file_size,
                        startup_read_failed: false,
                    },
                );
            }
            DiskHistState::Missing => {
                self.startup_read_failed = false;
                self.startup_failed_inode = None;
                emit(
                    &self.observer,
                    HistTraceEvent::Startup {
                        disk: HistDiskKind::Missing,
                        disk_entries: 0,
                        last_persisted_id: self.last_persisted_id,
                        imported_file_size: self.imported_file_size,
                        startup_read_failed: false,
                    },
                );
            }
            DiskHistState::Unreadable { file_id } => {
                self.startup_read_failed = true;
                self.startup_failed_inode = file_id;
                self.record_unreadable(file_id, path.as_bytes());
                emit(
                    &self.observer,
                    HistTraceEvent::Startup {
                        disk: HistDiskKind::Unreadable,
                        disk_entries: 0,
                        last_persisted_id: self.last_persisted_id,
                        imported_file_size: self.imported_file_size,
                        startup_read_failed: true,
                    },
                );
            }
        }
    }

    /// Imports foreign entries appended to `$HISTFILE` before prompting under `SHARE_HISTORY`.
    pub fn on_pre_prompt<W: OsWorld>(
        &mut self,
        core: &CoreState,
        history: &mut HistoryStore,
        world: &mut W,
    ) {
        if !self.started {
            return;
        }
        sync_histsize(core, history);
        if !core.options.get(OptId::ShareHistory) {
            return;
        }
        let Some(path) = self.resolve_path(core) else {
            return;
        };
        let cutoff = (history.last_id() > self.last_persisted_id).then_some(self.last_persisted_id);
        let before_id = history.last_id();
        let before_unsynced = self.unsynced_local_cmds.len();
        let ok = if let Ok(fd) = open_hist_lock(world, &path, false) {
            let mut lock = HistFileLock::from_fd(world, fd);
            self.sync_locked(history, lock.world_mut(), &path, cutoff)
        } else {
            self.sync_locked(history, world, &path, cutoff)
        };
        let imported_delta = history.last_id().saturating_sub(before_id) as usize;
        let skipped_own = before_unsynced.saturating_sub(self.unsynced_local_cmds.len());
        emit(
            &self.observer,
            HistTraceEvent::PrePromptSync {
                ok,
                raw_delta: imported_delta.saturating_add(skipped_own),
                skipped_own,
                imported_delta,
                imported_file_size: self.imported_file_size,
                last_persisted_id: self.last_persisted_id,
                unsynced_local_len: self.unsynced_local_cmds.len(),
            },
        );
    }

    /// Appends newly recorded commands under `INC_APPEND_HISTORY*` or `SHARE_HISTORY`.
    pub fn on_post_command<W: OsWorld>(
        &mut self,
        core: &CoreState,
        history: &mut HistoryStore,
        world: &mut W,
    ) {
        self.ensure_started(core, history, world);
        sync_histsize(core, history);
        if history.last_id() <= self.last_persisted_id {
            return;
        }
        let share = core.options.get(OptId::ShareHistory);
        let inc = share
            || core.options.get(OptId::IncAppendHistory)
            || core.options.get(OptId::IncAppendHistoryTime);
        if !inc || lookup_usize(core, b"SAVEHIST").is_none_or(|n| n == 0) {
            return;
        }
        let Some(path) = self.resolve_path(core) else {
            return;
        };
        let unsaved = self.unsaved_entries(history);
        if unsaved.is_empty() {
            self.last_persisted_id = history.last_id();
            self.imported_ids.clear();
            return;
        }
        let payload = format_entries(&unsaved, core.options.get(OptId::ExtendedHistory));
        let unsaved_cmds: Vec<SmallBytes> = unsaved.iter().map(|e| e.command.clone()).collect();
        let unsaved_count = unsaved.len();
        let prev_persisted_id = self.last_persisted_id;

        let Ok(mut lock) = HistFileLock::acquire(world, &path) else {
            return;
        };
        let prev_imported_file_size = self.imported_file_size;
        let sync_ok = if share {
            self.sync_locked(history, lock.world_mut(), &path, Some(prev_persisted_id))
        } else {
            disk_matches_imported(
                lock.world(),
                &path,
                self.imported_file_stamp,
                self.imported_file_size,
            )
        };
        if !self.try_append_regular(lock.world_mut(), &path, &payload) {
            emit(
                &self.observer,
                HistTraceEvent::PostCommandAppend {
                    sync_ok,
                    write_ok: false,
                    appended_count: 0,
                    prev_imported_file_size,
                    imported_file_size: self.imported_file_size,
                    last_persisted_id: self.last_persisted_id,
                    unsynced_local_len: self.unsynced_local_cmds.len(),
                },
            );
            return;
        }
        self.last_persisted_id = history.last_id();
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
        emit(
            &self.observer,
            HistTraceEvent::PostCommandAppend {
                sync_ok,
                write_ok: true,
                appended_count: unsaved_count,
                prev_imported_file_size,
                imported_file_size: self.imported_file_size,
                last_persisted_id: self.last_persisted_id,
                unsynced_local_len: self.unsynced_local_cmds.len(),
            },
        );
    }

    /// Persists remaining entries on exit, enforcing `$SAVEHIST` and `HIST_SAVE_NO_DUPS`.
    pub fn on_exit<W: OsWorld>(
        &mut self,
        core: &CoreState,
        history: &mut HistoryStore,
        world: &mut W,
    ) {
        if !self.started && history.last_id() == 0 {
            return;
        }
        sync_histsize(core, history);
        let Some(savehist) = lookup_usize(core, b"SAVEHIST").filter(|&n| n > 0) else {
            return;
        };
        let Some(path) = self.resolve_path(core) else {
            return;
        };
        let ext = core.options.get(OptId::ExtendedHistory);
        let no_dups = core.options.get(OptId::HistSaveNoDups);
        let append_mode = core.options.get(OptId::AppendHistory)
            || core.options.get(OptId::IncAppendHistory)
            || core.options.get(OptId::IncAppendHistoryTime)
            || core.options.get(OptId::ShareHistory);
        let Ok(mut lock) = HistFileLock::acquire(world, &path) else {
            return;
        };
        let (file_exists, disk_bytes, disk_size, disk_stamp) =
            match inspect_disk_hist(lock.world_mut(), &path) {
                DiskHistState::Unreadable { file_id } => {
                    self.record_unreadable(file_id, path.as_bytes());
                    emit(
                        &self.observer,
                        HistTraceEvent::Exit {
                            disk: HistDiskKind::Unreadable,
                            append_mode,
                            startup_read_failed: self.startup_read_failed,
                            blocked_unreadable: true,
                            blocked_startup_fail: false,
                            wrote_append: false,
                            rewrote: false,
                            appended_count: 0,
                            imported_file_size: self.imported_file_size,
                            last_persisted_id: self.last_persisted_id,
                            unsynced_local_len: self.unsynced_local_cmds.len(),
                        },
                    );
                    return;
                }
                DiskHistState::Missing => (false, None, 0, None),
                DiskHistState::Readable {
                    bytes,
                    total,
                    stamp,
                } => (true, Some(bytes), total, Some(stamp)),
            };
        let disk_kind = if file_exists {
            HistDiskKind::Readable
        } else {
            HistDiskKind::Missing
        };
        if !append_mode
            && file_exists
            && (self.startup_read_failed
                || self.is_write_protected(disk_stamp.map(|s| (s.0, s.1)), path.as_bytes()))
        {
            emit(
                &self.observer,
                HistTraceEvent::Exit {
                    disk: disk_kind,
                    append_mode,
                    startup_read_failed: self.startup_read_failed,
                    blocked_unreadable: false,
                    blocked_startup_fail: true,
                    wrote_append: false,
                    rewrote: false,
                    appended_count: 0,
                    imported_file_size: self.imported_file_size,
                    last_persisted_id: self.last_persisted_id,
                    unsynced_local_len: self.unsynced_local_cmds.len(),
                },
            );
            return;
        }
        let unsaved = self.unsaved_entries(history);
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
                let wrote_append = !data.is_empty()
                    && write_file(lock.world_mut(), &path, OpenFlags::WRITE_APPEND, &data).is_ok();
                let appended_count = if wrote_append { unsaved.len() } else { 0 };
                if wrote_append {
                    self.finish_sync(history, lock.world(), &path, total);
                }
                emit(
                    &self.observer,
                    HistTraceEvent::Exit {
                        disk: disk_kind,
                        append_mode,
                        startup_read_failed: self.startup_read_failed,
                        blocked_unreadable: false,
                        blocked_startup_fail: false,
                        wrote_append,
                        rewrote: false,
                        appended_count,
                        imported_file_size: self.imported_file_size,
                        last_persisted_id: self.last_persisted_id,
                        unsynced_local_len: self.unsynced_local_cmds.len(),
                    },
                );
                return;
            }
        }

        let filtered: Vec<HistoryEntry>;
        let source: &[HistoryEntry] = if !append_mode
            || (disk_n == 0 && self.last_persisted_id.max(self.last_imported_id) > 0)
        {
            if self.ephemeral_ids.is_empty() {
                history.entries()
            } else {
                filtered = history
                    .entries()
                    .iter()
                    .filter(|e| !self.ephemeral_ids.contains(&e.id))
                    .cloned()
                    .collect();
                &filtered
            }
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
        let rewrote = !skip
            && atomic_rewrite(lock.world_mut(), &path, &format_entries(&selected, ext)).is_ok();
        if rewrote {
            self.finish_sync(history, lock.world(), &path, selected.len());
        }
        emit(
            &self.observer,
            HistTraceEvent::Exit {
                disk: disk_kind,
                append_mode,
                startup_read_failed: self.startup_read_failed,
                blocked_unreadable: false,
                blocked_startup_fail: false,
                wrote_append: false,
                rewrote,
                appended_count: if rewrote { selected.len() } else { 0 },
                imported_file_size: self.imported_file_size,
                last_persisted_id: self.last_persisted_id,
                unsynced_local_len: self.unsynced_local_cmds.len(),
            },
        );
    }

    fn try_append_regular<W: OsWorld>(
        &mut self,
        world: &mut W,
        path: &NulFreeBytes,
        payload: &[u8],
    ) -> bool {
        let meta = match world.lstat(path) {
            Ok(lm) if !lm.is_symlink => Some(lm),
            Ok(_) => world.stat(path).ok(),
            Err(_) => None,
        };
        if let Some(m) = meta
            && !m.is_file
        {
            self.record_unreadable(Some((m.dev, m.ino)), path.as_bytes());
            return false;
        }
        match open_append_regular_checked(world, path) {
            Ok((fd, _)) => write_fd_all(world, fd, payload)
                .and(world.close_fd(fd))
                .is_ok(),
            Err(fid) => {
                if fid.is_some() && world.stat(path).is_ok_and(|m| !m.is_file) {
                    self.record_unreadable(fid, path.as_bytes());
                }
                false
            }
        }
    }

    fn sync_locked<W: OsWorld>(
        &mut self,
        history: &mut HistoryStore,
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
                    self.push_incoming_entries(history, incoming.entries());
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
        let existing = history.entries();
        let compare_len = match saved_id_cutoff {
            Some(cutoff) => existing.partition_point(|e| e.id <= cutoff),
            None => existing.len(),
        };
        let skip = suffix_prefix_overlap(&existing[..compare_len], incoming.entries());
        self.push_incoming_entries(history, &incoming.entries()[skip..]);
        self.imported_file_size = total;
        self.imported_file_stamp = Some(cur);
        self.file_entry_count = loaded;
        true
    }

    fn push_incoming_entries(&mut self, history: &mut HistoryStore, entries: &[HistoryEntry]) {
        let before_id = history.last_id();
        let mut skip_cursor = 0usize;
        for entry in entries {
            if let Some(local_cmd) = self.unsynced_local_cmds.get(skip_cursor)
                && *local_cmd == entry.command
            {
                skip_cursor += 1;
                continue;
            }
            history.push(entry.timestamp, entry.command.clone());
        }
        self.unsynced_local_cmds.clear();
        let after_id = history.last_id();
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
            .filter(|e| {
                e.id > self.last_persisted_id
                    && !self.imported_ids.contains(&e.id)
                    && !self.ephemeral_ids.contains(&e.id)
            })
            .collect()
    }

    fn resolve_path(&mut self, core: &CoreState) -> Option<NulFreeBytes> {
        let sym = core.interner.lookup(b"HISTFILE")?;
        let val = core.scopes.get(sym)?.value.as_ref()?;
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
        history: &HistoryStore,
        world: &W,
        path: &NulFreeBytes,
        n: usize,
    ) {
        self.last_persisted_id = history.last_id();
        self.imported_ids.clear();
        self.unsynced_local_cmds.clear();
        self.file_entry_count = n;
        if let Ok(m) = world.stat(path) {
            self.imported_file_size = m.size;
            self.imported_file_stamp = Some((m.dev, m.ino, m.mtime_sec, m.mtime_nsec));
        }
    }
}

fn lookup_usize(core: &CoreState, name: &[u8]) -> Option<usize> {
    let sym = core.interner.lookup(name)?;
    match core.scopes.get(sym)?.value.as_ref()? {
        Value::Integer(n) => usize::try_from(*n).ok(),
        v => std::str::from_utf8(v.to_scalar_bytes(b' ').as_bytes())
            .ok()?
            .trim()
            .parse()
            .ok(),
    }
}

fn sync_histsize(core: &CoreState, history: &mut HistoryStore) {
    if let Some(n) = lookup_usize(core, b"HISTSIZE")
        && n > 0
    {
        history.set_max_entries(n);
    }
}
