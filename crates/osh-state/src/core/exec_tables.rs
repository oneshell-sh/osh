use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use osh_core::{DialectId, Interner, SmallBytes, Span, Symbol};
use osh_hir::{CodecError, HirUnit, LazyHirArchive, StmtId};
use rustc_hash::FxHashMap;

use crate::emulation::StickyEmulation;
pub use crate::jobs::{JobEntry, JobState, JobTable};
use crate::module_features::{
    ModuleFeatureKind, ModuleFeatureRegistry, module_for_builtin, module_for_param,
};

/// Backing HIR storage for a [`FunctionEntry`]: eagerly loaded or lazily deserialized on first use.
#[derive(Clone, Debug)]
enum FuncBody {
    Loaded(Arc<HirUnit>),
    Lazy(Arc<LazyHirArchive>),
    LazyInline(LazyHirArchive),
}

impl FuncBody {
    #[inline]
    fn lazy_archive(&self) -> Option<&LazyHirArchive> {
        match self {
            Self::Loaded(_) => None,
            Self::Lazy(a) => Some(a),
            Self::LazyInline(a) => Some(a),
        }
    }

    fn detach_unloaded_self_contained(&self) -> Option<Self> {
        let cloned = self
            .lazy_archive()
            .filter(|a| a.is_unloaded_self_contained())?
            .clone_unloaded();
        match self {
            Self::Lazy(_) => Some(Self::Lazy(Arc::new(cloned))),
            Self::LazyInline(_) => Some(Self::LazyInline(cloned)),
            Self::Loaded(_) => None,
        }
    }
}

/// Authoritative shell function definition storing HIR and hotness counter.
#[derive(Debug)]
pub struct FunctionEntry {
    pub id: u64,
    pub name: Symbol,
    pub dialect: DialectId,
    body: FuncBody,
    /// Root statement inside `hir()` representing this function's body (allows O(1) `Arc::clone`
    /// sharing of the enclosing script's [`HirUnit`] with zero deep-cloning).
    pub root: StmtId,
    /// Optional 1-based function header line in `hir().source` for function-relative `LINENO`.
    pub func_line_base: Option<u32>,
    pub call_count: AtomicU32,
    pub defined_at: Span,
    pub source_text: Option<Arc<str>>,
    pub source_file: Option<SmallBytes>,
    pub source_line: u32,
    pub traced: bool,
    pub trace_local: bool,
    pub warn_nested_var: bool,
    /// Optional sticky emulation profile inherited from an enclosing `emulate <mode> -c`.
    pub sticky_emulation: Option<Box<StickyEmulation>>,
}

impl Clone for FunctionEntry {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            name: self.name,
            dialect: self.dialect,
            body: self.body.clone(),
            root: self.root,
            func_line_base: self.func_line_base,
            call_count: AtomicU32::new(self.call_count.load(Ordering::Relaxed)),
            defined_at: self.defined_at,
            source_text: self.source_text.clone(),
            source_file: self.source_file.clone(),
            source_line: self.source_line,
            traced: self.traced,
            trace_local: self.trace_local,
            warn_nested_var: self.warn_nested_var,
            sticky_emulation: self.sticky_emulation.clone(),
        }
    }
}

impl FunctionEntry {
    /// Constructs an eagerly loaded [`FunctionEntry`] with default source/trace metadata.
    #[allow(clippy::too_many_arguments, reason = "core HIR/span fields")]
    #[must_use]
    pub fn new_loaded(
        id: u64,
        name: Symbol,
        dialect: DialectId,
        hir: Arc<HirUnit>,
        root: StmtId,
        func_line_base: Option<u32>,
        defined_at: Span,
        source_text: Option<Arc<str>>,
    ) -> Self {
        Self {
            id,
            name,
            dialect,
            body: FuncBody::Loaded(hir),
            root,
            func_line_base,
            call_count: AtomicU32::new(0),
            defined_at,
            source_text,
            source_file: None,
            source_line: 0,
            traced: false,
            trace_local: false,
            warn_nested_var: false,
            sticky_emulation: None,
        }
    }

    /// Returns the materialized [`HirUnit`] for this function, surfacing lazy decode errors.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] if a lazy `.oshbc` archive fails validation or deserialization.
    #[inline]
    pub fn try_hir(&self) -> Result<&Arc<HirUnit>, CodecError> {
        match &self.body {
            FuncBody::Loaded(hir) => Ok(hir),
            FuncBody::Lazy(a) => a.try_get(),
            FuncBody::LazyInline(a) => a.try_get(),
        }
    }

