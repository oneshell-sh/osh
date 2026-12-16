use osh_core::{SmallBytes, Symbol};
use rustc_hash::{FxHashMap, FxHashSet};

pub use crate::zsh_zle::{KeymapTable, WidgetKind, WidgetTable};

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

/// Options recorded by `autoload` for a lazy-loaded shell function (`autoload -Uz`, `-Xk`, etc.).
#[derive(Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct AutoloadSpec {
    pub unaliased: bool,
    pub zsh_style: bool,
    pub ksh_style: bool,
    pub silent: bool,
    pub explicit_path: Option<SmallBytes>,
    pub resolve_default_fpath: bool,
}

/// User-defined Zsh math function registered via `functions -M [-s] name [min [max [shellfunc]]]`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct MathFuncSpec {
    pub min_args: u32,
    pub max_args: Option<u32>,
    pub shell_func: SmallBytes,
    pub string_arg: bool,
}

/// Registry of functions marked for lazy autoloading via `autoload`.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct AutoloadTable {
    entries: FxHashMap<Symbol, AutoloadSpec>,
    /// Per-shell `zmodload` feature, autoload, alias, and dependency registry.
    pub module_features: ModuleFeatureRegistry,
}

impl AutoloadTable {
    /// Creates an empty autoload table with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `name` for autoloading with `spec`, returning any previous specification.
    pub fn register(&mut self, name: Symbol, spec: AutoloadSpec) -> Option<AutoloadSpec> {
        self.entries.insert(name, spec)
    }

    /// Looks up the autoload specification for `name`.
    #[inline]
    #[must_use]
    pub fn get(&self, name: Symbol) -> Option<&AutoloadSpec> {
        self.entries.get(&name)
    }

    /// Removes `name` from the autoload table (for example after loading or `unfunction`).
    pub fn remove(&mut self, name: Symbol) -> Option<AutoloadSpec> {
        self.entries.remove(&name)
    }

    /// Returns `true` if `name` is registered for autoloading.
    #[inline]
    #[must_use]
    pub fn contains(&self, name: Symbol) -> bool {
        self.entries.contains_key(&name)
    }

    /// Iterates over all autoload entries.
    pub fn iter(&self) -> impl Iterator<Item = (&Symbol, &AutoloadSpec)> {
        self.entries.iter()
    }

    /// Returns the number of registered autoload stubs.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no functions are registered for autoloading.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Clears all autoload registrations.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Single `zstyle` rule binding a context pattern and style name to its value list.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct ZStyleRule {
    pub context_pattern: SmallBytes,
    pub style: SmallBytes,
    pub values: Vec<SmallBytes>,
}

/// Table of `zstyle` rules preserving definition order without depending on `osh-pattern`.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct ZStyleTable {
    rules: Vec<ZStyleRule>,
}

impl ZStyleTable {
    /// Creates an empty `zstyle` table with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces the rule for `(context_pattern, style)`.
    pub fn set(
        &mut self,
        context_pattern: impl Into<SmallBytes>,
        style: impl Into<SmallBytes>,
        values: Vec<SmallBytes>,
    ) {
        let context_pattern = context_pattern.into();
        let style = style.into();
        if let Some(existing) = self
            .rules
            .iter_mut()
            .find(|r| r.context_pattern == context_pattern && r.style == style)
        {
            existing.values = values;
        } else {
            self.rules.push(ZStyleRule {
                context_pattern,
                style,
                values,
            });
        }
    }

    /// Deletes matching rules (`zstyle -d [pattern [style]]`) and returns how many were removed.
    pub fn delete(&mut self, context_pattern: Option<&[u8]>, style: Option<&[u8]>) -> usize {
        let before = self.rules.len();
        self.rules.retain(|rule| {
            let pat_match = context_pattern.is_none_or(|p| rule.context_pattern.as_bytes() == p);
            let style_match = style.is_none_or(|s| rule.style.as_bytes() == s);
            !(pat_match && style_match)
        });
        before - self.rules.len()
    }

    /// Returns all registered rules in definition order.
    #[inline]
    #[must_use]
    pub fn list(&self) -> &[ZStyleRule] {
        &self.rules
    }

