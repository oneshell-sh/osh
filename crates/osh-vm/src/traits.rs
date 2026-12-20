//! Host evaluation and builtin dispatch seams decoupling `osh-vm` from frontends and builtins.

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::HirUnit;
use osh_state::ShellState;
use osh_sys::{FileMeta, OsWorld};

use crate::arith::ArithVal;
use crate::error::VmError;

/// Callback boundary allowing builtins and traps to parse, source, or execute shell code
/// without creating a cyclic dependency from `osh-vm` to parsers or frontends.
pub trait EvalHost<W: OsWorld> {
    /// Parses and executes raw shell source bytes under `dialect`.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on syntax, state, OS, or runtime failure.
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError>;

    /// Reads, parses, and executes a script file in the current shell context (`source` / `.`).
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the file cannot be read, parsed, or executed.
    fn source_file(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        path: &SmallBytes,
        dialect: Option<DialectId>,
        args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError>;

    /// Executes an already-lowered [`HirUnit`] in the current shell context.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on HIR verification, state, OS, or runtime failure.
    fn exec_hir_unit(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        unit: &HirUnit,
    ) -> Result<ExitStatus, VmError>;

    /// Calls the function `name`.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on state, OS, or runtime failure.
    fn call_function(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        name: &[u8],
        args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        let words = std::iter::once(name).chain(args.iter().map(SmallBytes::as_bytes));
        let unit = HirUnit::command(state.core.options.dialect, words);
        // The call is the shell's, not a command of the script.
        state.core.suppress_next_xtrace = true;
        let result = self.exec_hir_unit(state, world, &unit);
        state.core.suppress_next_xtrace = false;
        result
    }

    /// Does the expansions in `text`, which reads like a here-document.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if an expansion is malformed or fails.
    fn expand_text(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        text: SmallBytes,
    ) -> Result<SmallBytes, VmError> {
        Ok(text)
    }

    /// The elements of the parameter `name`, or its keys.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the parameter cannot be read.
    fn param_elements(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _name: &[u8],
        _keys: bool,
    ) -> Result<Vec<SmallBytes>, VmError> {
        Ok(Vec::new())
    }

    /// Evaluates file-backed autoload bytes under `dialect`, enabling metadata-keyed bytecode caching.
    ///
    /// Default implementation delegates to [`Self::eval_bytes`] for test hosts without disk caches.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on syntax, state, OS, or runtime failure.
    #[allow(
        clippy::too_many_arguments,
        reason = "autoload file context carries path, stat metadata, and wrapper tag"
    )]
    fn eval_autoload_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        dialect: DialectId,
        _path: &SmallBytes,
        _meta: FileMeta,
        source: &[u8],
        _wrapped: bool,
    ) -> Result<ExitStatus, VmError> {
        self.eval_bytes(state, world, dialect, source)
    }

    /// Compiles a source file into an `OSHB` `.zwc` bytecode bundle at `zwc_path` (`zcompile`).
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the source cannot be read, parsed, compiled, or written.
    fn compile_zwc_file(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _src_path: &SmallBytes,
        _zwc_path: &SmallBytes,
        _unaliased: bool,
    ) -> Result<ExitStatus, VmError> {
        Ok(ExitStatus::SUCCESS)
    }

    /// Returns whether `text`, a name with an optional subscript, refers to a parameter with a value.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the reference is malformed or its subscript cannot be evaluated.
    fn is_set(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _text: &[u8],
    ) -> Result<bool, VmError> {
        Ok(false)
    }

    /// Evaluates `text`, the argument of a builtin, as an arithmetic expression.
    ///
    /// # Errors
    ///
    /// Returns [`VmError::Arith`] if the expression is malformed or has no value.
    fn eval_arith(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _text: &[u8],
    ) -> Result<ArithVal, VmError> {
        Err(VmError::Runtime(
            "arithmetic needs a parser, which this host lacks".to_owned(),
        ))
    }

    /// Ensures any deferred interactive `$HISTFILE` startup load has completed before
    /// a history-reading or history-writing builtin (`fc` / `history`) accesses history.
    fn ensure_history_loaded(&mut self, _state: &mut ShellState, _world: &mut W) {}

    /// Returns `true` if a file identified by `(dev, ino)` (or fallback raw `path`) had a failed
    /// history read in this session and has not yet been read successfully, preventing `fc -W`
    /// from truncating it via any path alias, symlink, hardlink, or after `HISTFILE` reassignment.
    fn is_history_file_write_protected(&self, _file_id: Option<(u64, u64)>, _path: &[u8]) -> bool {
        false
    }

    /// Clears write-protection for a history file after a successful read (e.g. `fc -R`).
    fn mark_history_file_loaded(&mut self, _file_id: Option<(u64, u64)>, _path: &[u8]) {}
}

