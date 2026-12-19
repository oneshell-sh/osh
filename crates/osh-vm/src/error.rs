//! Runtime error and structured control-flow types for `osh-vm`.

use std::error::Error;
use std::fmt;

use osh_core::ExitStatus;
use osh_hir::HirVerifyError;
use osh_state::StateError;
use osh_sys::SysError;

/// Execution error surfaced by the `osh` Tier-1 bytecode compiler or VM.
#[derive(Clone, Eq, PartialEq, Debug)]
#[must_use]
pub enum VmError {
    /// Variable, scope, nameref, or shell option error from `osh-state`.
    State(StateError),
    /// Operating-system syscall or virtual-world error from `osh-sys`.
    Sys(SysError),
    /// Structural invariant failure from `osh-hir` verification.
    HirVerify(HirVerifyError),
    /// General runtime failure (bad substitution, nomatch, etc.).
    Runtime(String),
    /// An arithmetic expression that is malformed or cannot be evaluated. Commands whose whole
    /// purpose is arithmetic, such as `((…))`, report it and fail; elsewhere it is a runtime error.
    Arith(String),
    /// A missing parameter value that ends a Bash or POSIX shell (`set -u`, `${x?word}`).
    Fatal(String),
    /// Shell function call stack exceeded `ShellState::max_call_depth`.
    MaxCallDepth,
    /// Dynamic syntax or parsing failure (e.g. malformed arithmetic or pattern).
    SyntaxError(String),
    /// Explicit shell termination (`exit [status]`).
    Exit(ExitStatus),
    /// Already-reported fatal runtime abort (unwinds scripts/functions, caught by `eval`).
    Aborted(ExitStatus),
    /// Structured non-local control flow (`break`, `continue`, `return`, `exit`) raised by builtins.
    Control(ControlFlow),
}

impl From<StateError> for VmError {
    #[inline]
    fn from(err: StateError) -> Self {
        Self::State(err)
    }
}

impl From<SysError> for VmError {
    #[inline]
    fn from(err: SysError) -> Self {
        Self::Sys(err)
    }
}

impl From<HirVerifyError> for VmError {
    #[inline]
    fn from(err: HirVerifyError) -> Self {
        Self::HirVerify(err)
    }
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(err) => write!(f, "state error: {err}"),
            Self::Sys(err) => write!(f, "system error: {err}"),
            Self::HirVerify(err) => write!(f, "hir verification failed: {err}"),
            Self::Runtime(msg) | Self::Arith(msg) | Self::Fatal(msg) => f.write_str(msg),
            Self::MaxCallDepth => f.write_str("maximum nested function level reached"),
            Self::SyntaxError(msg) => write!(f, "syntax error: {msg}"),
            Self::Exit(status) => write!(f, "shell exited with status {}", status.code()),
            Self::Aborted(status) => write!(f, "command aborted with status {}", status.code()),
            Self::Control(flow) => write!(f, "control flow transfer: {flow:?}"),
        }
    }
}

impl Error for VmError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::State(err) => Some(err),
            Self::Sys(err) => Some(err),
            Self::HirVerify(err) => Some(err),
            Self::Runtime(_)
            | Self::Arith(_)
            | Self::Fatal(_)
            | Self::MaxCallDepth
            | Self::SyntaxError(_)
            | Self::Exit(_)
            | Self::Aborted(_)
            | Self::Control(_) => None,
        }
    }
}

/// Structured non-local control flow propagated through loops, functions, and `always` blocks.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub enum ControlFlow {
    /// Normal sequential execution.
    #[default]
    Normal,
    /// Break out of `n` enclosing loops (`n >= 1`).
    Break(u32),
    /// Continue the `n`-th enclosing loop (`n >= 1`).
    Continue(u32),
    /// Return from the innermost shell function or sourced script with status.
    Return(ExitStatus),
    /// Terminate the current shell or subshell with status.
    Exit(ExitStatus),
}

impl ControlFlow {
    /// Returns `true` when execution is proceeding normally without unwinding.
    #[inline]
    #[must_use]
    pub const fn is_normal(self) -> bool {
        matches!(self, Self::Normal)
    }
}
