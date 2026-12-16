//! Static `.rodata` catalog of standard Zsh 5.9 modules and their exposed features.

use osh_core::SmallBytes;
use osh_state::zsh_ext::{ModuleFeature, ModuleFeatureKind};

/// Static module descriptor matching Zsh 5.9's feature declarations.
pub(crate) struct ModuleCatalogEntry {
    pub name: &'static str,
    /// `None` means the module does not support `-F` features (e.g. `zsh/main`).
    pub features: Option<&'static [&'static str]>,
    /// Whether all features are implicitly registered as default autoloads at startup.
    pub default_autoload: bool,
}

const DATETIME_FEATURES: &[&str] = &[
    "b:strftime",
    "p:EPOCHSECONDS",
    "p:EPOCHREALTIME",
    "p:epochtime",
];

const SYSTEM_FEATURES: &[&str] = &[
    "b:syserror",
    "b:sysread",
    "b:syswrite",
    "b:sysopen",
    "b:sysseek",
    "b:zsystem",
    "f:systell",
    "p:errnos",
    "p:sysparams",
];

const PARAMETER_FEATURES: &[&str] = &[
    "p:aliases",
    "p:builtins",
    "p:commands",
    "p:dirstack",
    "p:dis_aliases",
    "p:dis_builtins",
    "p:dis_functions",
    "p:dis_functions_source",
    "p:dis_galiases",
    "p:dis_patchars",
    "p:dis_reswords",
    "p:dis_saliases",
    "p:funcfiletrace",
    "p:funcsourcetrace",
    "p:funcstack",
    "p:functions",
    "p:functions_source",
    "p:functrace",
    "p:galiases",
    "p:history",
    "p:historywords",
    "p:jobdirs",
    "p:jobstates",
    "p:jobtexts",
    "p:modules",
    "p:nameddirs",
    "p:options",
    "p:parameters",
    "p:patchars",
    "p:reswords",
    "p:saliases",
    "p:userdirs",
    "p:usergroups",
];

const ZUTIL_FEATURES: &[&str] = &["b:zformat", "b:zparseopts", "b:zregexparse", "b:zstyle"];

const STAT_FEATURES: &[&str] = &["b:stat", "b:zstat"];

const FILES_FEATURES: &[&str] = &[
    "b:chgrp",
    "b:chmod",
    "b:chown",
    "b:ln",
    "b:mkdir",
    "b:mv",
    "b:rm",
    "b:rmdir",
    "b:sync",
    "b:zf_chgrp",
    "b:zf_chmod",
    "b:zf_chown",
    "b:zf_ln",
    "b:zf_mkdir",
    "b:zf_mv",
    "b:zf_rm",
    "b:zf_rmdir",
    "b:zf_sync",
];

const PRIVATE_FEATURES: &[&str] = &["b:private"];

const MATHFUNC_FEATURES: &[&str] = &[
    "f:abs",
    "f:acos",
    "f:acosh",
    "f:asin",
    "f:asinh",
    "f:atan",
    "f:atanh",
    "f:cbrt",
    "f:ceil",
    "f:copysign",
    "f:cos",
    "f:cosh",
    "f:erf",
    "f:erfc",
    "f:exp",
    "f:expm1",
    "f:fabs",
    "f:float",
    "f:floor",
    "f:fmod",
    "f:gamma",
    "f:hypot",
    "f:ilogb",
    "f:int",
    "f:j0",
    "f:j1",
    "f:jn",
    "f:ldexp",
    "f:lgamma",
    "f:log",
    "f:log10",
    "f:log1p",
    "f:log2",
    "f:logb",
    "f:nextafter",
    "f:rand48",
    "f:rint",
    "f:scalb",
    "f:signgam",
    "f:sin",
    "f:sinh",
    "f:sqrt",
    "f:tan",
    "f:tanh",
    "f:y0",
    "f:y1",
    "f:yn",
];

