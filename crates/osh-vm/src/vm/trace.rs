//! Zero-overhead optional observer hooks for `FgJobControl`, Tier-2 OSR bridge,
//! and `pipe_above_stdio` trace conformance.

use std::sync::Arc;

use osh_core::{ExitStatus, Fd, Pgid, Signal};
use osh_jit_forge::JitExitCode;
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::vm::ShellVm;
use crate::vm::fd_ops::pipe_above_stdio_observed;
use crate::vm::pipeline::FgJobControl;

/// Observable lifecycle event emitted by [`FgJobControl`] matching `docs/tla/FgJobControl.tla`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum FgJobTraceEvent {
    Enter {
        shell_pgid: Pgid,
    },
    AttachChild {
        pgid: Pgid,
        give_tty: bool,
    },
    WaitExit {
        tty_owner_is_shell: bool,
        status: ExitStatus,
    },
    WaitError {
        tty_owner_is_shell: bool,
    },
    WaitStopped {
        tty_owner_is_shell: bool,
        job_registered: bool,
        signal: Signal,
    },
}

/// Callback invoked synchronously on each [`FgJobTraceEvent`].
pub type FgJobObserver = Arc<dyn Fn(FgJobTraceEvent) + Send + Sync>;

/// Simplified exit classification matching `JitExitCode` for `OsrDeoptBridge` trace projection.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum OsrExitKind {
    Completed,
    DeoptSignalPending,
    DeoptScopeEpochChanged,
    DeoptTypeMismatch,
    DeoptIntOverflow,
    DeoptRuntimeError,
}

impl From<JitExitCode> for OsrExitKind {
    fn from(code: JitExitCode) -> Self {
        match code {
            JitExitCode::Completed => Self::Completed,
            JitExitCode::DeoptSignalPending => Self::DeoptSignalPending,
            JitExitCode::DeoptScopeEpochChanged => Self::DeoptScopeEpochChanged,
            JitExitCode::DeoptTypeMismatch => Self::DeoptTypeMismatch,
            JitExitCode::DeoptIntOverflow => Self::DeoptIntOverflow,
            JitExitCode::DeoptRuntimeError => Self::DeoptRuntimeError,
        }
    }
}

/// Pre/post variable state snapshot captured around one real OSR native invocation.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct OsrIntVarSnapshot {
    pub name: Vec<u8>,
    pub written: bool,
    pub has_dirty_slot: bool,
    pub dirty_flag: bool,
    pub slot_val: i64,
    pub pre_set: bool,
    pub pre_val: Option<i64>,
    pub post_set: bool,
    pub post_val: Option<i64>,
}

/// Observable event emitted by `ShellVm::try_osr_backedge` matching `docs/tla/OsrDeoptBridge.tla`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum OsrTraceEvent {
    StartPreCheck {
        loop_id: u32,
    },
    PreCheckReject {
        loop_id: u32,
    },
    PreCheckPass {
        loop_id: u32,
    },
    NativeExit {
        loop_id: u32,
        exit: OsrExitKind,
        body_ran: bool,
        wrote_shell_state: bool,
        int_vars: Vec<OsrIntVarSnapshot>,
    },
}

/// Callback invoked synchronously on each [`OsrTraceEvent`].
pub type OsrObserver = Arc<dyn Fn(OsrTraceEvent) + Send + Sync>;

/// Observable lifecycle event emitted by `pipe_above_stdio` matching `docs/tla/PipeAboveStdio.tla`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum PipeTraceEvent {
    PipeCloexecOk {
        r: i32,
        w: i32,
    },
    PipeCloexecErr,
    LiftReadSkip {
        r: i32,
        w: i32,
    },
    LiftReadDupOk {
        old_r: i32,
        new_r: i32,
        w: i32,
    },
    LiftReadDupErr {
        r: i32,
        w: i32,
        closed_r: bool,
        closed_w: bool,
    },
    LiftWriteSkip {
        r: i32,
        w: i32,
    },
    LiftWriteDupOk {
        r: i32,
        old_w: i32,
        new_w: i32,
    },
    LiftWriteDupErr {
        r: i32,
        w: i32,
        closed_r: bool,
        closed_w: bool,
    },
}

/// Callback invoked synchronously on each [`PipeTraceEvent`].
pub type PipeObserver = Arc<dyn Fn(PipeTraceEvent) + Send + Sync>;

#[inline]
pub(crate) fn emit_fg(obs: &Option<FgJobObserver>, event: FgJobTraceEvent) {
    if let Some(cb) = obs {
        cb(event);
    }
}

#[inline]
pub(crate) fn emit_osr(obs: &Option<OsrObserver>, event: OsrTraceEvent) {
    if let Some(cb) = obs {
        cb(event);
    }
}

#[inline]
pub(crate) fn emit_pipe(obs: Option<&PipeObserver>, event: PipeTraceEvent) {
    if let Some(cb) = obs {
        cb(event);
    }
}

impl ShellVm {
    /// Installs or clears an optional trace observer for [`FgJobControl`].
    pub fn set_fg_job_observer(&mut self, observer: Option<FgJobObserver>) {
        self.fg_job_observer = observer;
    }

    /// Installs or clears an optional trace observer for `ShellVm::try_osr_backedge`.
    pub fn set_osr_observer(&mut self, observer: Option<OsrObserver>) {
        self.osr_observer = observer;
    }

    /// Installs or clears an optional trace observer for `pipe_above_stdio`.
    pub fn set_pipe_observer(&mut self, observer: Option<PipeObserver>) {
        self.pipe_observer = observer;
    }

    #[inline]
    pub(crate) fn enter_fg_job<W: OsWorld>(
        &self,
        state: &ShellState,
        world: &W,
    ) -> Option<FgJobControl> {
        FgJobControl::enter_observed(state, world, self.fg_job_observer.as_ref())
    }

    #[inline]
    pub(crate) fn pipe_above_stdio<W: OsWorld>(&self, world: &mut W) -> Result<(Fd, Fd), VmError> {
        pipe_above_stdio_observed(world, self.pipe_observer.as_ref())
    }
}