    /// Iterates over rules whose style name equals `style`.
    pub fn rules_for_style<'a>(&'a self, style: &'a [u8]) -> impl Iterator<Item = &'a ZStyleRule> {
        self.rules
            .iter()
            .filter(move |rule| rule.style.as_bytes() == style)
    }

    /// Looks up the most specific rule for `(context, style)` using a lightweight `*`/`?`
    /// wildcard matcher. Callers needing full Zsh extended globs should use [`Self::lookup_with`].
    #[must_use]
    pub fn lookup(&self, context: &[u8], style: &[u8]) -> Option<&[SmallBytes]> {
        self.lookup_with(context, style, simple_glob_match)
    }

    /// Looks up the most specific rule for `(context, style)` using caller-supplied
    /// `matcher(pattern, context) -> bool`.
    #[must_use]
    pub fn lookup_with<F>(
        &self,
        context: &[u8],
        style: &[u8],
        mut matcher: F,
    ) -> Option<&[SmallBytes]>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        let mut best: Option<(PatternScore, &[SmallBytes])> = None;
        for rule in &self.rules {
            if rule.style.as_bytes() != style {
                continue;
            }
            let pat = rule.context_pattern.as_bytes();
            if !matcher(pat, context) {
                continue;
            }
            let score = pattern_specificity(pat);
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, rule.values.as_slice()));
            }
        }
        best.map(|(_, vals)| vals)
    }

    /// Returns the number of registered `zstyle` rules.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Returns `true` if no `zstyle` rules are defined.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Removes all `zstyle` rules.
    pub fn clear(&mut self) {
        self.rules.clear();
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct PatternScore {
    exact: bool,
    literal_bytes: usize,
    pattern_len: usize,
}

fn pattern_specificity(pattern: &[u8]) -> PatternScore {
    let mut literal_bytes = 0usize;
    let mut has_wildcard = false;
    for &b in pattern {
        if matches!(b, b'*' | b'?' | b'[' | b']') {
            has_wildcard = true;
        } else {
            literal_bytes += 1;
        }
    }
    PatternScore {
        exact: !has_wildcard,
        literal_bytes,
        pattern_len: pattern.len(),
    }
}

fn simple_glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

/// Completion dispatch table populated by `compdef` (maps command/context -> completion function).
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct CompDefTable {
    defs: FxHashMap<SmallBytes, SmallBytes>,
}

impl CompDefTable {
    /// Creates an empty `compdef` table with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Associates `command_or_context` with completion `function`, returning any previous mapping.
    pub fn set(
        &mut self,
        command_or_context: impl Into<SmallBytes>,
        function: impl Into<SmallBytes>,
    ) -> Option<SmallBytes> {
        self.defs.insert(command_or_context.into(), function.into())
    }

    /// Looks up the completion function registered for `command_or_context`.
    #[inline]
    #[must_use]
    pub fn get(&self, command_or_context: &[u8]) -> Option<&SmallBytes> {
        self.defs.get(command_or_context)
    }

    /// Removes the completion mapping for `command_or_context` (`compdef -d`).
    pub fn remove(&mut self, command_or_context: &[u8]) -> Option<SmallBytes> {
        self.defs.remove(command_or_context)
    }

    /// Returns `true` if a completion mapping exists for `command_or_context`.
    #[inline]
    #[must_use]
    pub fn contains(&self, command_or_context: &[u8]) -> bool {
        self.defs.contains_key(command_or_context)
    }

    /// Iterates over all `(command_or_context, function)` mappings.
    pub fn iter(&self) -> impl Iterator<Item = (&SmallBytes, &SmallBytes)> {
        self.defs.iter()
    }

    /// Returns the number of registered completion definitions.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.defs.len()
    }

    /// Returns `true` if no completion definitions are registered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// Clears all completion definitions.
    pub fn clear(&mut self) {
        self.defs.clear();
    }
}

/// One recorded interactive command in [`HistoryStore`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct HistoryEntry {
    pub id: u64,
    pub timestamp: i64,
    pub command: SmallBytes,
}

/// In-memory command history store supporting plain and Zsh `EXTENDED_HISTORY` formats.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct HistoryStore {
    entries: Vec<HistoryEntry>,
    next_id: u64,
    max_entries: usize,
}

