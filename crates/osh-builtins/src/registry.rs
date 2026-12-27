//! Zero-allocation static sorted `.rodata` builtin registry for `osh-vm`.

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{BuiltinDispatcher, BuiltinLookup, EvalHost, VmError};

use crate::{bash, control, io, modules, private, system, trap, vars, zle_comp, zmodload, zutil};

/// Function pointer signature implemented by every shell builtin.
pub type BuiltinFn<W> = fn(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError>;

/// Sorted static table of POSIX/Zsh special builtins in `.rodata`.
#[rustfmt::skip]
pub(crate) const SPECIAL_BUILTINS: &[&[u8]] = &[
    b".", b":", b"break", b"continue", b"eval", b"exec", b"exit", b"export",
    b"readonly", b"return", b"set", b"shift", b"source", b"trap", b"unset",
];

/// Dialect visibility bitmask for registered shell builtins.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct DialectMask(u8);

impl DialectMask {
    pub(crate) const ALL: Self = Self(0b1111);
    pub(crate) const BASH_AND_ZSH: Self = Self((1 << 0) | (1 << 2));
    pub(crate) const BASH_ONLY: Self = Self(1 << 2);
    pub(crate) const ZSH_ONLY: Self = Self(1 << 0);

    #[inline]
    #[must_use]
    pub(crate) const fn contains(self, dialect: DialectId) -> bool {
        let bit = match dialect {
            DialectId::Zsh => 1 << 0,
            DialectId::Posix => 1 << 1,
            DialectId::Bash => 1 << 2,
        };
        (self.0 & bit) != 0
    }
}

/// Static metadata for one registered shell builtin.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct BuiltinSpec {
    pub(crate) name: &'static [u8],
    pub(crate) dialects: DialectMask,
}

impl BuiltinSpec {
    #[inline]
    #[must_use]
    pub(crate) const fn is_enabled_for(self, dialect: DialectId) -> bool {
        self.dialects.contains(dialect)
    }
}

macro_rules! builtin_mask {
    () => {
        DialectMask::ALL
    };
    ($mask:expr) => {
        $mask
    };
}

macro_rules! define_builtins {
    ($(($name:literal, $handler:path $(, $mask:expr)?)),* $(,)?) => {
        /// Sorted static table of all registered builtin names in `.rodata`.
        pub(crate) const ALL_BUILTIN_NAMES: &[&[u8]] = &[$($name),*];

        /// Sorted static table of registered builtin dialect specifications in `.rodata`.
        pub(crate) const BUILTIN_SPECS: &[BuiltinSpec] = &[
            $(BuiltinSpec {
                name: $name,
                dialects: builtin_mask!($($mask)?),
            }),*
        ];

        fn bash_accepts_double_dash_help(name: &[u8]) -> bool {
            !matches!(
                name,
                b":" | b"[" | b"bind" | b"echo" | b"false" | b"test" | b"true"
            )
        }

        fn lookup_builtin<W: OsWorld>(name: &[u8], dialect: DialectId) -> Option<BuiltinFn<W>> {
            match name {
                $($name if builtin_mask!($($mask)?).contains(dialect) => {
                    if dialect == DialectId::Bash && bash_accepts_double_dash_help($name) {
                        fn wrap<W: OsWorld>(
                            args: &[SmallBytes],
                            state: &mut ShellState,
                            world: &mut W,
                            host: &mut dyn EvalHost<W>,
                        ) -> Result<ExitStatus, VmError> {
                            if let Some(st) =
                                crate::bash_help::try_bash_builtin_help($name, args, state, world)?
                            {
                                return Ok(st);
                            }
                            $handler(args, state, world, host)
                        }
                        Some(wrap::<W>)
                    } else {
                        Some($handler)
                    }
                })*
                _ => None,
            }
        }
    };
}

