use std::sync::Arc;

use osh_core::{SmallBytes, Symbol};
use rustc_hash::FxHashMap;

pub use crate::module_features::{ModuleFeature, ModuleFeatureKind, ModuleFeatureRegistry};
pub use crate::zsh_zle::{KeyBinding, KeymapTable, WidgetKind, WidgetTable};

/// Options recorded by `autoload` for a lazy-loaded shell function (`autoload -Uz`, `-Xk`, etc.).
#[derive(Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct AutoloadSpec {
    pub unaliased: bool,
    pub zsh_style: bool,
    pub ksh_style: bool,
    pub silent: bool,
    pub explicit_path: Option<SmallBytes>,
    pub resolve_default_fpath: bool,
    pub sticky_emulation: Option<Box<crate::StickyEmulation>>,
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
    entries: Arc<FxHashMap<Symbol, AutoloadSpec>>,
}

impl AutoloadTable {
    /// Creates an empty autoload table with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `name` for autoloading with `spec`, returning any previous specification.
    pub fn register(&mut self, name: Symbol, spec: AutoloadSpec) -> Option<AutoloadSpec> {
        Arc::make_mut(&mut self.entries).insert(name, spec)
    }

    /// Looks up the autoload specification for `name`.
    #[inline]
    #[must_use]
    pub fn get(&self, name: Symbol) -> Option<&AutoloadSpec> {
        self.entries.get(&name)
    }

    /// Attaches a sticky emulation profile (`emulate <mode> -c 'autoload ...'`) to an autoload entry.
    pub fn set_sticky_emulation(
        &mut self,
        name: Symbol,
        sticky: Option<Box<crate::StickyEmulation>>,
    ) {
        if let Some(spec) = Arc::make_mut(&mut self.entries).get_mut(&name) {
            spec.sticky_emulation = sticky;
        }
    }

    /// Removes `name` from the autoload table (for example after loading or `unfunction`).
    pub fn remove(&mut self, name: Symbol) -> Option<AutoloadSpec> {
        // Most removals name a function that is not here. They must not copy a shared table.
        if !self.contains(name) {
            return None;
        }
        Arc::make_mut(&mut self.entries).remove(&name)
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
        self.entries = Arc::default();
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
    rules: Arc<Vec<ZStyleRule>>,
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
        let rules = Arc::make_mut(&mut self.rules);
        if let Some(existing) = rules
            .iter_mut()
            .find(|r| r.context_pattern == context_pattern && r.style == style)
        {
            existing.values = values;
        } else {
            rules.push(ZStyleRule {
                context_pattern,
                style,
                values,
            });
        }
    }