impl HistoryStore {
    /// Creates an empty, unbounded history store with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty history store bounded to at most `max_entries` retained entries
    /// (`0` means unbounded).
    #[must_use]
    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            next_id: 0,
            max_entries,
        }
    }

    /// Updates the maximum retained entry limit (`0` = unbounded), trimming oldest entries if needed.
    pub fn set_max_entries(&mut self, max_entries: usize) {
        self.max_entries = max_entries;
        self.trim_to_limit();
    }

    /// Appends a command with an explicit Unix timestamp and returns its 1-based history ID.
    pub fn push(&mut self, timestamp: i64, command: impl Into<SmallBytes>) -> u64 {
        self.next_id = self.next_id.checked_add(1).expect("history id overflow");
        let id = self.next_id;
        self.entries.push(HistoryEntry {
            id,
            timestamp,
            command: command.into(),
        });
        self.trim_to_limit();
        id
    }

    /// Appends a raw history line (supporting both plain commands and Zsh `: <ts>:<elapsed>;<cmd>`
    /// extended history syntax) and returns its assigned 1-based history ID.
    pub fn append_line(&mut self, line: impl AsRef<[u8]>) -> u64 {
        let raw = strip_trailing_cr(line.as_ref());
        let (timestamp, cmd) = parse_extended_history_prefix(raw);
        self.push(timestamp, SmallBytes::from_slice(cmd))
    }

    /// Parses and loads history records from `bytes` (plain or Zsh `EXTENDED_HISTORY`, honoring
    /// trailing backslash line continuations). Returns the number of entries loaded.
    pub fn load_from_bytes(&mut self, bytes: &[u8]) -> usize {
        let mut loaded = 0usize;
        let mut buf: Vec<u8> = Vec::new();
        for raw_line in bytes.split(|&b| b == b'\n') {
            let line = strip_trailing_cr(raw_line);
            if buf.is_empty() && line.is_empty() {
                continue;
            }
            if let Some(prefix) = line.strip_suffix(b"\\") {
                buf.extend_from_slice(prefix);
                buf.push(b'\n');
                continue;
            }
            if buf.is_empty() {
                self.append_line(line);
            } else {
                buf.extend_from_slice(line);
                self.append_line(&buf);
                buf.clear();
            }
            loaded += 1;
        }
        if !buf.is_empty() {
            if buf.ends_with(b"\n") {
                buf.pop();
            }
            self.append_line(&buf);
            loaded += 1;
        }
        loaded
    }

    /// Returns all retained history entries in chronological order.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// Looks up a history entry by its 1-based `id`.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&HistoryEntry> {
        let idx = self.entries.binary_search_by_key(&id, |e| e.id).ok()?;
        self.entries.get(idx)
    }

    /// Returns the number of currently retained history entries.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no history entries are stored.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the most recently assigned history ID, or `0` if empty.
    #[inline]
    #[must_use]
    pub const fn last_id(&self) -> u64 {
        self.next_id
    }

    /// Removes all retained history entries while preserving monotonic IDs.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    fn trim_to_limit(&mut self) {
        if self.max_entries > 0 && self.entries.len() > self.max_entries {
            let excess = self.entries.len() - self.max_entries;
            self.entries.drain(..excess);
        }
    }
}

fn strip_trailing_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn parse_extended_history_prefix(raw: &[u8]) -> (i64, &[u8]) {
    let Some(rest) = raw.strip_prefix(b": ") else {
        return (0, raw);
    };
    let Some(colon_pos) = rest.iter().position(|&b| b == b':') else {
        return (0, raw);
    };
    let ts_bytes = &rest[..colon_pos];
    let after_colon = &rest[colon_pos + 1..];
    let Some(semi_pos) = after_colon.iter().position(|&b| b == b';') else {
        return (0, raw);
    };
    let elapsed_bytes = &after_colon[..semi_pos];
    if ts_bytes.is_empty()
        || !ts_bytes.iter().all(u8::is_ascii_digit)
        || elapsed_bytes.is_empty()
        || !elapsed_bytes.iter().all(u8::is_ascii_digit)
    {
        return (0, raw);
    }
    let Ok(ts_str) = std::str::from_utf8(ts_bytes) else {
        return (0, raw);
    };
    let Ok(timestamp) = ts_str.parse::<i64>() else {
        return (0, raw);
    };
    (timestamp, &after_colon[semi_pos + 1..])
}
