//! Zero-overhead optional observer hooks for `HistFileTracker` and `ShellSession`
//! formal trace conformance.

use std::fmt;

pub use osh_state::{HistDiskKind, HistObserver, HistObserverSlot, HistTraceEvent};
use osh_sys::OsWorld;
use osh_vm::{FgJobObserver, OsrObserver, PipeObserver};

use crate::session::ShellSession;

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

impl<W: OsWorld> ShellSession<W> {
    /// Installs or clears an optional trace observer on `HistFileTracker` for this session.
    pub fn set_hist_observer(&mut self, observer: Option<HistObserver>) {
        self.host.hist_observer.0 = observer.clone();
        self.state.session.histfile.set_observer(observer);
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
        self.state.session.histfile.on_startup(
            &self.state.core,
            &mut self.state.session.history,
            &mut self.world,
        );
    }

    #[doc(hidden)]
    pub fn hist_on_pre_prompt(&mut self) {
        self.state.session.histfile.on_pre_prompt(
            &self.state.core,
            &mut self.state.session.history,
            &mut self.world,
        );
    }

    #[doc(hidden)]
    pub fn hist_on_post_command(&mut self) {
        self.state.session.histfile.on_post_command(
            &self.state.core,
            &mut self.state.session.history,
            &mut self.world,
        );
    }

    #[doc(hidden)]
    pub fn hist_on_exit(&mut self) {
        self.state.session.histfile.on_exit(
            &self.state.core,
            &mut self.state.session.history,
            &mut self.world,
        );
    }
}