    /// Deletes matching rules (`zstyle -d [pattern [style]]`) and returns how many were removed.
    pub fn delete(&mut self, context_pattern: Option<&[u8]>, style: Option<&[u8]>) -> usize {
        let before = self.rules.len();
        Arc::make_mut(&mut self.rules).retain(|rule| {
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
        let mut best: Option<((usize, usize), &[SmallBytes])> = None;
        for rule in self.rules.iter() {
            if rule.style.as_bytes() != style {
                continue;
            }
            let pat = rule.context_pattern.as_bytes();
            if !matcher(pat, context) {
                continue;
            }
            let score = Self::pattern_weight(pat);
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, rule.values.as_slice()));
            }
        }
        best.map(|(_, vals)| vals)
    }

    /// Computes Zsh's `zstyle` pattern specificity weight `(colon_count, component_score)`.
    ///
    /// Matches Zsh `Src/Modules/zutil.c`: patterns with more unescaped `:` separators have
    /// higher weight; within the same colon count, each component contributes `2` if it has
    /// no pattern metacharacters, `1` for a non-trivial pattern, and `0` for standalone `*`.
    #[must_use]
    pub fn pattern_weight(pattern: &[u8]) -> (usize, usize) {
        let mut colons = 0usize;
        let mut score = 0usize;
        let mut comp_score = 2usize;
        let mut comp_len = 0usize;
        let mut comp_is_only_star = false;
        let mut i = 0usize;
        while i < pattern.len() {
            let b = pattern[i];
            if b == b'\\' && i + 1 < pattern.len() {
                comp_len += 1;
                comp_is_only_star = false;
                i += 2;
                continue;
            }
            if b == b':' {
                if !comp_is_only_star {
                    score += comp_score;
                }
                colons += 1;
                comp_score = 2;
                comp_len = 0;
                comp_is_only_star = false;
                i += 1;
                continue;
            }
            if comp_len == 0 && b == b'*' {
                comp_is_only_star = true;
                comp_score = 1;
            } else {
                comp_is_only_star = false;
                if matches!(
                    b,
                    b'(' | b'|' | b'*' | b'[' | b'<' | b'~' | b'#' | b'^' | b'?'
                ) {
                    comp_score = 1;
                }
            }
            comp_len += 1;
            i += 1;
        }
        if !comp_is_only_star {
            score += comp_score;
        }
        (colons, score)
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
        self.rules = Arc::default();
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
    entries: Arc<Vec<HistoryEntry>>,
    next_id: u64,
    max_entries: usize,
    last_subst: Option<(SmallBytes, SmallBytes)>,
    bash_hist_cursor: usize,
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
            entries: Arc::default(),
            next_id: 0,
            max_entries,
            last_subst: None,
            bash_hist_cursor: 0,
        }
    }

    /// Reads the Bash history-file sync cursor (`history -a/-n/-r/-w`).
    #[inline]
    #[must_use]
    pub const fn bash_hist_cursor(&self) -> usize {
        self.bash_hist_cursor
    }

    /// Updates the Bash history-file sync cursor (`history -a/-n/-r/-w`).
    #[inline]
    pub fn set_bash_hist_cursor(&mut self, val: usize) {
        self.bash_hist_cursor = val;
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
        Arc::make_mut(&mut self.entries).push(HistoryEntry {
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

    /// Formats a single history entry for on-disk Zsh history files, escaping internal newlines
    /// as `\\\n` and appending a guard space when an entry ends with `\`.
    pub fn format_entry_for_file(entry: &HistoryEntry, extended: bool, out: &mut Vec<u8>) {
        if extended {
            out.extend_from_slice(format!(": {}:0;", entry.timestamp.max(0)).as_bytes());
        }
        let cmd = entry.command.as_bytes();
        for &b in cmd {
            if b == b'\n' {
                out.push(b'\\');
            }
            out.push(b);
        }
        if cmd.ends_with(b"\\") {
            out.push(b' ');
        }
        out.push(b'\n');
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
            // Zsh appends a guard space to entries ending in `\` so they aren't parsed as line
            // continuations; strip that single guard space on read.
            let final_line = if line.ends_with(b"\\ ") {
                &line[..line.len() - 1]
            } else {
                line
            };
            if buf.is_empty() {
                self.append_line(final_line);
            } else {
                buf.extend_from_slice(final_line);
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
        self.entries = Arc::default();
    }

    /// Resets the history store for a fresh local history stack (`fc -p`), restarting IDs at 1.
    pub fn reset_local(&mut self) {
        self.entries = Arc::default();
        self.next_id = 0;
    }

    /// Records the most recent `:s/old/new/` bang-history substitution for `:&`.
    pub fn set_last_subst(&mut self, lhs: SmallBytes, rhs: SmallBytes) {
        self.last_subst = Some((lhs, rhs));
    }

    /// Returns the most recent `:s/old/new/` bang-history substitution pair, if any.
    #[must_use]
    pub fn last_subst(&self) -> Option<(&[u8], &[u8])> {
        self.last_subst
            .as_ref()
            .map(|(l, r)| (l.as_bytes(), r.as_bytes()))
    }

    fn trim_to_limit(&mut self) {
        if self.max_entries > 0 && self.entries.len() > self.max_entries {
            let excess = self.entries.len() - self.max_entries;
            Arc::make_mut(&mut self.entries).drain(..excess);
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