/// Direct function pointer for executing a shell builtin without double lookup.
pub type BuiltinHandler<W> = fn(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError>;

/// Result of a single-pass builtin table lookup.
#[derive(Copy, Clone, Debug)]
pub enum BuiltinLookup<W: OsWorld> {
    Found(BuiltinHandler<W>),
    NotFound,
    Fallback,
}

/// Builtin command lookup and execution seam implemented by `osh-builtins`.
pub trait BuiltinDispatcher<W: OsWorld> {
    /// Returns `true` if `name` is a registered builtin under `dialect`.
    fn is_builtin(&self, name: &[u8], dialect: DialectId) -> bool;

    /// Returns `true` if `name` is a POSIX/Zsh special builtin under `dialect`.
    fn is_special_builtin(&self, name: &[u8], dialect: DialectId) -> bool;

    /// Resolves `name` to a direct handler in a single lookup when supported.
    #[inline]
    fn resolve_builtin(&self, _name: &[u8], _dialect: DialectId) -> BuiltinLookup<W> {
        BuiltinLookup::Fallback
    }

    /// Invokes builtin `name` with expanded `args` (excluding `argv[0]`).
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] for fatal errors or structured `exit` / state errors.
    fn run_builtin(
        &mut self,
        name: &[u8],
        args: &[SmallBytes],
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<ExitStatus, VmError>;
}

/// Empty [`BuiltinDispatcher`] for isolated VM tests without `osh-builtins`.
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct NoopBuiltins;

impl<W: OsWorld> BuiltinDispatcher<W> for NoopBuiltins {
    #[inline]
    fn is_builtin(&self, _name: &[u8], _dialect: DialectId) -> bool {
        false
    }

    #[inline]
    fn is_special_builtin(&self, _name: &[u8], _dialect: DialectId) -> bool {
        false
    }

    fn run_builtin(
        &mut self,
        name: &[u8],
        _args: &[SmallBytes],
        _state: &mut ShellState,
        _world: &mut W,
        _host: &mut dyn EvalHost<W>,
    ) -> Result<ExitStatus, VmError> {
        Err(VmError::Runtime(format!(
            "no builtin dispatcher registered for `{}`",
            String::from_utf8_lossy(name)
        )))
    }
}

/// Stub [`EvalHost`] for isolated VM tests without a parser/frontend driver.
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct NoopEvalHost;

impl<W: OsWorld> EvalHost<W> for NoopEvalHost {
    fn eval_bytes(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _dialect: DialectId,
        _source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        Err(VmError::Runtime(
            "eval_bytes is unavailable in NoopEvalHost".to_owned(),
        ))
    }

    fn source_file(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        path: &SmallBytes,
        _dialect: Option<DialectId>,
        _args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        Err(VmError::Runtime(format!(
            "source_file is unavailable in NoopEvalHost: {}",
            String::from_utf8_lossy(path.as_bytes())
        )))
    }

    fn exec_hir_unit(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        Err(VmError::Runtime(
            "exec_hir_unit is unavailable in NoopEvalHost".to_owned(),
        ))
    }
}
