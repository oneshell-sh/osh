//! Zero-overhead optional observer hooks for [`super::HistFileTracker`] formal trace conformance.

use std::fmt;
use std::sync::Arc;

/// Three-state disk classification emitted by [`super::HistFileTracker`] matching
/// `docs/tla/HistFileSync.tla`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum HistDiskKind {
    Missing,
    Readable,
    Unreadable,
}

/// Observable lifecycle event emitted by [`super::HistFileTracker`] matching
/// `docs/tla/HistFileSync.tla`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum HistTraceEvent {
    Startup {
        disk: HistDiskKind,
        disk_entries: usize,
        last_persisted_id: u64,
        imported_file_size: u64,
        startup_read_failed: bool,
    },
    PrePromptSync {
        ok: bool,
        raw_delta: usize,
        skipped_own: usize,
        imported_delta: usize,
        imported_file_size: u64,
        last_persisted_id: u64,
        unsynced_local_len: usize,
    },
    PostCommandAppend {
        sync_ok: bool,
        write_ok: bool,
        appended_count: usize,
        prev_imported_file_size: u64,
        imported_file_size: u64,
        last_persisted_id: u64,
        unsynced_local_len: usize,
    },
    Exit {
        disk: HistDiskKind,
        append_mode: bool,
        startup_read_failed: bool,
        blocked_unreadable: bool,
        blocked_startup_fail: bool,
        wrote_append: bool,
        rewrote: bool,
        appended_count: usize,
        imported_file_size: u64,
        last_persisted_id: u64,
        unsynced_local_len: usize,
    },
}

/// Callback invoked synchronously on each [`HistTraceEvent`] when trace recording is enabled.
pub type HistObserver = Arc<dyn Fn(HistTraceEvent) + Send + Sync>;

/// `Clone` + `Debug` wrapper around an optional [`HistObserver`] so `HistFileTracker` keeps derives.
#[derive(Clone, Default)]
pub struct HistObserverSlot(pub Option<HistObserver>);

impl fmt::Debug for HistObserverSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "Some(<Observer>)"
        } else {
            "None"
        })
    }
}

#[inline]
pub(crate) fn emit(obs: &HistObserverSlot, event: HistTraceEvent) {
    if let Some(cb) = &obs.0 {
        cb(event);
    }
}