    /// Returns the materialized [`HirUnit`], interning self-contained lazy symbols if needed.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] if a lazy archive fails validation or deserialization.
    #[inline]
    pub fn try_hir_with_interner(
        &self,
        interner: &mut Interner,
    ) -> Result<&Arc<HirUnit>, CodecError> {
        match &self.body {
            FuncBody::Loaded(hir) => Ok(hir),
            FuncBody::Lazy(a) => a.try_get_with_interner(interner),
            FuncBody::LazyInline(a) => a.try_get_with_interner(interner),
        }
    }

    /// Returns the [`HirUnit`] if already in memory or decoded `Ok`, without triggering decoding.
    #[inline]
    #[must_use]
    pub fn try_loaded_hir(&self) -> Option<&Arc<HirUnit>> {
        match &self.body {
            FuncBody::Loaded(hir) => Some(hir),
            FuncBody::Lazy(a) => a.try_loaded(),
            FuncBody::LazyInline(a) => a.try_loaded(),
        }
    }

    /// Returns `true` if this entry is backed by a not-yet-deserialized lazy `.oshbc` archive.
    #[inline]
    #[must_use]
    pub fn is_lazy_unloaded(&self) -> bool {
        self.body.lazy_archive().is_some_and(|a| !a.is_loaded())
    }

    /// Atomically increments the call counter (saturating) with zero `Arc::make_mut` cloning.
    #[inline]
    pub fn record_call(&self) -> u32 {
        let mut cur = self.call_count.load(Ordering::Relaxed);
        while let Some(next) = cur.checked_add(1) {
            match self.call_count.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
        cur
    }

    /// Returns the current observed call count.
    #[inline]
    #[must_use]
    pub fn call_count(&self) -> u32 {
        self.call_count.load(Ordering::Relaxed)
    }
}

/// Single authoritative function store with monotonic per-definition IDs.
#[derive(Clone, Default, Debug)]
pub struct FuncTable {
    entries: FxHashMap<Symbol, Arc<FunctionEntry>>,
    next_id: u64,
    epoch: u64,
    invalidation_epoch: u64,
    lazy_sc_count: usize,
    has_warn_nested: bool,
}

impl FuncTable {
    /// Creates an empty function table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the monotonic mutation epoch incremented whenever table contents change.
    #[inline]
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Returns the monotonic epoch incremented only when an existing function is redefined or removed.
    #[inline]
    #[must_use]
    pub const fn invalidation_epoch(&self) -> u64 {
        self.invalidation_epoch
    }

    #[inline]
    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    #[inline]
    fn bump_invalidation_epoch(&mut self) {
        self.invalidation_epoch = self.invalidation_epoch.wrapping_add(1);
    }

    fn insert_tracked(&mut self, name: Symbol, entry: Arc<FunctionEntry>) {
        let is_sc = |e: &FunctionEntry| {
            e.body
                .lazy_archive()
                .is_some_and(LazyHirArchive::has_self_contained_symbols)
        };
        if is_sc(&entry) {
            self.lazy_sc_count = self.lazy_sc_count.saturating_add(1);
        }
        if let Some(prev) = self.entries.insert(name, entry) {
            if is_sc(&prev) {
                self.lazy_sc_count = self.lazy_sc_count.saturating_sub(1);
            }
            self.bump_invalidation_epoch();
        }
        self.bump_epoch();
    }

    /// Returns a clone with unloaded `self_contained_symbols` lazy archives detached so subshells
    /// cannot leak child `Symbol` IDs into the parent's `OnceLock`. Skips scanning in O(1) when
    /// no self-contained lazy functions exist.
    #[must_use]
    pub fn detach_unloaded_lazy(&self) -> Option<Self> {
        if self.lazy_sc_count == 0 {
            return None;
        }
        let mut detached: Option<Self> = None;
        for (&name, entry) in &self.entries {
            if let Some(body) = entry.body.detach_unloaded_self_contained() {
                let table = detached.get_or_insert_with(|| self.clone());
                let mut cloned = (**entry).clone();
                cloned.body = body;
                table.entries.insert(name, Arc::new(cloned));
            }
        }
        detached
    }

