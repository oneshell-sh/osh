use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use osh_core::{DialectId, ExitStatus, JobId, Pgid, Pid, Signal, SmallBytes, Span, Symbol};
use osh_hir::{HirUnit, LazyHirArchive, StmtId};
use osh_mir::MirFunction;
use rustc_hash::FxHashMap;

use crate::module_features::{
    ModuleFeatureKind, ModuleFeatureRegistry, module_for_builtin, module_for_param,
};

/// Execution status of a background or stopped job.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum JobState {
    Running,
    Stopped(Signal),
    Done(ExitStatus),
}

/// Metadata tracked for one pipeline job in [`JobTable`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct JobEntry {
    pub id: JobId,
    pub pgid: Pgid,
    pub pids: Vec<Pid>,
    pub command: SmallBytes,
    pub state: JobState,
    pub background: bool,
    pub notified: bool,
}

/// Deterministic job table tracking active, stopped, and completed jobs.
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct JobTable {
    jobs: BTreeMap<JobId, JobEntry>,
    next_id: u32,
    current: Option<JobId>,
    previous: Option<JobId>,
}

impl JobTable {
    /// Creates an empty job table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a new running job and assigns the next monotonic 1-based [`JobId`].
    pub fn insert(
        &mut self,
        pgid: Pgid,
        pids: Vec<Pid>,
        command: SmallBytes,
        background: bool,
    ) -> JobId {
        self.next_id = self.next_id.checked_add(1).expect("job id overflow");
        let id = JobId(self.next_id);
        self.previous = self.current;
        self.current = Some(id);
        self.jobs.insert(
            id,
            JobEntry {
                id,
                pgid,
                pids,
                command,
                state: JobState::Running,
                background,
                notified: false,
            },
        );
        id
    }

    /// Looks up a job by [`JobId`].
    #[inline]
    #[must_use]
    pub fn get(&self, id: JobId) -> Option<&JobEntry> {
        self.jobs.get(&id)
    }

    /// Mutably looks up a job by [`JobId`].
    #[inline]
    #[must_use]
    pub fn get_mut(&mut self, id: JobId) -> Option<&mut JobEntry> {
        self.jobs.get_mut(&id)
    }

    /// Updates a job's state, resetting `notified` when the state changes.
    pub fn update_state(&mut self, id: JobId, state: JobState) -> bool {
        let Some(entry) = self.jobs.get_mut(&id) else {
            return false;
        };
        if entry.state != state {
            entry.state = state;
            entry.notified = false;
        }
        true
    }

    /// Finds the job owning `pid`, if any.
    #[must_use]
    pub fn find_by_pid(&self, pid: Pid) -> Option<&JobEntry> {
        self.jobs.values().find(|entry| entry.pids.contains(&pid))
    }

    /// Removes a job from the table and updates `%+` / `%-` markers.
    pub fn remove(&mut self, id: JobId) -> Option<JobEntry> {
        let removed = self.jobs.remove(&id)?;
        if self.current == Some(id) {
            self.current = self.previous.filter(|prev| self.jobs.contains_key(prev));
            if self.current.is_none() {
                self.current = self.jobs.keys().next_back().copied();
            }
            self.previous = self
                .jobs
                .keys()
                .rev()
                .find(|&&k| Some(k) != self.current)
                .copied();
        } else if self.previous == Some(id) {
            self.previous = self
                .jobs
                .keys()
                .rev()
                .find(|&&k| Some(k) != self.current)
                .copied();
        }
        if self.jobs.is_empty() {
            self.next_id = 0;
        }
        Some(removed)
    }

    /// Removes and returns all jobs in [`JobState::Done`] state.
    pub fn reap_done(&mut self) -> Vec<JobEntry> {
        let done_ids: Vec<JobId> = self
            .jobs
            .iter()
            .filter_map(|(&id, entry)| matches!(entry.state, JobState::Done(_)).then_some(id))
            .collect();
        done_ids
            .into_iter()
            .filter_map(|id| self.remove(id))
            .collect()
    }

    /// Returns the current (`%+`) job ID, if any.
    #[inline]
    #[must_use]
    pub const fn current(&self) -> Option<JobId> {
        self.current
    }

    /// Returns the previous (`%-`) job ID, if any.
    #[inline]
    #[must_use]
    pub const fn previous(&self) -> Option<JobId> {
        self.previous
    }

    /// Iterates over all tracked jobs in ascending [`JobId`] order.
    pub fn iter(&self) -> impl Iterator<Item = (&JobId, &JobEntry)> {
        self.jobs.iter()
    }

    /// Returns the number of tracked jobs.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Returns `true` if no jobs are tracked.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }
}

/// Emulation mode targeted by Zsh `emulate` and sticky function emulation (`emulate <mode> -c`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum EmulationMode {
    Zsh,
    Sh,
    Ksh,
    Csh,
}

impl EmulationMode {
    /// Returns the underlying parser/runtime [`DialectId`] for this emulation mode.
    #[inline]
    #[must_use]
    pub const fn dialect(self) -> DialectId {
        match self {
            Self::Zsh | Self::Csh => DialectId::Zsh,
            Self::Sh | Self::Ksh => DialectId::Posix,
        }
    }
}

/// Sticky emulation profile attached to functions defined inside `emulate <mode> [-R] [-o opt] -c`.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct StickyEmulation {
    pub mode: EmulationMode,
    pub dialect: DialectId,
    pub reset_all: bool,
    /// Canonicalized explicit `-o`/`+o` option overrides (sorted for exact equality checks).
    pub option_overrides: Vec<(SmallBytes, bool)>,
}

