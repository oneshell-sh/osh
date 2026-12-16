//! Zero-allocation static sorted `.rodata` builtin registry for `osh-vm`.

use std::marker::PhantomData;

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{BuiltinDispatcher, EvalHost, VmError};

use crate::{control, io, modules, private, system, vars, zle_comp, zmodload, zutil};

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
    b"bg",
    b"bindkey",
    b"break",
    b"builtin",
    b"cd",
    b"chdir",
    b"command",
    b"compadd",
    b"comparguments",
    b"compctl",
    b"compdef",
    b"compdescribe",
    b"compfiles",
    b"compgroups",
    b"compinit",
    b"compquote",
    b"compset",
    b"comptags",
    b"comptry",
    b"compvalues",
    b"continue",
    b"declare",
    b"dirs",
    b"disable",
    b"disown",
    b"echo",
    b"emulate",
    b"enable",
    b"eval",
    b"exec",
    b"exit",
    b"export",
    b"false",
    b"fc",
    b"fg",
    b"float",
    b"functions",
    b"getopts",
    b"hash",
    b"history",
    b"integer",
    b"jobs",
    b"kill",
    b"let",
    b"limit",
    b"local",
    b"popd",
    b"print",
    b"printf",
    b"private",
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
    b"stat",
    b"strftime",
    b"sysopen",
    b"sysread",
    b"syswrite",
    b"test",
    b"times",
    b"trap",
    b"true",
    b"type",
    b"typeset",
    b"ulimit",
    b"umask",
    b"unalias",
    b"unfunction",
    b"unhash",
    b"unlimit",
    b"unset",
    b"unsetopt",
    b"vared",
    b"wait",
    b"whence",
    b"which",
    b"zcompile",
    b"zf_chmod",
    b"zf_ln",
    b"zf_mkdir",
    b"zf_mv",
    b"zf_rm",
    b"zf_rmdir",
    b"zformat",
    b"zle",
    b"zmodload",
    b"zparseopts",
    b"zregexparse",
    b"zstat",
    b"zstyle",
    b"zsystem",
];

struct StaticTable<W: OsWorld>(PhantomData<W>);