    /// Defines or redefines a shell function, assigning a fresh monotonic `id`.
    pub fn define(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        hir: Arc<HirUnit>,
        defined_at: Span,
        source_text: Option<Arc<str>>,
    ) -> Arc<FunctionEntry> {
        let root = hir.root;
        let func_line_base = hir.func_line_base;
        self.define_with_root(
            name,
            dialect,
            hir,
            root,
            func_line_base,
            defined_at,
            source_text,
        )
    }

    /// Defines or redefines a shell function sharing `hir` at an explicit body `root`.
    #[allow(clippy::too_many_arguments, reason = "explicit body root")]
    pub fn define_with_root(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        hir: Arc<HirUnit>,
        root: StmtId,
        func_line_base: Option<u32>,
        defined_at: Span,
        source_text: Option<Arc<str>>,
    ) -> Arc<FunctionEntry> {
        self.define_full(
            name,
            dialect,
            hir,
            root,
            func_line_base,
            defined_at,
            source_text,
            None,
            0,
            false,
            false,
            None,
        )
    }

    /// Defines or redefines a shell function with full metadata in a single map insertion.
    #[allow(clippy::too_many_arguments, reason = "fused single-alloc define")]
    pub fn define_full(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        hir: Arc<HirUnit>,
        root: StmtId,
        func_line_base: Option<u32>,
        defined_at: Span,
        source_text: Option<Arc<str>>,
        source_file: Option<SmallBytes>,
        source_line: u32,
        traced: bool,
        trace_local: bool,
        sticky_emulation: Option<Box<StickyEmulation>>,
    ) -> Arc<FunctionEntry> {
        let mut entry = FunctionEntry::new_loaded(
            self.alloc_id(),
            name,
            dialect,
            hir,
            root,
            func_line_base,
            defined_at,
            source_text,
        );
        (
            entry.source_file,
            entry.source_line,
            entry.traced,
            entry.trace_local,
            entry.sticky_emulation,
        ) = (
            source_file,
            source_line,
            traced,
            trace_local,
            sticky_emulation,
        );
        let arc = Arc::new(entry);
        self.insert_tracked(name, Arc::clone(&arc));
        arc
    }

    /// Reserves capacity for at least `additional` more function entries.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional);
    }

    /// Registers a single-owner lazy `.oshbc`/`.zwc`-backed function inline without an outer `Arc`.
    #[allow(clippy::too_many_arguments, reason = "fused inline lazy define")]
    pub fn define_lazy_inline(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        archive: LazyHirArchive,
        root: StmtId,
        func_line_base: Option<u32>,
        defined_at: Span,
        source_file: Option<SmallBytes>,
        source_line: u32,
        traced: bool,
        trace_local: bool,
        sticky_emulation: Option<Box<StickyEmulation>>,
    ) {
        let entry = FunctionEntry {
            id: self.alloc_id(),
            name,
            dialect,
            body: FuncBody::LazyInline(archive),
            root,
            func_line_base,
            call_count: AtomicU32::new(0),
            defined_at,
            source_text: None,
            source_file,
            source_line,
            traced,
            trace_local,
            warn_nested_var: false,
            sticky_emulation,
        };
        self.insert_tracked(name, Arc::new(entry));
    }

    /// Registers a lazy `.oshbc`-backed function.
    #[allow(clippy::too_many_arguments, reason = "fused lazy define")]
    pub fn define_lazy_insert(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        archive: Arc<LazyHirArchive>,
        root: StmtId,
        func_line_base: Option<u32>,
        defined_at: Span,
        source_file: Option<SmallBytes>,
        source_line: u32,
        traced: bool,
        trace_local: bool,
        sticky_emulation: Option<Box<StickyEmulation>>,
    ) {
        let _ = self.define_lazy(
            name,
            dialect,
            archive,
            root,
            func_line_base,
            defined_at,
            source_file,
            source_line,
            traced,
            trace_local,
            sticky_emulation,
        );
    }

    /// Registers a lazy `.oshbc`-backed function with zero [`HirUnit`] allocation or decoding.
    #[allow(clippy::too_many_arguments, reason = "fused lazy define")]
    pub fn define_lazy(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        archive: Arc<LazyHirArchive>,
        root: StmtId,
        func_line_base: Option<u32>,
        defined_at: Span,
        source_file: Option<SmallBytes>,
        source_line: u32,
        traced: bool,
        trace_local: bool,
        sticky_emulation: Option<Box<StickyEmulation>>,
    ) -> Arc<FunctionEntry> {
        let arc = Arc::new(FunctionEntry {
            id: self.alloc_id(),
            name,
            dialect,
            body: FuncBody::Lazy(archive),
            root,
            func_line_base,
            call_count: AtomicU32::new(0),
            defined_at,
            source_text: None,
            source_file,
            source_line,
            traced,
            trace_local,
            warn_nested_var: false,
            sticky_emulation,
        });
        self.insert_tracked(name, Arc::clone(&arc));
        arc
    }

