use osh_core::SmallBytes;
use rustc_hash::{FxHashMap, FxHashSet};

/// Kind of feature exposed by a Zsh module (`zmodload -F`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub enum ModuleFeatureKind {
    Builtin,
    Condition,
    InfixCond,
    Param,
    MathFunc,
}

impl ModuleFeatureKind {
    #[inline]
    #[must_use]
    pub const fn prefix_byte(self) -> u8 {
        match self {
            Self::Builtin => b'b',
            Self::Condition => b'c',
            Self::InfixCond => b'C',
            Self::Param => b'p',
            Self::MathFunc => b'f',
        }
    }

    #[inline]
    #[must_use]
    pub const fn from_prefix_byte(b: u8) -> Option<Self> {
        match b {
            b'b' => Some(Self::Builtin),
            b'c' => Some(Self::Condition),
            b'C' => Some(Self::InfixCond),
            b'p' => Some(Self::Param),
            b'f' => Some(Self::MathFunc),
            _ => None,
        }
    }
}

/// Typed identifier of a single Zsh module feature (e.g. `b:strftime`, `p:EPOCHSECONDS`).
#[derive(Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
pub struct ModuleFeature {
    pub kind: ModuleFeatureKind,
    pub name: SmallBytes,
}

impl ModuleFeature {
    #[must_use]
    pub fn new(kind: ModuleFeatureKind, name: impl Into<SmallBytes>) -> Self {
        Self {
            kind,
            name: name.into(),
        }
    }

    /// Parses `[+-]<kind>:<name>` into `(explicit_enable, ModuleFeature)`.
    #[must_use]
    pub fn parse_spec(raw: &[u8]) -> Option<(Option<bool>, Self)> {
        let (enable, rest) = if let Some(r) = raw.strip_prefix(b"+") {
            (Some(true), r)
        } else if let Some(r) = raw.strip_prefix(b"-") {
            (Some(false), r)
        } else {
            (None, raw)
        };
        if rest.len() < 3 || rest[1] != b':' {
            return None;
        }
        let kind = ModuleFeatureKind::from_prefix_byte(rest[0])?;
        Some((enable, Self::new(kind, SmallBytes::from_slice(&rest[2..]))))
    }

    #[must_use]
    pub fn format_spec(&self) -> SmallBytes {
        let mut buf = Vec::with_capacity(2 + self.name.len());
        buf.push(self.kind.prefix_byte());
        buf.push(b':');
        buf.extend_from_slice(self.name.as_bytes());
        SmallBytes::from(buf)
    }
}

/// Per-shell module feature enablement, feature autoloads, aliases, and dependency graph.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct ModuleFeatureRegistry {
    enabled: FxHashMap<SmallBytes, Vec<ModuleFeature>>,
    autoloads: FxHashMap<SmallBytes, Vec<(ModuleFeature, bool)>>,
    legacy_autoloads: FxHashMap<ModuleFeature, SmallBytes>,
    aliases: FxHashMap<SmallBytes, SmallBytes>,
    deps: FxHashMap<SmallBytes, Vec<SmallBytes>>,
    main_unloaded: bool,
    custom_autoload_mods: FxHashSet<SmallBytes>,
}

impl ModuleFeatureRegistry {
    #[inline]
    #[must_use]
    pub const fn is_main_loaded(&self) -> bool {
        !self.main_unloaded
    }

    #[inline]
    pub fn set_main_unloaded(&mut self, unloaded: bool) {
        self.main_unloaded = unloaded;
    }

    /// Resolves a module alias chain (bounded against cycles).
    #[must_use]
    pub fn resolve_alias<'a>(&'a self, name: &'a [u8]) -> &'a [u8] {
        let mut cur = name;
        for _ in 0..16 {
            let Some(next) = self.aliases.get(cur) else {
                break;
            };
            cur = next.as_bytes();
        }
        cur
    }

    pub fn set_alias(&mut self, alias: SmallBytes, target: SmallBytes) {
        self.aliases.insert(alias, target);
    }

    pub fn remove_alias(&mut self, alias: &[u8]) -> Option<SmallBytes> {
        self.aliases.remove(alias)
    }

    pub fn aliases(&self) -> impl Iterator<Item = (&SmallBytes, &SmallBytes)> {
        self.aliases.iter()
    }

    pub fn set_enabled_features(&mut self, module: SmallBytes, features: Vec<ModuleFeature>) {
        self.enabled.insert(module, features);
    }

    #[must_use]
    pub fn enabled_features(&self, module: &[u8]) -> Option<&[ModuleFeature]> {
        self.enabled.get(module).map(Vec::as_slice)
    }

    pub fn clear_enabled_features(&mut self, module: &[u8]) {
        self.enabled.remove(module);
    }

    pub fn set_autoload_feature(&mut self, module: SmallBytes, feat: ModuleFeature, enable: bool) {
        self.custom_autoload_mods.insert(module.clone());
        let list = self.autoloads.entry(module).or_default();
        if let Some(slot) = list.iter_mut().find(|(f, _)| *f == feat) {
            slot.1 = enable;
        } else {
            list.push((feat, enable));
        }
    }

    pub fn remove_autoload_feature(&mut self, module: &[u8], feat: &ModuleFeature) -> bool {
        let Some(list) = self.autoloads.get_mut(module) else {
            return false;
        };
        let before = list.len();
        list.retain(|(f, _)| f != feat);
        let removed = list.len() != before;
        if list.is_empty() {
            self.autoloads.remove(module);
        }
        removed
    }

    #[must_use]
    pub fn autoload_features(&self, module: &[u8]) -> Option<&[(ModuleFeature, bool)]> {
        self.autoloads.get(module).map(Vec::as_slice)
    }

