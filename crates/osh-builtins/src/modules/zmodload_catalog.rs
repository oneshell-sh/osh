//! Static `.rodata` catalog of standard Zsh 5.9 modules and their exposed features.

use osh_state::zsh_tables::{ModuleFeature, ModuleFeatureKind};

/// Static module descriptor matching Zsh 5.9's feature declarations.
pub(crate) struct ModuleCatalogEntry {
    pub name: &'static str,
    /// `None` means the module does not support `-F` features (e.g. `zsh/main`).
    pub features: Option<&'static [&'static str]>,
    /// Whether all features are implicitly registered as default autoloads at startup.
    pub default_autoload: bool,
}

#[rustfmt::skip]
const PARAMETER_FEATURES: &[&str] = &[
    "p:aliases", "p:builtins", "p:commands", "p:dirstack", "p:dis_aliases", "p:dis_builtins",
    "p:dis_functions", "p:dis_functions_source", "p:dis_galiases", "p:dis_patchars",
    "p:dis_reswords", "p:dis_saliases", "p:funcfiletrace", "p:funcsourcetrace", "p:funcstack",
    "p:functions", "p:functions_source", "p:functrace", "p:galiases", "p:history",
    "p:historywords", "p:jobdirs", "p:jobstates", "p:jobtexts", "p:modules", "p:nameddirs",
    "p:options", "p:parameters", "p:patchars", "p:reswords", "p:saliases", "p:userdirs",
    "p:usergroups",
];

#[rustfmt::skip]
const FILES_FEATURES: &[&str] = &[
    "b:chgrp", "b:chmod", "b:chown", "b:ln", "b:mkdir", "b:mv", "b:rm", "b:rmdir", "b:sync",
    "b:zf_chgrp", "b:zf_chmod", "b:zf_chown", "b:zf_ln", "b:zf_mkdir", "b:zf_mv", "b:zf_rm",
    "b:zf_rmdir", "b:zf_sync",
];

#[rustfmt::skip]
const MATHFUNC_FEATURES: &[&str] = &[
    "f:abs", "f:acos", "f:acosh", "f:asin", "f:asinh", "f:atan", "f:atanh", "f:cbrt", "f:ceil",
    "f:copysign", "f:cos", "f:cosh", "f:erf", "f:erfc", "f:exp", "f:expm1", "f:fabs", "f:float",
    "f:floor", "f:fmod", "f:gamma", "f:hypot", "f:ilogb", "f:int", "f:j0", "f:j1", "f:jn",
    "f:ldexp", "f:lgamma", "f:log", "f:log10", "f:log1p", "f:log2", "f:logb", "f:nextafter",
    "f:rand48", "f:rint", "f:scalb", "f:signgam", "f:sin", "f:sinh", "f:sqrt", "f:tan", "f:tanh",
    "f:y0", "f:y1", "f:yn",
];

#[rustfmt::skip]
const SYSTEM_FEATURES: &[&str] = &[
    "b:syserror", "b:sysread", "b:syswrite", "b:sysopen", "b:sysseek", "b:zsystem", "f:systell",
    "p:errnos", "p:sysparams",
];

#[rustfmt::skip]
const COMPUTIL_FEATURES: &[&str] = &[
    "b:comparguments", "b:compdescribe", "b:compfiles", "b:compgroups", "b:compquote",
    "b:comptags", "b:comptry", "b:compvalues",
];

macro_rules! catalog {
    ($(($name:literal, $feats:expr, $auto:expr)),* $(,)?) => {
        &[$(ModuleCatalogEntry { name: $name, features: $feats, default_autoload: $auto }),*]
    };
}

/// Sorted `.rodata` catalog of standard Zsh 5.9 modules.
#[rustfmt::skip]
pub(crate) const MODULE_CATALOG: &[ModuleCatalogEntry] = catalog![
    ("zsh/attr", Some(&["b:zgetattr", "b:zsetattr", "b:zdelattr", "b:zlistattr"]), false),
    ("zsh/cap", Some(&[]), false),
    ("zsh/clone", Some(&["b:clone"]), false),
    ("zsh/compctl", Some(&["b:compcall", "b:compctl"]), false),
    ("zsh/complete", Some(&["b:compadd", "b:compset"]), false),
    ("zsh/complist", Some(&[]), false),
    ("zsh/computil", Some(COMPUTIL_FEATURES), false),
    ("zsh/curses", Some(&["b:zcurses", "p:zcurses_colors", "p:zcurses_attrs", "p:zcurses_keycodes", "p:zcurses_windows", "p:ZCURSES_COLORS", "p:ZCURSES_COLOR_PAIRS"]), false),
    ("zsh/datetime", Some(&["b:strftime", "p:EPOCHSECONDS", "p:EPOCHREALTIME", "p:epochtime"]), false),
    ("zsh/db/gdbm", Some(&["b:ztie", "b:zuntie", "b:zgdbmpath", "p:zgdbm_tied"]), false),
    ("zsh/deltochar", Some(&[]), false),
    ("zsh/example", Some(&["b:example", "c:len", "C:ex", "p:exint", "p:exstr", "p:exarr", "f:sum", "f:length"]), false),
    ("zsh/files", Some(FILES_FEATURES), false),
    ("zsh/langinfo", Some(&["p:langinfo"]), false),
    ("zsh/main", None, false),
    ("zsh/mapfile", Some(&["p:mapfile"]), false),
    ("zsh/mathfunc", Some(MATHFUNC_FEATURES), false),
    ("zsh/nearcolor", Some(&[]), false),
    ("zsh/net/socket", Some(&["b:zsocket"]), false),
    ("zsh/net/tcp", Some(&["b:ztcp"]), false),
    ("zsh/newuser", Some(&[]), false),
    ("zsh/param/private", Some(&["b:private"]), true),
    ("zsh/parameter", Some(PARAMETER_FEATURES), true),
    ("zsh/pcre", Some(&["b:pcre_compile", "b:pcre_study", "b:pcre_match", "C:pcre-match"]), false),
    ("zsh/regex", Some(&["C:regex-match"]), false),
    ("zsh/rlimits", Some(&["b:limit", "b:ulimit", "b:unlimit"]), false),
    ("zsh/sched", Some(&["b:sched", "p:zsh_scheduled_events"]), true),
    ("zsh/stat", Some(&["b:stat", "b:zstat"]), false),
    ("zsh/system", Some(SYSTEM_FEATURES), false),
    ("zsh/termcap", Some(&["b:echotc", "p:termcap"]), true),
    ("zsh/terminfo", Some(&["b:echoti", "p:terminfo"]), true),
    ("zsh/watch", Some(&["b:log", "p:WATCH", "p:watch"]), true),
    ("zsh/zftp", Some(&["b:zftp"]), false),
    ("zsh/zle", Some(&["b:bindkey", "b:vared", "b:zle"]), false),
    ("zsh/zleparameter", Some(&["p:keymaps", "p:widgets"]), false),
    ("zsh/zprof", Some(&["b:zprof"]), false),
    ("zsh/zpty", Some(&["b:zpty"]), false),
    ("zsh/zselect", Some(&["b:zselect"]), false),
    ("zsh/zutil", Some(&["b:zformat", "b:zparseopts", "b:zregexparse", "b:zstyle"]), false),
];