    /// Looks up a function entry by interned symbol.
    #[inline]
    #[must_use]
    pub fn get(&self, name: Symbol) -> Option<&Arc<FunctionEntry>> {
        self.entries.get(&name)
    }

    /// Allocates a fresh monotonic function ID (used for function-local `TRAPEXIT` closures).
    pub fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.checked_add(1).expect("function id overflow");
        self.next_id
    }

    /// Inserts a pre-built function entry (used for `LOCAL_TRAPS` and `functions -c`).
    pub fn insert_entry(&mut self, name: Symbol, entry: Arc<FunctionEntry>) {
        self.insert_tracked(name, entry);
    }

    /// Removes a function definition (`unfunction` / `unset -f`).
    pub fn remove(&mut self, name: Symbol) -> Option<Arc<FunctionEntry>> {
        let removed = self.entries.remove(&name)?;
        if removed
            .body
            .lazy_archive()
            .is_some_and(LazyHirArchive::has_self_contained_symbols)
        {
            self.lazy_sc_count = self.lazy_sc_count.saturating_sub(1);
        }
        self.bump_invalidation_epoch();
        self.bump_epoch();
        Some(removed)
    }

    /// Returns `true` if `name` is defined.
    #[inline]
    #[must_use]
    pub fn contains(&self, name: Symbol) -> bool {
        self.entries.contains_key(&name)
    }

    /// Increments the call counter for `name` (saturating) with zero `Arc::make_mut` cloning.
    pub fn record_call(&self, name: Symbol) -> Option<u32> {
        Some(self.entries.get(&name)?.record_call())
    }

    fn update_entry(&mut self, name: Symbol, f: impl FnOnce(&mut FunctionEntry)) -> bool {
        let Some(entry) = self.entries.get_mut(&name) else {
            return false;
        };
        f(Arc::make_mut(entry));
        self.bump_epoch();
        true
    }

    /// Records the source file and 1-based line where `name` was defined (`$functions_source`).
    pub fn set_source(
        &mut self,
        name: Symbol,
        source_file: Option<SmallBytes>,
        source_line: u32,
    ) -> bool {
        self.update_entry(name, |e| {
            e.source_file = source_file;
            e.source_line = source_line;
        })
    }

    /// Updates function tracing flags (`functions -t`/`-T`/`+t`/`+T` and `function -T`).
    pub fn set_trace(&mut self, name: Symbol, traced: bool, trace_local: bool) -> bool {
        self.update_entry(name, |e| {
            e.traced = traced;
            e.trace_local = trace_local;
        })
    }

    /// Returns `true` if any function has ever been marked with `functions -W`.
    #[inline]
    #[must_use]
    pub const fn has_warn_nested(&self) -> bool {
        self.has_warn_nested
    }

    /// Updates per-function `WARN_NESTED_VAR` attribute (`functions -W` / `+W`).
    pub fn set_warn_nested_var(&mut self, name: Symbol, warn_nested_var: bool) -> bool {
        let updated = self.update_entry(name, |e| e.warn_nested_var = warn_nested_var);
        self.has_warn_nested |= updated && warn_nested_var;
        updated
    }

    /// Attaches or clears a sticky emulation profile (`emulate <mode> -c`) on `name`.
    pub fn set_sticky_emulation(&mut self, name: Symbol, sticky: Option<StickyEmulation>) -> bool {
        self.update_entry(name, |e| e.sticky_emulation = sticky.map(Box::new))
    }

    /// Iterates over all defined functions.
    pub fn iter(&self) -> impl Iterator<Item = (&Symbol, &Arc<FunctionEntry>)> {
        self.entries.iter()
    }

    /// Returns the number of defined functions.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no functions are defined.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Lifecycle state of a `zmodload` module.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ModuleState {
    Loaded,
    Autoloaded,
}