    #[must_use]
    pub fn has_custom_autoloads(&self, module: &[u8]) -> bool {
        self.custom_autoload_mods.contains(module)
    }

    /// Returns `true` when any module feature autoload rule is registered.
    #[inline]
    #[must_use]
    pub fn has_any_autoloads(&self) -> bool {
        !self.autoloads.is_empty() || !self.legacy_autoloads.is_empty()
    }

    pub fn all_autoload_features(
        &self,
    ) -> impl Iterator<Item = (&SmallBytes, &[(ModuleFeature, bool)])> {
        self.autoloads.iter().map(|(m, v)| (m, v.as_slice()))
    }

    pub fn add_legacy_autoload(&mut self, feat: ModuleFeature, module: SmallBytes) {
        self.legacy_autoloads.insert(feat, module);
    }

    pub fn remove_legacy_autoload(&mut self, feat: &ModuleFeature) -> Option<SmallBytes> {
        self.legacy_autoloads.remove(feat)
    }

    pub fn legacy_autoloads(&self) -> impl Iterator<Item = (&ModuleFeature, &SmallBytes)> {
        self.legacy_autoloads.iter()
    }

    pub fn add_deps(&mut self, module: SmallBytes, new_deps: &[SmallBytes]) {
        let entry = self.deps.entry(module).or_default();
        for d in new_deps {
            if !entry.contains(d) {
                entry.push(d.clone());
            }
        }
    }

    pub fn remove_deps(&mut self, module: &[u8], remove_deps: &[SmallBytes]) {
        if remove_deps.is_empty() {
            self.deps.remove(module);
            return;
        }
        if let Some(list) = self.deps.get_mut(module) {
            list.retain(|d| !remove_deps.contains(d));
            if list.is_empty() {
                self.deps.remove(module);
            }
        }
    }

    pub fn all_deps(&self) -> impl Iterator<Item = (&SmallBytes, &[SmallBytes])> {
        self.deps.iter().map(|(m, v)| (m, v.as_slice()))
    }
}

/// Returns `(owning_module, default_autoload)` for builtins owned by loadable Zsh modules.
///
/// Core `zsh/main` builtins return `None` (always enabled unless explicitly disabled).
#[must_use]
pub(crate) fn module_for_builtin(name: &[u8]) -> Option<(&'static [u8], bool)> {
    match name {
        b"strftime" => Some((b"zsh/datetime", false)),
        b"stat" | b"zstat" => Some((b"zsh/stat", false)),
        b"syserror" | b"sysread" | b"syswrite" | b"sysopen" | b"sysseek" | b"zsystem" => {
            Some((b"zsh/system", false))
        }
        b"zformat" | b"zparseopts" | b"zregexparse" | b"zstyle" => Some((b"zsh/zutil", true)),
        b"private" => Some((b"zsh/param/private", true)),
        b"chgrp" | b"chmod" | b"chown" | b"ln" | b"mkdir" | b"mv" | b"rm" | b"rmdir" | b"sync"
        | b"zf_chgrp" | b"zf_chmod" | b"zf_chown" | b"zf_ln" | b"zf_mkdir" | b"zf_mv"
        | b"zf_rm" | b"zf_rmdir" | b"zf_sync" => Some((b"zsh/files", false)),
        b"pcre_compile" | b"pcre_study" | b"pcre_match" => Some((b"zsh/pcre", false)),
        b"zftp" => Some((b"zsh/zftp", false)),
        b"example" => Some((b"zsh/example", false)),
        b"zpty" => Some((b"zsh/zpty", false)),
        b"zselect" => Some((b"zsh/zselect", false)),
        b"sched" => Some((b"zsh/sched", true)),
        b"zprof" => Some((b"zsh/zprof", false)),
        b"log" => Some((b"zsh/watch", true)),
        b"zgetattr" | b"zsetattr" | b"zdelattr" | b"zlistattr" => Some((b"zsh/attr", false)),
        b"clone" => Some((b"zsh/clone", false)),
        b"ztcp" => Some((b"zsh/net/tcp", false)),
        b"zsocket" => Some((b"zsh/net/socket", false)),
        b"zcurses" => Some((b"zsh/curses", false)),
        b"ztie" | b"zuntie" | b"zgdbmpath" => Some((b"zsh/db/gdbm", false)),
        _ => None,
    }
}

/// Returns `(owning_module, default_autoload)` for special parameters owned by loadable Zsh modules.
#[must_use]
pub(crate) fn module_for_param(name: &[u8]) -> Option<(&'static [u8], bool)> {
    match name {
        b"EPOCHSECONDS" | b"EPOCHREALTIME" | b"epochtime" => Some((b"zsh/datetime", false)),
        b"errnos" | b"sysparams" => Some((b"zsh/system", false)),
        b"mapfile" => Some((b"zsh/mapfile", false)),
        b"langinfo" => Some((b"zsh/langinfo", false)),
        b"termcap" => Some((b"zsh/termcap", true)),
        b"terminfo" => Some((b"zsh/terminfo", true)),
        b"widgets" | b"keymaps" => Some((b"zsh/zleparameter", true)),
        b"zsh_scheduled_events" => Some((b"zsh/sched", true)),
        b"WATCH" | b"watch" => Some((b"zsh/watch", true)),
        b"ZCURSES_COLORS"
        | b"ZCURSES_COLOR_PAIRS"
        | b"zcurses_attrs"
        | b"zcurses_colors"
        | b"zcurses_keycodes"
        | b"zcurses_windows" => Some((b"zsh/curses", false)),
        b"zgdbm_tied" => Some((b"zsh/db/gdbm", false)),
        b"aliases"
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
        | b"usergroups" => Some((b"zsh/parameter", true)),
        _ => None,
    }
}