impl<W: OsWorld> StaticTable<W> {
    /// Sorted static dispatch table stored in `.rodata` (zero heap allocation at startup).
    const ENTRIES: [(&'static [u8], BuiltinFn<W>); 103] = [
        (b".", control::builtin_dot),
        (b":", control::builtin_colon),
        (b"[", control::builtin_bracket),
        (b"alias", control::builtin_alias),
        (b"autoload", system::builtin_autoload),
        (b"bg", modules::builtin_bg),
        (b"bindkey", zle_comp::builtin_bindkey),
        (b"break", control::builtin_break),
        (b"builtin", system::builtin_builtin),
        (b"cd", system::builtin_cd),
        (b"chdir", system::builtin_cd),
        (b"command", system::builtin_command),
        (b"compadd", zle_comp::builtin_comp_noop_ok),
        (b"comparguments", zle_comp::builtin_comp_context_check),
        (b"compctl", zle_comp::builtin_comp_noop_ok),
        (b"compdef", zle_comp::builtin_compdef),
        (b"compdescribe", zle_comp::builtin_comp_context_check),
        (b"compfiles", zle_comp::builtin_comp_noop_ok),
        (b"compgroups", zle_comp::builtin_comp_noop_ok),
        (b"compinit", zle_comp::builtin_compinit),
        (b"compquote", zle_comp::builtin_compquote),
        (b"compset", zle_comp::builtin_comp_context_check),
        (b"comptags", zle_comp::builtin_comp_context_check),
        (b"comptry", zle_comp::builtin_comp_context_check),
        (b"compvalues", zle_comp::builtin_comp_context_check),
        (b"continue", control::builtin_continue),
        (b"declare", vars::builtin_typeset),
        (b"dirs", system::builtin_dirs),
        (b"disable", modules::builtin_disable),
        (b"disown", modules::builtin_disown),
        (b"echo", io::builtin_echo),
        (b"emulate", vars::builtin_emulate),
        (b"enable", modules::builtin_enable),
        (b"eval", control::builtin_eval),
        (b"exec", system::builtin_exec),
        (b"exit", control::builtin_exit),
        (b"export", vars::builtin_export),
        (b"false", control::builtin_false),
        (b"fc", modules::builtin_fc),
        (b"fg", modules::builtin_fg),
        (b"float", vars::builtin_float),
        (b"functions", modules::builtin_functions),
        (b"getopts", modules::builtin_getopts),
        (b"hash", system::builtin_hash),
        (b"history", modules::builtin_history),
        (b"integer", vars::builtin_integer),
        (b"jobs", system::builtin_jobs),
        (b"kill", system::builtin_kill),
        (b"let", control::builtin_let),
        (b"limit", modules::builtin_limit),
        (b"local", vars::builtin_local),
        (b"popd", system::builtin_popd),
        (b"print", io::builtin_print),
        (b"printf", io::builtin_printf),
        (b"private", private::builtin_private),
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
        (b"stat", modules::builtin_zstat),
        (b"strftime", modules::builtin_strftime),
        (b"sysopen", modules::builtin_sysopen),
        (b"sysread", modules::builtin_sysread),
        (b"syswrite", modules::builtin_syswrite),
        (b"test", control::builtin_test),
        (b"times", modules::builtin_times),
        (b"trap", control::builtin_trap),
        (b"true", control::builtin_true),
        (b"type", system::builtin_type),
        (b"typeset", vars::builtin_typeset),
        (b"ulimit", modules::builtin_ulimit),
        (b"umask", system::builtin_umask),
        (b"unalias", control::builtin_unalias),
        (b"unfunction", vars::builtin_unfunction),
        (b"unhash", system::builtin_unhash),
        (b"unlimit", modules::builtin_unlimit),
        (b"unset", vars::builtin_unset),
        (b"unsetopt", vars::builtin_unsetopt),
        (b"vared", modules::builtin_vared),
        (b"wait", system::builtin_wait),
        (b"whence", system::builtin_whence),
        (b"which", system::builtin_which),
        (b"zcompile", zle_comp::builtin_zcompile),
        (b"zf_chmod", modules::builtin_zf_chmod),
        (b"zf_ln", modules::builtin_zf_ln),
        (b"zf_mkdir", modules::builtin_zf_mkdir),
        (b"zf_mv", modules::builtin_zf_mv),
        (b"zf_rm", modules::builtin_zf_rm),
        (b"zf_rmdir", modules::builtin_zf_rmdir),
        (b"zformat", zutil::builtin_zformat),
        (b"zle", zle_comp::builtin_zle),
        (b"zmodload", zmodload::builtin_zmodload),
        (b"zparseopts", zutil::builtin_zparseopts),
        (b"zregexparse", zutil::builtin_zregexparse),
        (b"zstat", modules::builtin_zstat),
        (b"zstyle", zutil::builtin_zstyle),
        (b"zsystem", modules::builtin_zsystem),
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

#[cfg(test)]
mod tests {
    use osh_sys::MockWorld;

    use super::{ALL_BUILTIN_NAMES, SPECIAL_BUILTINS, StaticTable};

    #[test]
    fn builtin_dispatch_table_is_strictly_sorted() {
        let builtins = StaticTable::<MockWorld>::ENTRIES;
        assert!(
            builtins.windows(2).all(|w| w[0].0 < w[1].0),
            "StaticTable::ENTRIES must be strictly sorted for binary search"
        );
        assert!(
            ALL_BUILTIN_NAMES.windows(2).all(|w| w[0] < w[1]),
            "ALL_BUILTIN_NAMES must be strictly sorted"
        );
        assert!(
            SPECIAL_BUILTINS.windows(2).all(|w| w[0] < w[1]),
            "SPECIAL_BUILTINS must be strictly sorted"
        );
        let names: Vec<&[u8]> = builtins.iter().map(|&(k, _)| k).collect();
        assert_eq!(names.as_slice(), ALL_BUILTIN_NAMES);
    }
}
