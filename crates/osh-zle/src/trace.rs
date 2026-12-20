//! Zero-overhead optional observer hooks for `ZleEditor` and `RawModeGuard` trace conformance.

use std::fmt;
use std::sync::Arc;

/// Observable lifecycle event emitted by `RawModeGuard` and `ZleEditor` matching
/// `docs/tla/FgJobControl.tla` and `docs/tla/ZleFdWatchFairness.tla`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ZleTraceEvent {
    RawModeEnter {
        raw_saved: bool,
    },
    RawRestoreNowFail,
    RawRestoreNowOk,
    RawModeDrop {
        raw_saved_after: bool,
    },
    SignalPoll {
        consumed_zle: bool,
        consumed_user: bool,
    },
    FdHandled {
        raw_fd: i32,
        status_ok: bool,
        still_readable: bool,
        injected_unread: bool,
        consec_errors: u8,
        burst_cycles: u8,
        handler_registered: bool,
        evicted_on_error: bool,
        evicted_healthy: bool,
    },
    ThrottledBackoffTimeout,
    ReadStdinPreempts,
    ConsumeFdInjectedUnread {
        stdin_ready: bool,
    },
}

/// Callback invoked synchronously on each [`ZleTraceEvent`] when trace recording is enabled.
pub type ZleObserver = Arc<dyn Fn(ZleTraceEvent) + Send + Sync>;

/// `Clone` + `Debug` wrapper around `Option<ZleObserver>` so `ZleEditor` keeps its derives.
#[derive(Clone, Default)]
pub(crate) struct ZleObserverSlot(pub(crate) Option<ZleObserver>);

impl fmt::Debug for ZleObserverSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "Some(<ZleObserver>)"
        } else {
            "None"
        })
    }
}

#[inline]
pub(crate) fn emit(obs: &Option<ZleObserver>, event: ZleTraceEvent) {
    if let Some(cb) = obs {
        cb(event);
    }
}

#[inline]
pub(crate) fn emit_signal_poll(obs: &Option<ZleObserver>, pending: osh_sys::SignalSet) {
    if obs.is_some() {
        let zle_bits = crate::input::ZLE_SIGNAL_MASK.as_raw();
        emit(
            obs,
            ZleTraceEvent::SignalPoll {
                consumed_zle: (pending.as_raw() & zle_bits) != 0,
                consumed_user: (pending.as_raw() & !zle_bits) != 0,
            },
        );
    }
}

impl crate::editor::ZleEditor {
    /// Installs or clears an optional trace observer for formal conformance verification.
    pub fn set_observer(&mut self, observer: Option<ZleObserver>) {
        self.observer.0 = observer;
    }
}