/// Tracks loaded and autoloaded `zmodload` modules (e.g. `zsh/parameter`, `zsh/datetime`)
/// together with per-module feature enablement, aliases, and dependencies.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct ModuleRegistry {
    modules: FxHashMap<SmallBytes, ModuleState>,
    pub features: ModuleFeatureRegistry,
}

impl ModuleRegistry {
    /// Creates an empty module registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks a module as [`ModuleState::Loaded`].
    pub fn load(&mut self, name: impl Into<SmallBytes>) {
        self.modules.insert(name.into(), ModuleState::Loaded);
    }

    /// Registers a module for lazy autoloading unless already [`ModuleState::Loaded`].
    pub fn autoload(&mut self, name: impl Into<SmallBytes>) {
        let key = name.into();
        if self.modules.get(&key) != Some(&ModuleState::Loaded) {
            self.modules.insert(key, ModuleState::Autoloaded);
        }
    }

    /// Unloads a module, returning its previous state.
    pub fn unload(&mut self, name: &[u8]) -> Option<ModuleState> {
        self.modules.remove(name)
    }

    /// Queries a module's current state.
    #[inline]
    #[must_use]
    pub fn state(&self, name: &[u8]) -> Option<ModuleState> {
        self.modules.get(name).copied()
    }

    /// Returns `true` iff the module is currently [`ModuleState::Loaded`].
    #[inline]
    #[must_use]
    pub fn is_loaded(&self, name: &[u8]) -> bool {
        self.modules.get(name) == Some(&ModuleState::Loaded)
    }

    /// Iterates over all tracked modules and their states.
    pub fn iter(&self) -> impl Iterator<Item = (&SmallBytes, &ModuleState)> {
        self.modules.iter()
    }

    /// Returns the number of registered modules.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    /// Returns `true` if no modules are loaded or autoloaded.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    /// Returns `true` if builtin `name` is currently enabled under loaded module feature rules.
    #[inline]
    #[must_use]
    pub fn is_builtin_enabled(&self, name: &[u8]) -> bool {
        self.is_feature_enabled(ModuleFeatureKind::Builtin, name, module_for_builtin(name))
    }

    /// Returns `true` if special parameter `name` is currently enabled under loaded module feature rules.
    #[inline]
    #[must_use]
    pub fn is_param_feature_enabled(&self, name: &[u8]) -> bool {
        self.is_feature_enabled(ModuleFeatureKind::Param, name, module_for_param(name))
    }

    #[inline]
    fn is_feature_enabled(
        &self,
        kind: ModuleFeatureKind,
        name: &[u8],
        resolved: Option<(&'static [u8], bool)>,
    ) -> bool {
        let Some((mod_name, default_autoload)) = resolved else {
            return true;
        };
        if self.is_loaded(mod_name) {
            return match self.features.enabled_features(mod_name) {
                Some(list) => list
                    .iter()
                    .any(|f| f.kind == kind && f.name.as_bytes() == name),
                None => true,
            };
        }
        if !default_autoload {
            return false;
        }
        if let Some(autoloads) = self.features.autoload_features(mod_name)
            && let Some((_, enabled)) = autoloads
                .iter()
                .find(|(f, _)| f.kind == kind && f.name.as_bytes() == name)
        {
            return *enabled;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidation_epoch_ignores_fresh_defines_and_bumps_on_overwrite_or_remove() {
        let mut table = FuncTable::new();
        let (a, b) = (Symbol(1), Symbol(2));
        let hir = Arc::new(HirUnit::new(DialectId::Zsh));
        let span = Span::new(osh_core::SourceId(0), 0, 0);
        assert_eq!(table.epoch(), 0);
        assert_eq!(table.invalidation_epoch(), 0);

        table.define(a, DialectId::Zsh, Arc::clone(&hir), span, None);
        table.define(b, DialectId::Zsh, Arc::clone(&hir), span, None);
        assert_eq!(table.epoch(), 2);
        assert_eq!(table.invalidation_epoch(), 0);

        table.define(a, DialectId::Zsh, Arc::clone(&hir), span, None);
        assert_eq!(table.epoch(), 3);
        assert_eq!(table.invalidation_epoch(), 1);

        assert!(table.remove(b).is_some());
        assert_eq!(table.epoch(), 4);
        assert_eq!(table.invalidation_epoch(), 2);
        assert!(table.remove(b).is_none());
        assert_eq!(table.invalidation_epoch(), 2);
    }
}
