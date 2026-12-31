use std::sync::Arc;

use osh_core::{
    DialectId, Interner, NulPolicy, OptId, ShellOptions, SmallBytes, SubshellExitTrapPolicy,
    Symbol, SyntaxOptions,
};
use osh_hir::AssignScope;

use crate::comp_state::CompletionState;
pub use crate::core_state::{
    CallSite, CommandSource, CoreState, DEFAULT_MAX_CALL_DEPTH, PathEntry,
};
use crate::epoch_set::JitProtectorKey;
use crate::scope::{ScopeCell, ScopeFrame, ScopeKind};
pub use crate::session_state::SessionState;
use crate::tables::{AliasTable, FuncTable, FunctionEntry, TrapTable, TrapTrigger};
use crate::value::Value;
use crate::zle_state::ZleState;
pub use crate::zsh_options::{ResolvedOption, resolve_option};

/// Complete, instantiable shell runtime state split into lifecycle-scoped [`CoreState`]
/// and [`SessionState`] with zero process-global mutable state.
///
/// Cold construction via [`Self::new`] performs minimal allocations and no I/O so
/// non-interactive `-fc ':'` startups stay sub-millisecond.
#[derive(Clone, Debug)]
pub struct ShellState {
    pub core: CoreState,
    pub session: SessionState,
}

impl Default for ShellState {
    fn default() -> Self {
        Self::new(DialectId::Zsh, false)
    }
}

impl ShellState {
    /// Creates a minimal, lazily initialized shell state for `dialect` and `interactive`.
    #[must_use]
    pub fn new(dialect: DialectId, interactive: bool) -> Self {
        Self {
            core: CoreState::new(dialect, interactive),
            session: SessionState::new(),
        }
    }

    /// Creates a Zsh non-interactive shell state seeded with exported environment pairs.
    #[must_use]
    pub fn from_env_pairs(pairs: &[(SmallBytes, SmallBytes)]) -> Self {
        Self::from_env_pairs_with(DialectId::Zsh, false, pairs)
    }

    /// Creates a shell state for `dialect`/`interactive` seeded with exported environment pairs.
    #[must_use]
    pub fn from_env_pairs_with(
        dialect: DialectId,
        interactive: bool,
        pairs: &[(SmallBytes, SmallBytes)],
    ) -> Self {
        let mut state = Self::new(dialect, interactive);
        state.import_env_bulk(pairs.len(), |insert| {
            for (k, v) in pairs {
                insert(k.as_bytes(), v.as_bytes());
            }
        });
        state
    }

    /// Bulk-imports exported environment `(key, value)` byte slices with pre-sized interner
    /// and global scope tables and a single epoch update.
    pub fn import_env_bulk(
        &mut self,
        expected_len: usize,
        visit: impl FnOnce(&mut dyn FnMut(&[u8], &[u8])),
    ) {
        if expected_len > 0 && self.core.interner.is_empty() {
            self.core.interner = Arc::new(Interner::with_capacity(expected_len + 32));
        }
        self.core.scopes.reserve_global_env(expected_len);
        let strip_nul = self.core.options.nul_in_scalar() == NulPolicy::StripSilent;
        let interner = Arc::make_mut(&mut self.core.interner);
        let scopes = &mut self.core.scopes;
        let mut seeded = false;
        let mut insert = |kb: &[u8], vb: &[u8]| {
            if kb.is_empty() {
                return;
            }
            let sym = interner.intern(kb);
            let val = if strip_nul && vb.contains(&0) {
                let clean: Vec<u8> = vb.iter().copied().filter(|&b| b != 0).collect();
                SmallBytes::from(clean)
            } else {
                SmallBytes::from_slice(vb)
            };
            scopes.seed_global_env_raw(sym, val);
            seeded = true;
        };
        visit(&mut insert);
        if seeded {
            self.core.scopes.finish_bulk_env_seed();
        }
    }

    /// Drops the requests and the completion menu that an earlier edited line left behind.
    pub fn start_zle_line(&mut self) {
        self.session.ensure_zle_mut().start_line();
        if let Some(comp) = self.session.completion.as_deref_mut() {
            comp.reset_menu();
        }
    }

