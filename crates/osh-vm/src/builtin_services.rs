//! Stateless VM-internal helper services shared by builtins over [`EvalHost`].

use osh_core::{DialectId, ExitStatus, NulFreeBytes, SmallBytes, Symbol};
use osh_state::{ShellState, TrapTrigger, Value, VarFlags};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::traits::EvalHost;

/// Zero-sized namespace for VM-internal builtin helpers that do not require host overrides.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BuiltinServices;

impl BuiltinServices {
    /// Assigns `text` to variable `sym` using its active attributes (`declare -i`, case map).
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the variable is read-only or its value is not a valid expression.
    #[inline]
    pub fn store_text<W: OsWorld, H: EvalHost<W> + ?Sized>(
        sym: Symbol,
        text: SmallBytes,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> Result<(), VmError> {
        crate::store_attr::store_text(sym, text, state, world, host)
    }

    /// Converts `text` for an element of array variable `sym` using its active attributes.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if the array has the integer attribute and `text` is invalid.
    #[inline]
    pub fn element_text<W: OsWorld, H: EvalHost<W> + ?Sized>(
        sym: Symbol,
        text: SmallBytes,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> Result<SmallBytes, VmError> {
        crate::store_attr::element_text(sym, text, state, world, host)
    }

    /// Evaluates and converts `text` into a [`Value`] according to `flags` and optional append base.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if arithmetic evaluation fails for numeric variable attributes.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors typeset assignment context (flags, element mode, append base, value)"
    )]
    #[inline]
    pub fn eval_store_value<W: OsWorld, H: EvalHost<W> + ?Sized>(
        flags: VarFlags,
        for_elements: bool,
        old_append: Option<SmallBytes>,
        text: SmallBytes,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> Result<Value, VmError> {
        crate::store_attr::eval_store_value(
            flags,
            for_elements,
            old_append,
            text,
            state,
            world,
            host,
        )
    }

    /// Evaluates and converts `text` for an array element according to `flags`.
    /// When `old_append` is `Some(old)`, joins the already-converted `text` onto `old` for `+=`.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] if arithmetic evaluation fails for numeric array attributes.
    #[inline]
    pub fn eval_element_value<W: OsWorld, H: EvalHost<W> + ?Sized>(
        flags: VarFlags,
        old_append: Option<SmallBytes>,
        text: SmallBytes,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> Result<SmallBytes, VmError> {
        crate::store_attr::eval_element_value(flags, old_append, text, state, world, host)
    }

    /// Expands Zsh prompt escape sequences with `zsh_directory_name` support.
    #[inline]
    pub fn expand_prompt<W: OsWorld, H: EvalHost<W> + ?Sized>(
        input: &[u8],
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> SmallBytes {
        crate::expand::expand_prompt_with_host(input, state, world, host)
    }

    /// Runs the body of trap `trigger` under `dialect`.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on control flow (`exit`) or fatal runtime failure.
    #[inline]
    pub fn run_trap_text<W: OsWorld, H: EvalHost<W> + ?Sized>(
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
        trigger: TrapTrigger,
        dialect: DialectId,
        source: &SmallBytes,
    ) -> Result<ExitStatus, VmError> {
        crate::vm::run_trap_text(state, world, host, trigger, dialect, source)
    }

    /// Formats and writes an arithmetic diagnostic for `command` to stderr.
    ///
    /// # Errors
    ///
    /// Returns `err` unchanged if it is not an arithmetic or state error.
    #[inline]
    pub fn report_arith_error<W: OsWorld>(
        state: &ShellState,
        world: &mut W,
        command: &str,
        err: VmError,
    ) -> Result<(), VmError> {
        crate::vm::diag::report_arith_error(state, world, command, err)
    }

    /// Reads `(mapped, members)` manifest metadata from an `OSHB` `.zwc` bundle.
    #[inline]
    #[must_use]
    pub fn read_zwc_manifest(bytes: &[u8]) -> Option<(bool, Vec<SmallBytes>)> {
        crate::read_zwc_manifest(bytes)
            .ok()
            .map(|m| (m.mapped, m.members))
    }

    /// Spawns an external program with interactive foreground PGID/`tcsetpgrp` handoff,
    /// interactive signal resets, `WUNTRACED` waiting, and guaranteed TTY reclaim.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on fatal OS or runtime failure.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors SpawnSpec plus display argv and optional builtin label"
    )]
    #[inline]
    pub fn spawn_external_fg<W: OsWorld>(
        state: &mut ShellState,
        world: &mut W,
        program: NulFreeBytes,
        argv: Vec<NulFreeBytes>,
        envp: Vec<NulFreeBytes>,
        display_argv: &[SmallBytes],
        builtin_name: Option<&str>,
    ) -> Result<ExitStatus, VmError> {
        crate::vm::external::spawn_direct_fg(
            state,
            world,
            program,
            argv,
            envp,
            display_argv,
            builtin_name,
        )
    }
}