/// Looks up a standard module in [`MODULE_CATALOG`] via binary search.
#[must_use]
pub(crate) fn lookup_module(name: &[u8]) -> Option<&'static ModuleCatalogEntry> {
    let idx = MODULE_CATALOG
        .binary_search_by(|e| e.name.as_bytes().cmp(name))
        .ok()?;
    Some(&MODULE_CATALOG[idx])
}

/// Converts a static feature list (`&["b:strftime", ...]`) into typed [`ModuleFeature`] values.
#[must_use]
pub(crate) fn catalog_features(entry: &ModuleCatalogEntry) -> Option<Vec<ModuleFeature>> {
    Some(
        entry
            .features?
            .iter()
            .filter_map(|s| ModuleFeature::parse_spec(s.as_bytes()).map(|(_, f)| f))
            .collect(),
    )
}

/// Standard POSIX errno names populated by `zsh/system`'s `p:errnos` parameter.
pub(crate) const POSIX_ERRNOS: &[&str] = &[
    "EPERM", "ENOENT", "ESRCH", "EINTR", "EIO", "ENXIO", "E2BIG", "ENOEXEC", "EBADF", "ECHILD",
    "EAGAIN", "ENOMEM", "EACCES", "EFAULT", "ENOTBLK", "EBUSY", "EEXIST", "EXDEV", "ENODEV",
    "ENOTDIR", "EISDIR", "EINVAL", "ENFILE", "EMFILE", "ENOTTY", "ETXTBSY", "EFBIG", "ENOSPC",
    "ESPIPE", "EROFS", "EMLINK", "EPIPE", "EDOM", "ERANGE",
];

/// Returns `true` for parameter features backed by `osh-vm` lazy evaluators rather than scope slots.
#[must_use]
pub(crate) fn is_vm_lazy_param(name: &[u8]) -> bool {
    matches!(
        name,
        b"EPOCHSECONDS"
            | b"EPOCHREALTIME"
            | b"epochtime"
            | b"termcap"
            | b"terminfo"
            | b"widgets"
            | b"keymaps"
            | b"ZCURSES_COLORS"
            | b"ZCURSES_COLOR_PAIRS"
            | b"zcurses_attrs"
            | b"zcurses_colors"
            | b"zcurses_keycodes"
            | b"zcurses_windows"
            | b"zgdbm_tied"
    ) || PARAMETER_FEATURES
        .iter()
        .any(|f| f.as_bytes().strip_prefix(b"p:") == Some(name))
}

/// Standard Zsh 5.9 default module dependencies printed by `zmodload -d` / `zmodload -Ld`.
pub(crate) const DEFAULT_MODDEPS: &[(&str, &[&str])] = &[
    ("zsh/compctl", &["zsh/complete", "zsh/zle"]),
    ("zsh/complete", &["zsh/zle"]),
    ("zsh/complist", &["zsh/complete", "zsh/zle"]),
    ("zsh/computil", &["zsh/complete", "zsh/zle"]),
    ("zsh/zftp", &["zsh/net/tcp"]),
    ("zsh/zleparameter", &["zsh/zle"]),
];

/// Returns `false` for catalog modules that are unimplemented stubs.
#[must_use]
pub(crate) fn is_module_available(_name: &[u8]) -> bool {
    true
}

/// Human-readable kind label matching Zsh `zmodload -ub/-uc/-up/-uf` error messages.
#[must_use]
pub(crate) const fn feature_kind_error_label(kind: ModuleFeatureKind) -> &'static str {
    match kind {
        ModuleFeatureKind::Builtin => "builtin",
        ModuleFeatureKind::Condition | ModuleFeatureKind::InfixCond => "condition",
        ModuleFeatureKind::Param => "parameter",
        ModuleFeatureKind::MathFunc => "math function",
    }
}