    /// Borrows the line editor state if initialized.
    #[inline]
    #[must_use]
    pub fn zle_ref(&self) -> Option<&ZleState> {
        self.session.zle_ref()
    }

    /// Lazily initializes and returns a mutable reference to the line editor state.
    #[inline]
    pub fn ensure_zle_mut(&mut self) -> &mut ZleState {
        self.session.ensure_zle_mut()
    }

    /// Borrows the completion state if initialized.
    #[inline]
    #[must_use]
    pub fn completion_ref(&self) -> Option<&CompletionState> {
        self.session.completion_ref()
    }

    /// Lazily initializes and returns a mutable reference to the completion state.
    #[inline]
    pub fn ensure_completion_mut(&mut self) -> &mut CompletionState {
        self.session.ensure_completion_mut()
    }

    /// Creates an isolated logical subshell clone sharing immutable `Arc` tables via O(1)
    /// copy-on-write and incrementing `subshell_depth`.
    #[must_use]
    pub fn fork_logical(&self) -> Self {
        Self {
            core: self.core.fork_logical(),
            session: self.session.fork_logical(),
        }
    }

    /// Interns a raw byte slice in this shell's [`Interner`].
    pub fn intern(&mut self, bytes: &[u8]) -> Symbol {
        if let Some(sym) = self.core.interner.lookup(bytes) {
            return sym;
        }
        Arc::make_mut(&mut self.core.interner).intern(bytes)
    }

    /// Interns a UTF-8 identifier in this shell's [`Interner`].
    pub fn intern_str(&mut self, s: &str) -> Symbol {
        if let Some(sym) = self.core.interner.lookup(s.as_bytes()) {
            return sym;
        }
        Arc::make_mut(&mut self.core.interner).intern_str(s)
    }

    /// Returns a copy-on-write mutable handle to the alias table.
    pub fn aliases_mut(&mut self) -> &mut AliasTable {
        Arc::make_mut(&mut self.core.aliases)
    }

    /// Returns a copy-on-write mutable handle to the function table.
    pub fn functions_mut(&mut self) -> &mut FuncTable {
        Arc::make_mut(&mut self.core.functions)
    }

    /// Projects the active parse-time syntax switches for `osh-parse` and `osh-pattern`.
    #[inline]
    #[must_use]
    pub const fn syntax_view(&self) -> SyntaxOptions {
        self.core.options.syntax_view(self.core.interactive)
    }

    /// Snapshots all shell options (zero-allocation `Copy`).
    #[inline]
    #[must_use]
    pub const fn save_options(&self) -> ShellOptions {
        self.core.options
    }

    /// Restores all shell options from `saved`.
    #[inline]
    pub fn restore_options(&mut self, saved: ShellOptions) {
        self.core.options = saved;
    }

    /// Switches to the default options for `target`, preserving `noexec` and session flags.
    #[inline]
    pub fn switch_dialect_options(&mut self, target: DialectId) {
        self.core
            .options
            .switch_dialect(target, self.core.interactive);
    }

    /// Returns the active [`ShellOptions`].
    #[inline]
    #[must_use]
    pub const fn options(&self) -> &ShellOptions {
        &self.core.options
    }

    /// Returns a mutable reference to the active [`ShellOptions`].
    #[inline]
    pub const fn options_mut(&mut self) -> &mut ShellOptions {
        &mut self.core.options
    }