define_builtins![
    (b"-", system::builtin_precommand_mod, DialectMask::ZSH_ONLY),
    (b".", control::builtin_dot),
    (b":", control::builtin_colon),
    (b"[", control::builtin_bracket),
    (b"alias", control::builtin_alias),
    (b"autoload", system::builtin_autoload, DialectMask::ZSH_ONLY),
    (b"bg", modules::builtin_bg),
    (
        b"bind",
        crate::bash_ext::builtin_bind,
        DialectMask::BASH_ONLY
    ),
    (b"bindkey", zle_comp::builtin_bindkey, DialectMask::ZSH_ONLY),
    (b"break", control::builtin_break),
    (b"builtin", system::builtin_builtin),
    (b"bye", control::builtin_exit, DialectMask::ZSH_ONLY),
    (
        b"caller",
        crate::bash_ext::builtin_caller,
        DialectMask::BASH_ONLY
    ),
    (b"cd", system::builtin_cd),
    (b"chdir", system::builtin_cd, DialectMask::ZSH_ONLY),
    (b"chgrp", modules::builtin_zf_chgrp, DialectMask::ZSH_ONLY),
    (b"chmod", modules::builtin_zf_chmod, DialectMask::ZSH_ONLY),
    (b"chown", modules::builtin_zf_chown, DialectMask::ZSH_ONLY),
    (b"clone", modules::builtin_clone, DialectMask::ZSH_ONLY),
    (b"command", system::builtin_command),
    (
        b"compadd",
        crate::comp::builtin_compadd,
        DialectMask::ZSH_ONLY
    ),
    (
        b"comparguments",
        crate::comp::builtin_comparguments,
        DialectMask::ZSH_ONLY
    ),
    (
        b"compcall",
        zle_comp::builtin_comp_noop_ok,
        DialectMask::ZSH_ONLY
    ),
    (
        b"compctl",
        zle_comp::builtin_comp_noop_ok,
        DialectMask::ZSH_ONLY
    ),
    (b"compdef", zle_comp::builtin_compdef, DialectMask::ZSH_ONLY),
    (
        b"compdescribe",
        crate::comp::builtin_compdescribe,
        DialectMask::ZSH_ONLY
    ),
    (
        b"compfiles",
        crate::comp::builtin_compfiles,
        DialectMask::ZSH_ONLY
    ),
    (
        b"compgen",
        crate::bash_ext::builtin_compgen,
        DialectMask::BASH_ONLY
    ),
    (
        b"compgroups",
        crate::comp::builtin_compgroups,
        DialectMask::ZSH_ONLY
    ),
    (
        b"compinit",
        zle_comp::builtin_compinit,
        DialectMask::ZSH_ONLY
    ),
    (
        b"complete",
        crate::bash_complete::builtin_complete,
        DialectMask::BASH_ONLY
    ),
    (
        b"compopt",
        crate::bash_complete::builtin_compopt,
        DialectMask::BASH_ONLY
    ),
    (
        b"compquote",
        zle_comp::builtin_compquote,
        DialectMask::ZSH_ONLY
    ),
    (
        b"compset",
        crate::comp::builtin_compset,
        DialectMask::ZSH_ONLY
    ),
    (
        b"comptags",
        crate::comp::builtin_comptags,
        DialectMask::ZSH_ONLY
    ),
    (
        b"comptry",
        crate::comp::builtin_comptry,
        DialectMask::ZSH_ONLY
    ),
    (
        b"compvalues",
        crate::comp::builtin_compvalues,
        DialectMask::ZSH_ONLY
    ),
    (b"continue", control::builtin_continue),
    (b"declare", vars::builtin_declare, DialectMask::BASH_AND_ZSH),
    (b"dirs", system::builtin_dirs, DialectMask::BASH_AND_ZSH),
    (b"disable", modules::builtin_disable, DialectMask::ZSH_ONLY),
    (
        b"disown",
        modules::builtin_disown,
        DialectMask::BASH_AND_ZSH
    ),
    (b"echo", io::builtin_echo),
    (b"echotc", modules::builtin_echotc, DialectMask::ZSH_ONLY),
    (b"echoti", modules::builtin_echoti, DialectMask::ZSH_ONLY),
    (b"emulate", vars::builtin_emulate, DialectMask::ZSH_ONLY),
    (
        b"enable",
        modules::builtin_enable,
        DialectMask::BASH_AND_ZSH
    ),
    (b"eval", control::builtin_eval),
    (b"example", zmodload::builtin_example, DialectMask::ZSH_ONLY),
    (b"exec", system::builtin_exec),
    (b"exit", control::builtin_exit),
    (b"export", vars::builtin_export),
    (b"false", control::builtin_false),
    (b"fc", modules::builtin_fc),
    (b"fg", modules::builtin_fg),
    (b"float", vars::builtin_float, DialectMask::ZSH_ONLY),
    (
        b"functions",
        modules::builtin_functions,
        DialectMask::ZSH_ONLY
    ),
    (b"getln", io::builtin_getln, DialectMask::ZSH_ONLY),
    (b"getopts", modules::builtin_getopts),
    (b"hash", system::builtin_hash),
    (
        b"help",
        crate::bash_help::builtin_help,
        DialectMask::BASH_ONLY
    ),
    (
        b"history",
        modules::builtin_history,
        DialectMask::BASH_AND_ZSH
    ),
    (b"integer", vars::builtin_integer, DialectMask::ZSH_ONLY),
    (b"jobs", system::builtin_jobs),
    (b"kill", system::builtin_kill),
    (b"let", control::builtin_let, DialectMask::BASH_AND_ZSH),
    (b"limit", modules::builtin_limit, DialectMask::ZSH_ONLY),
    (b"ln", modules::builtin_zf_ln, DialectMask::ZSH_ONLY),
    (b"local", vars::builtin_local),
    (b"log", modules::builtin_log, DialectMask::ZSH_ONLY),
    (
        b"logout",
        control::builtin_logout,
        DialectMask::BASH_AND_ZSH
    ),
    (b"mapfile", bash::builtin_mapfile, DialectMask::BASH_ONLY),
    (b"mkdir", modules::builtin_zf_mkdir, DialectMask::ZSH_ONLY),
    (b"mv", modules::builtin_zf_mv, DialectMask::ZSH_ONLY),
    (
        b"noglob",
        system::builtin_precommand_mod,
        DialectMask::ZSH_ONLY
    ),
    (
        b"pcre_compile",
        modules::builtin_pcre_compile,
        DialectMask::ZSH_ONLY
    ),
    (
        b"pcre_match",
        modules::builtin_pcre_match,
        DialectMask::ZSH_ONLY
    ),
    (
        b"pcre_study",
        modules::builtin_pcre_study,
        DialectMask::ZSH_ONLY
    ),
    (b"popd", system::builtin_popd, DialectMask::BASH_AND_ZSH),
    (b"print", io::builtin_print, DialectMask::ZSH_ONLY),
    (b"printf", io::builtin_printf),
    (b"private", private::builtin_private, DialectMask::ZSH_ONLY),
    (b"pushd", system::builtin_pushd, DialectMask::BASH_AND_ZSH),
    (b"pushln", io::builtin_pushln, DialectMask::ZSH_ONLY),
    (b"pwd", system::builtin_pwd),
    (b"r", modules::builtin_r, DialectMask::ZSH_ONLY),
    (b"read", io::builtin_read),
    (b"readarray", bash::builtin_mapfile, DialectMask::BASH_ONLY),
    (b"readonly", vars::builtin_readonly),
    (b"rehash", system::builtin_rehash, DialectMask::ZSH_ONLY),
    (b"return", control::builtin_return),
    (b"rm", modules::builtin_zf_rm, DialectMask::ZSH_ONLY),
    (b"rmdir", modules::builtin_zf_rmdir, DialectMask::ZSH_ONLY),
    (b"sched", modules::builtin_sched, DialectMask::ZSH_ONLY),
    (b"set", vars::builtin_set),
    (b"setopt", vars::builtin_setopt, DialectMask::ZSH_ONLY),
    (b"shift", vars::builtin_shift),
    (b"shopt", bash::builtin_shopt, DialectMask::BASH_ONLY),
    (
        b"source",
        control::builtin_source,
        DialectMask::BASH_AND_ZSH
    ),
    (b"stat", modules::builtin_zstat, DialectMask::ZSH_ONLY),
    (
        b"strftime",
        modules::builtin_strftime,
        DialectMask::ZSH_ONLY
    ),
    (
        b"suspend",
        modules::builtin_suspend,
        DialectMask::BASH_AND_ZSH
    ),
    (b"sync", modules::builtin_zf_sync, DialectMask::ZSH_ONLY),
    (
        b"syserror",
        modules::builtin_syserror,
        DialectMask::ZSH_ONLY
    ),
    (b"sysopen", modules::builtin_sysopen, DialectMask::ZSH_ONLY),
    (b"sysread", modules::builtin_sysread, DialectMask::ZSH_ONLY),
    (b"sysseek", modules::builtin_sysseek, DialectMask::ZSH_ONLY),
    (
        b"syswrite",
        modules::builtin_syswrite,
        DialectMask::ZSH_ONLY
    ),
    (b"test", control::builtin_test),
    (b"times", modules::builtin_times),
    (b"trap", trap::builtin_trap),
    (b"true", control::builtin_true),
    (b"ttyctl", modules::builtin_ttyctl, DialectMask::ZSH_ONLY),
    (b"type", system::builtin_type),
    (b"typeset", vars::builtin_typeset, DialectMask::BASH_AND_ZSH),
    (b"ulimit", modules::builtin_ulimit),
    (b"umask", system::builtin_umask),
    (b"unalias", control::builtin_unalias),
    (
        b"unfunction",
        vars::builtin_unfunction,
        DialectMask::ZSH_ONLY
    ),
    (b"unhash", system::builtin_unhash, DialectMask::ZSH_ONLY),
    (b"unlimit", modules::builtin_unlimit, DialectMask::ZSH_ONLY),
    (b"unset", vars::builtin_unset),
    (b"unsetopt", vars::builtin_unsetopt, DialectMask::ZSH_ONLY),
    (b"vared", modules::builtin_vared, DialectMask::ZSH_ONLY),
    (b"wait", system::builtin_wait),
    (b"whence", system::builtin_whence, DialectMask::ZSH_ONLY),
    (b"where", system::builtin_where, DialectMask::ZSH_ONLY),
    (b"which", system::builtin_which, DialectMask::ZSH_ONLY),
    (
        b"zcompile",
        zle_comp::builtin_zcompile,
        DialectMask::ZSH_ONLY
    ),
    (b"zcurses", modules::builtin_zcurses, DialectMask::ZSH_ONLY),
    (
        b"zdelattr",
        modules::builtin_zdelattr,
        DialectMask::ZSH_ONLY
    ),
    (
        b"zf_chgrp",
        modules::builtin_zf_chgrp,
        DialectMask::ZSH_ONLY
    ),
    (
        b"zf_chmod",
        modules::builtin_zf_chmod,
        DialectMask::ZSH_ONLY
    ),
    (
        b"zf_chown",
        modules::builtin_zf_chown,
        DialectMask::ZSH_ONLY
    ),
    (b"zf_ln", modules::builtin_zf_ln, DialectMask::ZSH_ONLY),
    (
        b"zf_mkdir",
        modules::builtin_zf_mkdir,
        DialectMask::ZSH_ONLY
    ),
    (b"zf_mv", modules::builtin_zf_mv, DialectMask::ZSH_ONLY),
    (b"zf_rm", modules::builtin_zf_rm, DialectMask::ZSH_ONLY),
    (
        b"zf_rmdir",
        modules::builtin_zf_rmdir,
        DialectMask::ZSH_ONLY
    ),
    (b"zf_sync", modules::builtin_zf_sync, DialectMask::ZSH_ONLY),
    (b"zformat", zutil::builtin_zformat, DialectMask::ZSH_ONLY),
    (b"zftp", modules::builtin_zftp, DialectMask::ZSH_ONLY),
    (
        b"zgdbmpath",
        modules::builtin_zgdbmpath,
        DialectMask::ZSH_ONLY
    ),
    (
        b"zgetattr",
        modules::builtin_zgetattr,
        DialectMask::ZSH_ONLY
    ),
    (b"zle", zle_comp::builtin_zle, DialectMask::ZSH_ONLY),
    (
        b"zlistattr",
        modules::builtin_zlistattr,
        DialectMask::ZSH_ONLY
    ),
    (
        b"zmodload",
        zmodload::builtin_zmodload,
        DialectMask::ZSH_ONLY
    ),
    (
        b"zparseopts",
        zutil::builtin_zparseopts,
        DialectMask::ZSH_ONLY
    ),
    (b"zprof", modules::builtin_zprof, DialectMask::ZSH_ONLY),
    (b"zpty", modules::builtin_zpty, DialectMask::ZSH_ONLY),
    (
        b"zregexparse",
        zutil::builtin_zregexparse,
        DialectMask::ZSH_ONLY
    ),
    (b"zselect", modules::builtin_zselect, DialectMask::ZSH_ONLY),
    (
        b"zsetattr",
        modules::builtin_zsetattr,
        DialectMask::ZSH_ONLY
    ),
    (b"zsocket", modules::builtin_zsocket, DialectMask::ZSH_ONLY),
    (b"zstat", modules::builtin_zstat, DialectMask::ZSH_ONLY),
    (b"zstyle", zutil::builtin_zstyle, DialectMask::ZSH_ONLY),
    (b"zsystem", modules::builtin_zsystem, DialectMask::ZSH_ONLY),
    (b"ztcp", modules::builtin_ztcp, DialectMask::ZSH_ONLY),
    (b"ztie", modules::builtin_ztie, DialectMask::ZSH_ONLY),
    (b"zuntie", modules::builtin_zuntie, DialectMask::ZSH_ONLY),
];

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

    /// Iterates over all registered builtin names enabled for `dialect`.
    #[inline]
    pub fn builtin_names_for_dialect(dialect: DialectId) -> impl Iterator<Item = &'static [u8]> {
        BUILTIN_SPECS
            .iter()
            .filter(move |spec| spec.is_enabled_for(dialect))
            .map(|spec| spec.name)
    }

    /// Returns `true` when `name` exists in the static builtin table.
    #[inline]
    #[must_use]
    pub fn contains(name: &[u8]) -> bool {
        is_known_builtin(name)
    }

    /// Returns `true` when `name` is a registered builtin enabled for `dialect`.
    #[inline]
    #[must_use]
    pub fn contains_for_dialect(name: &[u8], dialect: DialectId) -> bool {
        is_builtin_for_dialect(name, dialect)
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

/// Returns `true` if `name` is a registered builtin enabled for `dialect`.
#[inline]
#[must_use]
pub(crate) fn is_builtin_for_dialect(name: &[u8], dialect: DialectId) -> bool {
    BUILTIN_SPECS
        .binary_search_by_key(&name, |spec| spec.name)
        .is_ok_and(|idx| BUILTIN_SPECS[idx].is_enabled_for(dialect))
}

/// Returns `true` if `name` is a static builtin for `dialect` or a Bash dynamic loadable on `world`.
#[inline]
#[must_use]
pub(crate) fn is_builtin_for_world<W: OsWorld>(name: &[u8], dialect: DialectId, world: &W) -> bool {
    is_builtin_for_dialect(name, dialect)
        || (dialect == DialectId::Bash && world.has_loaded_builtin(name))
}

/// Dispatches builtin `name` via the static table generated by `define_builtins!`.
pub(crate) fn dispatch_builtin<W: OsWorld>(
    name: &[u8],
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    match lookup_builtin::<W>(name, state.core.options.dialect) {
        Some(handler) => handler(args, state, world, host),
        None if state.core.options.dialect == DialectId::Bash && world.has_loaded_builtin(name) => {
            crate::bash_enable::run_loaded_builtin(name, args, state, world)
        }
        None => Err(VmError::Runtime(format!(
            "unknown builtin: {}",
            String::from_utf8_lossy(name)
        ))),
    }
}

impl<W: OsWorld> BuiltinDispatcher<W> for BuiltinRegistry {
    #[inline]
    fn is_builtin(&self, name: &[u8], dialect: DialectId) -> bool {
        is_builtin_for_dialect(name, dialect)
    }

    #[inline]
    fn is_special_builtin(&self, name: &[u8], dialect: DialectId) -> bool {
        is_builtin_for_dialect(name, dialect) && SPECIAL_BUILTINS.binary_search(&name).is_ok()
    }

    #[inline]
    fn resolve_builtin(&self, name: &[u8], dialect: DialectId) -> BuiltinLookup<W> {
        match lookup_builtin::<W>(name, dialect) {
            Some(handler) => BuiltinLookup::Found(handler),
            None => BuiltinLookup::NotFound,
        }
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
mod tests {
    use osh_core::DialectId;
    use osh_sys::MockWorld;

    use super::{
        ALL_BUILTIN_NAMES, BUILTIN_SPECS, SPECIAL_BUILTINS, is_builtin_for_dialect, lookup_builtin,
    };

    #[test]
    fn builtin_dispatch_table_is_strictly_sorted() {
        assert!(ALL_BUILTIN_NAMES.windows(2).all(|w| w[0] < w[1]));
        assert!(BUILTIN_SPECS.windows(2).all(|w| w[0].name < w[1].name));
        assert!(SPECIAL_BUILTINS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(BUILTIN_SPECS.len(), ALL_BUILTIN_NAMES.len());
        for spec in BUILTIN_SPECS {
            for dialect in [DialectId::Zsh, DialectId::Bash, DialectId::Posix] {
                assert_eq!(
                    lookup_builtin::<MockWorld>(spec.name, dialect).is_some(),
                    spec.is_enabled_for(dialect)
                );
            }
        }
    }

    #[test]
    fn bash_runs_the_stat_of_the_system() {
        for &name in &[b"stat".as_slice(), b"print", b"which", b"rehash"] {
            assert!(is_builtin_for_dialect(name, DialectId::Zsh));
            assert!(!is_builtin_for_dialect(name, DialectId::Bash));
        }
    }

    #[test]
    fn bash_only_builtins_do_not_leak_into_zsh_or_posix() {
        for &name in &[b"shopt".as_slice(), b"mapfile", b"readarray"] {
            assert!(is_builtin_for_dialect(name, DialectId::Bash));
            assert!(!is_builtin_for_dialect(name, DialectId::Zsh));
            assert!(!is_builtin_for_dialect(name, DialectId::Posix));
            assert!(lookup_builtin::<MockWorld>(name, DialectId::Bash).is_some());
            assert!(lookup_builtin::<MockWorld>(name, DialectId::Zsh).is_none());
            assert!(lookup_builtin::<MockWorld>(name, DialectId::Posix).is_none());
        }
    }
}