/// Backing HIR storage for a [`FunctionEntry`]: eagerly loaded or lazily deserialized on first use.
#[derive(Clone, Debug)]
enum FuncBody {
    Loaded(Arc<HirUnit>),
    Lazy(Arc<LazyHirArchive>),
}

impl FuncBody {
    #[inline]
    fn hir(&self) -> &Arc<HirUnit> {
        match self {
            Self::Loaded(hir) => hir,
            Self::Lazy(archive) => archive.get(),
        }
    }

    #[inline]
    fn is_lazy_unloaded(&self) -> bool {
        matches!(self, Self::Lazy(archive) if !archive.is_loaded())
    }
}

/// Authoritative shell function definition storing HIR, optional lowered MIR, and hotness counter.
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
    pub mir: Option<Arc<MirFunction>>,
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
            mir: self.mir.clone(),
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
    #[allow(
        clippy::too_many_arguments,
        reason = "standalone function entry construction carries core HIR and span metadata"
    )]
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
            mir: None,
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

    /// Returns the materialized [`HirUnit`] for this function, lazily decoding it once on first use.
    #[inline]
    #[must_use]
    pub fn hir(&self) -> &Arc<HirUnit> {
        self.body.hir()
    }

    /// Returns `true` if this entry is backed by a not-yet-deserialized lazy `.oshbc` archive.
    #[inline]
    #[must_use]
    pub fn is_lazy_unloaded(&self) -> bool {
        self.body.is_lazy_unloaded()
    }

    /// Atomically increments the call counter (saturating) with zero `Arc::make_mut` cloning.
    #[inline]
    pub fn record_call(&self) -> u32 {
        let mut cur = self.call_count.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(1);
            if next == cur {
                return cur;
            }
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
    has_warn_nested: bool,
}

impl FuncTable {
    /// Creates an empty function table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    /// Defines or redefines a shell function sharing `hir` at an explicit body `root` statement
    /// and header `func_line_base` (O(1) `Arc::clone`, zero [`HirUnit`] deep-cloning).
    #[allow(
        clippy::too_many_arguments,
        reason = "function registration carries shared HIR, body root, line base, span, and source text"
    )]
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

    /// Defines or redefines a shell function with full source/trace/sticky metadata in a single
    /// map insertion (avoiding follow-up `Arc::make_mut` mutations).
    #[allow(
        clippy::too_many_arguments,
        reason = "fused function registration constructs FunctionEntry in one allocation"
    )]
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
        entry.source_file = source_file;
        entry.source_line = source_line;
        entry.traced = traced;
        entry.trace_local = trace_local;
        entry.sticky_emulation = sticky_emulation;
        let arc = Arc::new(entry);
        self.entries.insert(name, Arc::clone(&arc));
        arc
    }

    /// Registers a lazy `.oshbc`-backed function with zero [`HirUnit`] allocation or decoding.
    #[allow(
        clippy::too_many_arguments,
        reason = "fused lazy function registration constructs FunctionEntry in one allocation"
    )]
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
        let id = self.alloc_id();
        let arc = Arc::new(FunctionEntry {
            id,
            name,
            dialect,
            body: FuncBody::Lazy(archive),
            root,
            func_line_base,
            mir: None,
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
        self.entries.insert(name, Arc::clone(&arc));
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
        self.entries.insert(name, entry);
    }

    /// Removes a function definition (`unfunction` / `unset -f`).
    pub fn remove(&mut self, name: Symbol) -> Option<Arc<FunctionEntry>> {
        self.entries.remove(&name)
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

    /// Records the source file and 1-based line where `name` was defined (`$functions_source`).
    pub fn set_source(
        &mut self,
        name: Symbol,
        source_file: Option<SmallBytes>,
        source_line: u32,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(&name) else {
            return false;
        };
        let inner = Arc::make_mut(entry);
        inner.source_file = source_file;
        inner.source_line = source_line;
        true
    }

    /// Updates function tracing flags (`functions -t`/`-T`/`+t`/`+T` and `function -T`).
    pub fn set_trace(&mut self, name: Symbol, traced: bool, trace_local: bool) -> bool {
        let Some(entry) = self.entries.get_mut(&name) else {
            return false;
        };
        let inner = Arc::make_mut(entry);
        inner.traced = traced;
        inner.trace_local = trace_local;
        true
    }

    /// Returns `true` if any function has ever been marked with `functions -W`.
    #[inline]
    #[must_use]
    pub const fn has_warn_nested(&self) -> bool {
        self.has_warn_nested
    }

    /// Updates per-function `WARN_NESTED_VAR` attribute (`functions -W` / `+W`).
    pub fn set_warn_nested_var(&mut self, name: Symbol, warn_nested_var: bool) -> bool {
        let Some(entry) = self.entries.get_mut(&name) else {
            return false;
        };
        if warn_nested_var {
            self.has_warn_nested = true;
        }
        Arc::make_mut(entry).warn_nested_var = warn_nested_var;
        true
    }

    /// Attaches or clears a sticky emulation profile (`emulate <mode> -c`) on `name`.
    pub fn set_sticky_emulation(&mut self, name: Symbol, sticky: Option<StickyEmulation>) -> bool {
        let Some(entry) = self.entries.get_mut(&name) else {
            return false;
        };
        Arc::make_mut(entry).sticky_emulation = sticky.map(Box::new);
        true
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