    /// Returns a read-only [`crate::VarStoreRef`] facade over variables and options.
    #[inline]
    #[must_use]
    pub const fn vars(&self) -> crate::VarStoreRef<'_> {
        crate::VarStoreRef::new(&self.core)
    }

    /// Returns an exclusive [`crate::VarStore`] facade over variables and options.
    #[inline]
    pub const fn vars_mut(&mut self) -> crate::VarStore<'_> {
        crate::VarStore::new(&mut self.core)
    }

    /// Returns a zero-allocation [`osh_core::EvalPolicy`] snapshot for the active shell options.
    #[inline]
    #[must_use]
    pub const fn eval_policy(&self) -> osh_core::EvalPolicy {
        self.core.options.eval_policy()
    }

    /// Returns a compact protector key summarizing state checked before Whole-Function JIT entry.
    #[inline]
    #[must_use]
    pub fn jit_protector_key(&self) -> JitProtectorKey {
        crate::epoch_set::compute_jit_protector_key(self)
    }

    /// Pushes a function scope frame, snapshotting options and traps for `LOCAL_OPTIONS`
    /// and `LOCAL_TRAPS` restoration on exit.
    pub fn push_function_frame(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        positional: Vec<SmallBytes>,
    ) {
        let saved_disabled_patterns = (!self.core.disabled_patterns.is_empty())
            .then(|| Box::new(self.core.disabled_patterns.clone_inner()));
        let fn_name = ((name.0 as usize) < self.core.interner.len())
            .then(|| self.core.interner.resolve_small(name).clone());
        let saved_script_name = if let Some(ref f) = fn_name {
            self.core.script_name.replace(f.clone())
        } else {
            self.core.script_name.clone()
        };
        let function_argzero = self.core.options.get(OptId::FunctionArgzero);
        let saved_arg0 = self
            .core
            .next_arg0
            .take()
            .or_else(|| fn_name.filter(|_| function_argzero))
            .map(|name| std::mem::replace(&mut self.core.arg0, name));
        let saved_traps = (!self.core.traps.is_empty()).then(|| Box::new(self.core.traps.clone()));
        let saved_trap_fns = (!self.core.active_trap_fns.is_empty()).then(|| {
            Box::new(
                self.core
                    .active_trap_fns
                    .iter()
                    .map(|&sym| (sym, self.core.functions.get(sym).cloned()))
                    .collect::<Vec<(Symbol, Option<Arc<FunctionEntry>>)>>(),
            )
        });
        let saved_func_exit_trap = self.core.func_exit_trap.take().map(Box::new);
        let saved_noerrreturn = std::mem::replace(&mut self.core.noerrreturn, 0);
        let frame = self.core.scopes.take_recycled_frame(ScopeKind::Function {
            name,
            dialect,
            positional,
            saved_options: Box::new(self.save_options()),
            saved_traps,
            saved_trap_fns,
            saved_func_exit_trap,
            saved_noerrreturn,
            saved_disabled_patterns,
            saved_arg0,
            saved_script_name,
        });
        self.core.scopes.push_frame(frame);
        if dialect != self.core.options.dialect {
            self.switch_dialect_options(dialect);
        }
    }

    /// Pops the current function scope frame and restores saved options/traps if
    /// `LOCAL_OPTIONS` / `LOCAL_TRAPS` is enabled.
    pub fn pop_function_frame(&mut self) -> Option<ScopeFrame> {
        let mut popped = self.core.scopes.pop_frame()?;
        let popped_depth = self.core.scopes.frames.len();
        if !self.session.zgdbm.bindings.is_empty() {
            self.session.zgdbm.drop_scope_depth(popped_depth);
        }
        if let ScopeKind::Function {
            ref saved_options,
            ref mut saved_traps,
            ref mut saved_trap_fns,
            ref mut saved_func_exit_trap,
            saved_noerrreturn,
            ref mut saved_disabled_patterns,
            ref mut saved_arg0,
            ref mut saved_script_name,
            ..
        } = popped.kind
        {
            self.core.script_name = saved_script_name.take();
            if let Some(prev_arg0) = saved_arg0.take() {
                self.core.arg0 = prev_arg0;
            }
            self.core.func_exit_trap = saved_func_exit_trap.take().map(|b| *b);
            self.core.noerrreturn = saved_noerrreturn;
            let restore_options = self.core.options.local_options()
                || saved_options.dialect != self.core.options.dialect;
            let restore_traps = self.core.options.local_traps();
            let restore_patterns = (!self.core.disabled_patterns.is_empty()
                || saved_disabled_patterns.is_some())
                && self.core.options.get(OptId::LocalPatterns);
            if restore_patterns {
                match saved_disabled_patterns.take() {
                    Some(saved) => self.core.disabled_patterns.replace_from(&saved),
                    None => self.core.disabled_patterns.clear(),
                }
            }
            let prev_ignoreeof = self.core.options.dialect == DialectId::Bash
                && self.core.options.get(OptId::IgnoreEof);
            if restore_options {
                self.restore_options(**saved_options);
                if self.core.options.dialect == DialectId::Bash
                    && !prev_ignoreeof
                    && self.core.options.get(OptId::IgnoreEof)
                {
                    let sym = self.intern_str("IGNOREEOF");
                    if self.core.scopes.get(sym).is_none() {
                        let options = self.core.options;
                        let _ = self.core.scopes.set_var(
                            sym,
                            Value::Scalar(SmallBytes::from("10")),
                            AssignScope::Default,
                            &options,
                        );
                    }
                }
            }
            if restore_traps {
                let keep_posix_exit = self.core.options.get(OptId::PosixTraps);
                let cur_exit_trap = keep_posix_exit
                    .then(|| self.core.traps.get(TrapTrigger::Exit).cloned())
                    .flatten();
                let cur_trapexit_fn = keep_posix_exit
                    .then(|| {
                        self.core
                            .interner
                            .lookup(b"TRAPEXIT")
                            .and_then(|s| self.core.functions.get(s).cloned().map(|e| (s, e)))
                    })
                    .flatten();
                match saved_traps.take() {
                    Some(traps) => self.core.traps = *traps,
                    None => self.core.traps.clear(),
                }
                let prev_active = std::mem::take(&mut self.core.active_trap_fns);
                let saved_list = saved_trap_fns.take().map(|b| *b).unwrap_or_default();
                for sym in prev_active {
                    if !saved_list.iter().any(|(s, _)| *s == sym) {
                        self.functions_mut().remove(sym);
                    }
                }
                for (sym, entry_opt) in saved_list {
                    if let Some(entry) = entry_opt {
                        self.functions_mut().insert_entry(sym, entry);
                        self.record_trap_fn(sym);
                    } else {
                        self.functions_mut().remove(sym);
                    }
                }
                if let Some(action) = cur_exit_trap {
                    self.core.traps.set(TrapTrigger::Exit, action);
                }
                if let Some((sym, entry)) = cur_trapexit_fn {
                    self.functions_mut().insert_entry(sym, entry);
                    self.record_trap_fn(sym);
                }
            }
            if self.core.options.dialect == DialectId::Bash
                && !restore_options
                && let Some(sym) = self.core.interner.lookup(b"BASH_COMPAT")
                && popped.find_slot(sym).is_some()
            {
                let outer = self
                    .core
                    .scopes
                    .get(sym)
                    .and_then(|s| s.value.as_ref())
                    .map(|v| v.to_scalar_bytes(b' '));
                let _ = self.set_bash_compat_from_str(
                    outer.as_ref().map_or(b"".as_slice(), SmallBytes::as_bytes),
                );
            }
        }
        let slots = std::mem::take(&mut popped.slots);
        let index = popped.index.take();
        self.core.scopes.recycle_frame_storage(slots, index);
        Some(popped)
    }

    /// Returns `true` when executing inside any active shell function frame.
    #[inline]
    #[must_use]
    pub fn in_function(&self) -> bool {
        self.enclosing_function().is_some()
    }

    /// The name of the innermost shell function being executed.
    #[must_use]
    pub fn enclosing_function(&self) -> Option<Symbol> {
        self.core
            .scopes
            .frames
            .iter()
            .rev()
            .find_map(|f| match f.kind {
                ScopeKind::Function { name, .. } => Some(name),
                _ => None,
            })
    }

    /// Records `sym` as an active `TRAP*` function so `LOCAL_TRAPS` restores it in O(1) common case.
    pub fn record_trap_fn(&mut self, sym: Symbol) {
        if !self.core.active_trap_fns.contains(&sym) {
            self.core.active_trap_fns.push(sym);
        }
    }

    /// Makes `$pipestatus` hold just the status of the last command.
    pub fn record_single_pipestatus(&mut self) {
        self.core.pipestatus.clear();
        self.core.pipestatus.push(self.core.last_status);
    }

    /// The `TRAP*` function that traps `signal`, under any name of the signal.
    #[must_use]
    pub fn trap_fn(&self, signal: osh_core::Signal) -> Option<Symbol> {
        signal.names().find_map(|name| {
            let sym = self
                .core
                .interner
                .lookup(format!("TRAP{name}").as_bytes())?;
            self.core.functions.contains(sym).then_some(sym)
        })
    }

    /// Removes the function that traps `signal`.
    pub fn remove_trap_fn(&mut self, signal: osh_core::Signal) {
        if let Some(sym) = self.trap_fn(signal) {
            self.functions_mut().remove(sym);
            self.unrecord_trap_fn(sym);
        }
    }

    /// Takes out the traps that a Bash function or subshell does not inherit. `declare -ft` makes
    /// a function inherit those of `set -T`.
    pub fn take_uninherited_traps(&mut self, is_traced: bool) -> TrapTable {
        let errtrace = self.core.options.get(OptId::BashErrTrace);
        let functrace = is_traced || self.core.options.get(OptId::BashFuncTrace);
        self.core.traps.take_uninherited(errtrace, functrace)
    }

    /// Unrecords `sym` from active `TRAP*` functions.
    pub fn unrecord_trap_fn(&mut self, sym: Symbol) {
        self.core.active_trap_fns.retain(|&s| s != sym);
    }

    /// Resets inherited `EXIT` traps when entering a child subshell, pipeline stage, or `$(...)`.
    pub fn reset_subshell_exit_traps(&mut self) {
        if self.core.options.subshell_exit_trap_policy() == SubshellExitTrapPolicy::InheritDeferred
        {
            self.take_uninherited_traps(false);
            self.core
                .traps
                .remove(TrapTrigger::Signal(osh_core::Signal::CHLD));
            self.core.inherited_bash_exit_epoch = self
                .core
                .traps
                .get(TrapTrigger::Exit)
                .map(|_| self.core.traps.epoch());
        } else {
            self.core.traps.remove(TrapTrigger::Exit);
            self.core.inherited_bash_exit_epoch = None;
        }
        self.core.func_exit_trap = None;
        self.session.jobs.mark_inherited_snapshot();
        if let Some(sym) = self.core.interner.lookup(b"TRAPEXIT") {
            self.functions_mut().remove(sym);
            self.unrecord_trap_fn(sym);
        }
    }

    /// Unbinds a Bash coproc's `<name>_PID` variable directly without following namerefs or
    /// checking readonly status (matching GNU Bash `coproc_unsetvars` `makunbound`).
    pub fn unset_bash_coproc_pid_var(&mut self, pid_sym: Symbol) {
        let Some((frame, slot)) = self.core.scopes.find_cell_in_visible_frames(pid_sym) else {
            return;
        };
        if matches!(
            self.core.scopes.frames[frame].slots[slot],
            ScopeCell::UnsetShadow { .. }
        ) {
            return;
        }
        self.core.scopes.note_export_sym(pid_sym);
        self.core.scopes.frames[frame].ensure_index();
        self.core.scopes.frames[frame].slots[slot] = ScopeCell::UnsetShadow { name: pid_sym };
        self.core.scopes.bump_epoch_pub();
        self.core.scopes.mark_export_change(frame);
    }

    /// Returns `true` if a subshell may execute `EXIT` traps on exit (`false` when Bash
    /// inherited the parent's `EXIT` trap without modifying any trap in the subshell).
    #[inline]
    #[must_use]
    pub fn should_run_subshell_exit_trap(&self) -> bool {
        self.core.inherited_bash_exit_epoch != Some(self.core.traps.epoch())
    }

    /// Lazily ties `PATH`/`path` and `FPATH`/`fpath` and populates `fpath` from standard
    /// system Zsh function directories when `fpath` is still empty.
    ///
    /// Safe to call repeatedly: existing `PATH`/`FPATH`/`fpath` bindings are preserved.
    pub fn init_default_fpath(&mut self) {
        let sym_path_upper = self.intern_str("PATH");
        let sym_path_lower = self.intern_str("path");
        let _ = self
            .core
            .scopes
            .tie_vars(sym_path_upper, sym_path_lower, b':', false);
        let sym_fpath_upper = self.intern_str("FPATH");
        let sym_fpath_lower = self.intern_str("fpath");
        let get_val = |sym| self.core.scopes.get(sym).and_then(|s| s.value.as_ref());
        let existing = get_val(sym_fpath_lower)
            .map(Value::as_slice_elements)
            .filter(|v| !v.is_empty())
            .or_else(|| {
                let parts: Vec<_> = get_val(sym_fpath_upper)?
                    .to_scalar_bytes(b':')
                    .as_bytes()
                    .split(|&b| b == b':')
                    .filter(|s| !s.is_empty())
                    .map(SmallBytes::from_slice)
                    .collect();
                (!parts.is_empty()).then_some(parts)
            });
        let options = self.core.options;
        let mut sync_lower = existing.is_none();
        if self.core.fpath.is_empty() {
            self.core.fpath =
                existing.unwrap_or_else(crate::zsh_options::discover_system_fpath_dirs);
            sync_lower = sync_lower && !self.core.fpath.is_empty();
        }
        if sync_lower {
            let _ = self.core.scopes.set_var(
                sym_fpath_lower,
                Value::DenseArray(self.core.fpath.clone()),
                AssignScope::Global,
                &options,
            );
        }
        let _ = self
            .core
            .scopes
            .tie_vars(sym_fpath_upper, sym_fpath_lower, b':', false);
    }

    /// Seeds the parameters and aliases that the dialect starts with, preserving any
    /// preexisting environment or alias bindings.
    pub fn init_defaults(&mut self) {
        let shlvl_sym = self.intern_str("SHLVL");
        let cur_shlvl = self
            .core
            .scopes
            .get(shlvl_sym)
            .and_then(|s| s.value.as_ref())
            .map_or(0, |v| {
                crate::special_vars::parse_shlvl_strtol(v.to_scalar_bytes(b' ').as_bytes())
            });
        let options = self.core.options;
        let is_zsh = options.dialect == DialectId::Zsh;
        let next_shlvl = cur_shlvl.saturating_add(1);
        let shlvl = i64::from(if options.dialect == DialectId::Bash {
            next_shlvl.max(0)
        } else {
            next_shlvl
        });
        if is_zsh {
            self.core.scopes.seed_global_special_int(shlvl_sym, shlvl);
        } else {
            let shlvl = Value::Scalar(SmallBytes::from(shlvl.to_string()));
            self.seed("SHLVL", shlvl, crate::VarFlags::EXPORT);
        }
        let params: &[(&str, &str)] = if is_zsh {
            &[("NULLCMD", "cat"), ("READNULLCMD", "more")]
        } else {
            &[("PS4", "+ ")]
        };
        for &(name, val) in params {
            let sym = self.intern_str(name);
            if self.core.scopes.get(sym).is_none() {
                let _ = self.core.scopes.set_var(
                    sym,
                    Value::Scalar(SmallBytes::from(val)),
                    AssignScope::Global,
                    &options,
                );
            }
        }
        if !is_zsh {
            return;
        }
        for (alias_name, exp) in [("run-help", "man"), ("which-command", "whence")] {
            let sym = self.intern_str(alias_name);
            if self.core.aliases.get_normal(sym).is_none() {
                self.aliases_mut().set_normal(sym, SmallBytes::from(exp));
            }
        }
        self.tie_watch_vars();
    }

    /// Ties `WATCH` (colon-delimited scalar) and `watch` (array) as special Zsh parameters.
    pub fn tie_watch_vars(&mut self) {
        let sym_upper = self.intern_str("WATCH");
        let sym_lower = self.intern_str("watch");
        let _ = self.core.scopes.tie_vars(sym_upper, sym_lower, b':', false);
        for cell in &mut self.core.scopes.frames[crate::GLOBAL_FRAME_IDX].slots {
            if let crate::ScopeCell::Slot(slot) = cell
                && (slot.name == sym_upper || slot.name == sym_lower)
            {
                slot.flags.insert(crate::VarFlags::SPECIAL);
            }
        }
    }
}