const PCRE_FEATURES: &[&str] = &[
    "b:pcre_compile",
    "b:pcre_study",
    "b:pcre_match",
    "C:pcre-match",
];
const REGEX_FEATURES: &[&str] = &["C:regex-match"];
const ZFTP_FEATURES: &[&str] = &["b:zftp"];
const MAPFILE_FEATURES: &[&str] = &["p:mapfile"];
const ZPTY_FEATURES: &[&str] = &["b:zpty"];
const ZSELECT_FEATURES: &[&str] = &["b:zselect"];
const ZLE_FEATURES: &[&str] = &["b:bindkey", "b:vared", "b:zle"];
const COMPLETE_FEATURES: &[&str] = &["b:compadd", "b:compset"];
const COMPUTIL_FEATURES: &[&str] = &[
    "b:comparguments",
    "b:compdescribe",
    "b:compfiles",
    "b:compgroups",
    "b:compquote",
    "b:comptags",
    "b:comptry",
    "b:compvalues",
];
const EXAMPLE_FEATURES: &[&str] = &[
    "b:example",
    "c:ex",
    "C:ex",
    "p:exint",
    "p:exstr",
    "p:exarr",
    "f:sum",
];
const EMPTY_FEATURES: &[&str] = &[];

/// Sorted `.rodata` catalog of standard Zsh 5.9 modules.
pub(crate) const MODULE_CATALOG: &[ModuleCatalogEntry] = &[
    ModuleCatalogEntry {
        name: "zsh/attr",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/cap",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/clone",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/compctl",
        features: Some(&["b:compctl"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/complete",
        features: Some(COMPLETE_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/complist",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/computil",
        features: Some(COMPUTIL_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/curses",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/datetime",
        features: Some(DATETIME_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/db/gdbm",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/deltochar",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/example",
        features: Some(EXAMPLE_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/files",
        features: Some(FILES_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/langinfo",
        features: Some(&["p:langinfo"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/main",
        features: None,
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/mapfile",
        features: Some(MAPFILE_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/mathfunc",
        features: Some(MATHFUNC_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/nearcolor",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/net/socket",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/net/tcp",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/newuser",
        features: Some(EMPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/param/private",
        features: Some(PRIVATE_FEATURES),
        default_autoload: true,
    },
    ModuleCatalogEntry {
        name: "zsh/parameter",
        features: Some(PARAMETER_FEATURES),
        default_autoload: true,
    },
    ModuleCatalogEntry {
        name: "zsh/pcre",
        features: Some(PCRE_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/regex",
        features: Some(REGEX_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/rlimits",
        features: Some(&["b:limit", "b:ulimit", "b:unlimit"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/sched",
        features: Some(&["b:sched"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/stat",
        features: Some(STAT_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/system",
        features: Some(SYSTEM_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/termcap",
        features: Some(&["b:echotc", "p:termcap"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/terminfo",
        features: Some(&["b:echoti", "p:terminfo"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/watch",
        features: Some(&["b:log"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/zftp",
        features: Some(ZFTP_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/zle",
        features: Some(ZLE_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/zleparameter",
        features: Some(&["p:keymaps", "p:widgets"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/zprof",
        features: Some(&["b:zprof"]),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/zpty",
        features: Some(ZPTY_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/zselect",
        features: Some(ZSELECT_FEATURES),
        default_autoload: false,
    },
    ModuleCatalogEntry {
        name: "zsh/zutil",
        features: Some(ZUTIL_FEATURES),
        default_autoload: false,
    },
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
    let raw = entry.features?;
    Some(
        raw.iter()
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
            | b"aliases"
            | b"builtins"
            | b"commands"
            | b"dirstack"
            | b"dis_aliases"
            | b"dis_builtins"
            | b"dis_functions"
            | b"dis_functions_source"
            | b"dis_galiases"
            | b"dis_patchars"
            | b"dis_reswords"
            | b"dis_saliases"
            | b"funcfiletrace"
            | b"funcsourcetrace"
            | b"funcstack"
            | b"functions"
            | b"functions_source"
            | b"functrace"
            | b"galiases"
            | b"history"
            | b"historywords"
            | b"jobdirs"
            | b"jobstates"
            | b"jobtexts"
            | b"modules"
            | b"nameddirs"
            | b"options"
            | b"parameters"
            | b"patchars"
            | b"reswords"
            | b"saliases"
            | b"userdirs"
            | b"usergroups"
            | b"widgets"
            | b"keymaps"
    )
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

/// Canonicalizes a bare module name (without `/`) by prefixing `zsh/`.
#[must_use]
pub(crate) fn canonicalize_module_name(raw: &[u8]) -> SmallBytes {
    if raw.contains(&b'/') {
        SmallBytes::from_slice(raw)
    } else {
        let mut full = Vec::with_capacity(4 + raw.len());
        full.extend_from_slice(b"zsh/");
        full.extend_from_slice(raw);
        SmallBytes::from(full)
    }
}
