//! Zero-overhead optional observer hooks for `HistFileTracker` and `ShellSession`
//! formal trace conformance.

use std::fmt;
use std::sync::Arc;

use osh_sys::OsWorld;
use osh_vm::{FgJobObserver, OsrObserver, PipeObserver};

use crate::session::ShellSession;

/// Three-state disk classification emitted by `HistFileTracker` matching `docs/tla/HistFileSync.tla`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum HistDiskKind {
    Missing,
    Readable,
    Unreadable,
}

/// Observable lifecycle event emitted by `HistFileTracker` matching `docs/tla/HistFileSync.tla`.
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

/// `Clone` + `Debug` wrapper around an optional observer callback so host structs keep derives.
pub(crate) struct ObserverSlot<T>(pub(crate) Option<T>);

impl<T: Clone> Clone for ObserverSlot<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Default for ObserverSlot<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> fmt::Debug for ObserverSlot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "Some(<Observer>)"
        } else {
            "None"
        })
    }
}

pub(crate) type HistObserverSlot = ObserverSlot<HistObserver>;

#[inline]
pub(crate) fn emit(obs: &HistObserverSlot, event: HistTraceEvent) {
    if let Some(cb) = &obs.0 {
        cb(event);
    }
}

impl<W: OsWorld> ShellSession<W> {
    /// Installs or clears an optional trace observer on `HistFileTracker` for this session.
    pub fn set_hist_observer(&mut self, observer: Option<HistObserver>) {
        self.host.hist_observer.0 = observer.clone();
        self.host.hist_tracker.set_observer(observer);
    }

    /// Installs or clears an optional trace observer on `FgJobControl` for this session.
    pub fn set_fg_job_observer(&mut self, observer: Option<FgJobObserver>) {
        self.host.fg_job_observer.0 = observer.clone();
        self.vm.set_fg_job_observer(observer);
    }

    /// Installs or clears an optional trace observer on Tier-2 OSR execution for this session.
    pub fn set_osr_observer(&mut self, observer: Option<OsrObserver>) {
        self.host.osr_observer.0 = observer.clone();
        self.vm.set_osr_observer(observer);
    }

    /// Installs or clears an optional trace observer on `pipe_above_stdio` for this session.
    pub fn set_pipe_observer(&mut self, observer: Option<PipeObserver>) {
        self.host.pipe_observer.0 = observer.clone();
        self.vm.set_pipe_observer(observer);
    }

    #[doc(hidden)]
    pub fn hist_on_startup(&mut self) {
        self.host
            .hist_tracker
            .on_startup(&mut self.state, &mut self.world);
    }

    #[doc(hidden)]
    pub fn hist_on_pre_prompt(&mut self) {
        self.host
            .hist_tracker
            .on_pre_prompt(&mut self.state, &mut self.world);
    }

    #[doc(hidden)]
    pub fn hist_on_post_command(&mut self) {
        self.host
            .hist_tracker
            .on_post_command(&mut self.state, &mut self.world);
    }

    #[doc(hidden)]
    pub fn hist_on_exit(&mut self) {
        self.host
            .hist_tracker
            .on_exit(&mut self.state, &mut self.world);
    }
}
