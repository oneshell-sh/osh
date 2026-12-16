//! Zero-allocation static sorted `.rodata` builtin registry for `osh-vm`.

use std::marker::PhantomData;

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{BuiltinDispatcher, EvalHost, VmError};

use crate::{control, io, system, vars};

/// Function pointer signature implemented by every shell builtin.
pub type BuiltinFn<W> = fn(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError>;

/// Sorted static table of POSIX/Zsh special builtins in `.rodata`.
pub(crate) const SPECIAL_BUILTINS: &[&[u8]] = &[
    b".",
    b":",
    b"break",
    b"continue",
    b"eval",
    b"exec",
    b"exit",
    b"export",
    b"readonly",
    b"return",
    b"set",
    b"shift",
    b"source",
    b"trap",
    b"unset",
];

/// Sorted static table of all registered builtin names in `.rodata`.
pub(crate) const ALL_BUILTIN_NAMES: &[&[u8]] = &[
    b".",
    b":",
    b"[",
    b"alias",
    b"autoload",
    b"break",
    b"builtin",
    b"cd",
    b"chdir",
    b"command",
    b"continue",
    b"declare",
    b"dirs",
    b"echo",
    b"emulate",
    b"eval",
    b"exec",
    b"exit",
    b"export",
    b"false",
    b"float",
    b"hash",
    b"integer",
    b"jobs",
    b"kill",
    b"let",
    b"local",
    b"popd",
    b"print",
    b"printf",
    b"pushd",
    b"pwd",
    b"read",
    b"readonly",
    b"rehash",
    b"return",
    b"set",
    b"setopt",
    b"shift",
    b"source",
    b"test",
    b"trap",
    b"true",
    b"type",
    b"typeset",
    b"umask",
    b"unalias",
    b"unfunction",
    b"unhash",
    b"unset",
    b"unsetopt",
    b"wait",
    b"whence",
    b"which",
    b"zmodload",
];

struct StaticTable<W: OsWorld>(PhantomData<W>);

impl<W: OsWorld> StaticTable<W> {
    /// Sorted static dispatch table stored in `.rodata` (zero heap allocation at startup).
    const ENTRIES: [(&'static [u8], BuiltinFn<W>); 55] = [
        (b".", control::builtin_dot),
        (b":", control::builtin_colon),
        (b"[", control::builtin_bracket),
        (b"alias", control::builtin_alias),
        (b"autoload", system::builtin_autoload),
        (b"break", control::builtin_break),
        (b"builtin", system::builtin_builtin),
        (b"cd", system::builtin_cd),
        (b"chdir", system::builtin_cd),
        (b"command", system::builtin_command),
        (b"continue", control::builtin_continue),
        (b"declare", vars::builtin_typeset),
        (b"dirs", system::builtin_dirs),
        (b"echo", io::builtin_echo),
        (b"emulate", vars::builtin_emulate),
        (b"eval", control::builtin_eval),
        (b"exec", system::builtin_exec),
        (b"exit", control::builtin_exit),
        (b"export", vars::builtin_export),
        (b"false", control::builtin_false),
        (b"float", vars::builtin_float),
        (b"hash", system::builtin_hash),
        (b"integer", vars::builtin_integer),
        (b"jobs", system::builtin_jobs),
        (b"kill", system::builtin_kill),
        (b"let", control::builtin_let),
        (b"local", vars::builtin_local),
        (b"popd", system::builtin_popd),
        (b"print", io::builtin_print),
        (b"printf", io::builtin_printf),
        (b"pushd", system::builtin_pushd),
        (b"pwd", system::builtin_pwd),
        (b"read", io::builtin_read),
        (b"readonly", vars::builtin_readonly),
        (b"rehash", system::builtin_rehash),
        (b"return", control::builtin_return),
        (b"set", vars::builtin_set),
        (b"setopt", vars::builtin_setopt),
        (b"shift", vars::builtin_shift),
        (b"source", control::builtin_source),
        (b"test", control::builtin_test),
        (b"trap", control::builtin_trap),
        (b"true", control::builtin_true),
        (b"type", system::builtin_type),
        (b"typeset", vars::builtin_typeset),
        (b"umask", system::builtin_umask),
        (b"unalias", control::builtin_unalias),
        (b"unfunction", vars::builtin_unfunction),
        (b"unhash", system::builtin_unhash),
        (b"unset", vars::builtin_unset),
        (b"unsetopt", vars::builtin_unsetopt),
        (b"wait", system::builtin_wait),
        (b"whence", system::builtin_whence),
        (b"which", system::builtin_which),
        (b"zmodload", system::builtin_zmodload),
    ];
}

/// Zero-sized, zero-allocation Zsh/POSIX builtin dispatcher backed by a static sorted table.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct BuiltinRegistry;

impl BuiltinRegistry {
    /// Creates a new zero-allocation [`BuiltinRegistry`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Returns the static sorted list of all registered builtin names.
    #[inline]
    #[must_use]
    pub const fn builtin_names() -> &'static [&'static [u8]] {
        ALL_BUILTIN_NAMES
    }

    /// Returns `true` when `name` exists in the static builtin table.
    #[inline]
    #[must_use]
    pub fn contains(name: &[u8]) -> bool {
        is_known_builtin(name)
    }

    /// Returns `true` when `name` is a POSIX/Zsh special builtin.
    #[inline]
    #[must_use]
    pub fn is_special(name: &[u8]) -> bool {
        SPECIAL_BUILTINS.binary_search(&name).is_ok()
    }
}

/// Returns `true` if `name` is in the static sorted builtin table.
#[inline]
#[must_use]
pub(crate) fn is_known_builtin(name: &[u8]) -> bool {
    ALL_BUILTIN_NAMES.binary_search(&name).is_ok()
}

/// Binary-searches the static `.rodata` table and executes builtin `name`.
pub(crate) fn dispatch_builtin<W: OsWorld>(
    name: &[u8],
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let entries = StaticTable::<W>::ENTRIES;
    match entries.binary_search_by_key(&name, |&(k, _)| k) {
        Ok(idx) => entries[idx].1(args, state, world, host),
        Err(_) => Err(VmError::Runtime(format!(
            "unknown builtin: {}",
            String::from_utf8_lossy(name)
        ))),
    }
}

impl<W: OsWorld> BuiltinDispatcher<W> for BuiltinRegistry {
    #[inline]
    fn is_builtin(&self, name: &[u8], _dialect: DialectId) -> bool {
        is_known_builtin(name)
    }

    #[inline]
    fn is_special_builtin(&self, name: &[u8], _dialect: DialectId) -> bool {
        SPECIAL_BUILTINS.binary_search(&name).is_ok()
    }

    #[inline]
    fn run_builtin(
        &mut self,
        name: &[u8],
        args: &[SmallBytes],
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<ExitStatus, VmError> {
        dispatch_builtin(name, args, state, world, host)
    }
}

#[cfg(test)]
pub(crate) fn static_table_names<W: OsWorld>() -> Vec<&'static [u8]> {
    StaticTable::<W>::ENTRIES.iter().map(|&(k, _)| k).collect()
}
