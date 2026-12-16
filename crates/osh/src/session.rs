//! `ShellSession` composition root, `AliasAdapter`, and `EvalHost` implementation for `osh`.

use std::collections::HashMap;
use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, Interner, NulFreeBytes, SmallBytes, SourceId};
use osh_frontend::{AliasLookup, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::HirUnit;
use osh_parse_zsh::ZshFrontend;
use osh_state::{AliasChangeKind, AliasTable, ShellState, TrapAction, TrapTrigger};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError};

/// Read-only adapter exposing [`AliasTable`] through [`AliasLookup`] for `osh-frontend`.
#[derive(Debug)]
pub struct AliasAdapter<'a> {
    table: &'a AliasTable,
    interner: &'a Interner,
}

impl<'a> AliasAdapter<'a> {
    /// Creates an [`AliasAdapter`] borrowing `table` and `interner`.
    #[inline]
    #[must_use]
    pub const fn new(table: &'a AliasTable, interner: &'a Interner) -> Self {
        Self { table, interner }
    }
}

impl AliasLookup for AliasAdapter<'_> {
    #[inline]
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        let sym = self.interner.lookup(name)?;
        self.table.get_normal(sym).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        let sym = self.interner.lookup(name)?;
        self.table.get_global(sym).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]> {
        let sym = self.interner.lookup(ext)?;
        self.table.get_suffix(sym).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        self.table.fingerprint()
    }
}

/// Fingerprint- and delta-cached owned alias snapshot so parsing can borrow `&dyn AliasLookup`
/// simultaneously with `&mut Interner` in O(1) amortized time per alias definition.
#[derive(Default, Debug)]
struct AliasSnapshot {
    fingerprint: u64,
    sync_epoch: u64,
    sync_cursor: usize,
    initialized: bool,
    normal: HashMap<SmallBytes, SmallBytes>,
    global: HashMap<SmallBytes, SmallBytes>,
    suffix: HashMap<SmallBytes, SmallBytes>,
    disabled_reswords: std::collections::HashSet<SmallBytes>,
}

impl AliasSnapshot {
    fn sync(&mut self, table: &AliasTable, interner: &Interner) {
        let fp = table.fingerprint();
        let (epoch, cursor) = table.sync_cursor();
        if self.initialized
            && self.fingerprint == fp
            && self.sync_epoch == epoch
            && self.sync_cursor == cursor
        {
            return;
        }
        if self.initialized
            && let Some(changes) = table.changes_since(self.sync_epoch, self.sync_cursor)
        {
            for (kind, sym) in changes {
                let Some(name) = interner.try_resolve(sym) else {
                    continue;
                };
                match kind {
                    AliasChangeKind::Normal => match table.get_normal(sym) {
                        Some(val) => {
                            self.normal
                                .insert(SmallBytes::from_slice(name), val.clone());
                        }
                        None => {
                            self.normal.remove(name);
                        }
                    },
                    AliasChangeKind::Global => match table.get_global(sym) {
                        Some(val) => {
                            self.global
                                .insert(SmallBytes::from_slice(name), val.clone());
                        }
                        None => {
                            self.global.remove(name);
                        }
                    },
                    AliasChangeKind::Suffix => match table.get_suffix(sym) {
                        Some(val) => {
                            self.suffix
                                .insert(SmallBytes::from_slice(name), val.clone());
                        }
                        None => {
                            self.suffix.remove(name);
                        }
                    },
                }
            }
            self.fingerprint = fp;
            self.sync_epoch = epoch;
            self.sync_cursor = cursor;
            return;
        }

        self.normal.clear();
        self.global.clear();
        self.suffix.clear();
        for (&sym, val) in &table.normal {
            if let Some(name) = interner.try_resolve(sym) {
                self.normal
                    .insert(SmallBytes::from_slice(name), val.clone());
            }
        }
        for (&sym, val) in &table.global {
            if let Some(name) = interner.try_resolve(sym) {
                self.global
                    .insert(SmallBytes::from_slice(name), val.clone());
            }
        }
        for (&sym, val) in &table.suffix {
            if let Some(name) = interner.try_resolve(sym) {
                self.suffix
                    .insert(SmallBytes::from_slice(name), val.clone());
            }
        }
        self.fingerprint = fp;
        self.sync_epoch = epoch;
        self.sync_cursor = cursor;
        self.initialized = true;
    }
}

impl AliasLookup for AliasSnapshot {
    #[inline]
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        self.normal.get(name).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        self.global.get(name).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]> {
        self.suffix.get(ext).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    #[inline]
    fn is_resword_disabled(&self, name: &[u8]) -> bool {
        self.disabled_reswords.contains(name)
    }
}

/// Maximum number of warm nested [`ShellVm`] instances cached in [`SessionHost`].
const MAX_POOLED_VMS: usize = 8;

/// Host driver implementing [`EvalHost`] for recursive `eval`, `source`, and `emulate -c`.
#[derive(Default, Debug)]
pub(crate) struct SessionHost {
    frontend: ZshFrontend,
    aliases: AliasSnapshot,
    next_source_id: u32,
    jit_enabled: bool,
    vm_pool: Vec<ShellVm>,
}

impl SessionHost {
    fn alloc_source_id(&mut self) -> SourceId {
        let id = SourceId(self.next_source_id);
        self.next_source_id = self.next_source_id.wrapping_add(1);
        id
    }

    fn take_vm(&mut self) -> ShellVm {
        let mut vm = self
            .vm_pool
            .pop()
            .unwrap_or_else(|| ShellVm::new_lazy_jit(self.jit_enabled));
        vm.set_jit_enabled(self.jit_enabled);
        vm
    }

    fn return_vm(&mut self, vm: ShellVm) {
        if self.vm_pool.len() < MAX_POOLED_VMS {
            self.vm_pool.push(vm);
        }
    }

    pub(crate) fn eval_incremental<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
        force_comments: bool,
    ) -> Result<ExitStatus, VmError> {
        let source_id = self.alloc_source_id();
        let mut cursor = SourceCursor::new(source_id, source);
        let mut last_status = state.last_status;

        loop {
            let mut syntax_opts = state.syntax;
            if force_comments {
                syntax_opts.interactive_comments = true;
            }
            let parsed = if state.aliases.is_empty() && state.disabled_reswords.is_empty() {
                let view = SyntaxView::with_options(&syntax_opts);
                let interner = Arc::make_mut(&mut state.interner);
                self.frontend.parse_next_unit(&mut cursor, &view, interner)
            } else {
                self.aliases.sync(&state.aliases, &state.interner);
                if self.aliases.disabled_reswords.len() != state.disabled_reswords.len()
                    || !state
                        .disabled_reswords
                        .iter()
                        .all(|k| self.aliases.disabled_reswords.contains(k))
                {
                    self.aliases.disabled_reswords =
                        state.disabled_reswords.iter().cloned().collect();
                }
                let view = SyntaxView::new(&syntax_opts, &self.aliases);
                let interner = Arc::make_mut(&mut state.interner);
                self.frontend.parse_next_unit(&mut cursor, &view, interner)
            };

            let unit = match parsed {
                Ok(Some(u)) => u,
                Ok(None) => break,
                Err(diag) => return Err(VmError::SyntaxError(diag.to_string())),
            };

            last_status = vm.exec_hir_arc(state, world, builtins, self, Arc::new(unit))?;
            state.last_status = last_status;
        }
        Ok(last_status)
    }

    /// Parses all top-level statements in `source` up front using the current `SyntaxView`
    /// before executing them (matching Zsh `execstring` for `-c` and `eval`).
    pub(crate) fn eval_batch<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
        force_comments: bool,
    ) -> Result<ExitStatus, VmError> {
        let source_id = self.alloc_source_id();
        let mut cursor = SourceCursor::new(source_id, source);
        let mut syntax_opts = state.syntax;
        if force_comments {
            syntax_opts.interactive_comments = true;
        }
        let mut units = Vec::new();
        if state.aliases.is_empty() && state.disabled_reswords.is_empty() {
            let view = SyntaxView::with_options(&syntax_opts);
            let interner = Arc::make_mut(&mut state.interner);
            while let Some(u) = self
                .frontend
                .parse_next_unit(&mut cursor, &view, interner)
                .map_err(|d| VmError::SyntaxError(d.to_string()))?
            {
                units.push(u);
            }
        } else {
            self.aliases.sync(&state.aliases, &state.interner);
            if self.aliases.disabled_reswords.len() != state.disabled_reswords.len()
                || !state
                    .disabled_reswords
                    .iter()
                    .all(|k| self.aliases.disabled_reswords.contains(k))
            {
                self.aliases.disabled_reswords = state.disabled_reswords.iter().cloned().collect();
            }
            let view = SyntaxView::new(&syntax_opts, &self.aliases);
            let interner = Arc::make_mut(&mut state.interner);
            while let Some(u) = self
                .frontend
                .parse_next_unit(&mut cursor, &view, interner)
                .map_err(|d| VmError::SyntaxError(d.to_string()))?
            {
                units.push(u);
            }
        }
        let mut last_status = state.last_status;
        for unit in units {
            last_status = vm.exec_hir_arc(state, world, builtins, self, Arc::new(unit))?;
            state.last_status = last_status;
        }
        Ok(last_status)
    }
}

impl<W: OsWorld> EvalHost<W> for SessionHost {
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let prev_dialect = state.policy.dialect;
        if prev_dialect != dialect {
            state.policy_mut().dialect = dialect;
        }
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = self.eval_batch(state, world, &mut nested_vm, &mut builtins, source, false);
        self.return_vm(nested_vm);
        if state.policy.dialect != prev_dialect {
            state.policy_mut().dialect = prev_dialect;
        }
        res
    }

    fn source_file(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        path: &SmallBytes,
        dialect: Option<DialectId>,
        args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        let bytes = read_file_via_world(world, path.as_bytes())?;
        let target_dialect = dialect.unwrap_or(state.policy.dialect);
        let prev_comments = state.syntax.interactive_comments;
        let prev_source = state.current_source_file.replace(path.clone());
        let prev_script_name = state.script_name.replace(path.clone());
        let prev_arg0 = if state.get_zsh_option("function_argzero").unwrap_or(true) {
            Some(std::mem::replace(&mut state.arg0, path.clone()))
        } else {
            None
        };
        let prev_positional = if args.is_empty() {
            None
        } else {
            let old = state.scopes.positional_params().to_vec();
            state.scopes.set_positional_params(args.to_vec());
            Some(old)
        };
        state.syntax.interactive_comments = true;
        let prev_dialect = state.policy.dialect;
        if prev_dialect != target_dialect {
            state.policy_mut().dialect = target_dialect;
        }
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = self.eval_incremental(state, world, &mut nested_vm, &mut builtins, &bytes, true);
        self.return_vm(nested_vm);
        if state.policy.dialect != prev_dialect {
            state.policy_mut().dialect = prev_dialect;
        }
        state.syntax.interactive_comments = prev_comments;
        state.current_source_file = prev_source;
        state.script_name = prev_script_name;
        if let Some(prev) = prev_arg0 {
            state.arg0 = prev;
        }
        if let Some(old) = prev_positional {
            state.scopes.set_positional_params(old);
        }
        match res {
            Err(VmError::Control(ControlFlow::Return(status))) => {
                state.last_status = status;
                Ok(status)
            }
            other => other,
        }
    }

    fn exec_hir_unit(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = nested_vm.exec_hir(state, world, &mut builtins, self, unit);
        self.return_vm(nested_vm);
        res
    }
}

/// Complete `osh` shell session wiring [`ShellState`], [`ZshFrontend`], [`ShellVm`],
/// [`BuiltinRegistry`], and [`OsWorld`].
///
/// Cold startup (`ShellSession::new_fast`) keeps Tier-2 JIT uninitialized so `-fc ':'`
/// touches minimal memory pages and completes in sub-millisecond time.
#[derive(Debug)]
pub struct ShellSession<W: OsWorld> {
    pub state: ShellState,
    pub world: W,
    pub(crate) vm: ShellVm,
    pub(crate) builtins: BuiltinRegistry,
    pub(crate) host: SessionHost,
    exit_requested: bool,
}

impl<W: OsWorld> ShellSession<W> {
    /// Creates a fast, minimal session with no environment scan and lazy JIT initialization.
    #[must_use]
    pub fn new_fast(world: W, dialect: DialectId, interactive: bool) -> Self {
        Self {
            state: ShellState::new(dialect, interactive),
            world,
            vm: ShellVm::new_lazy_jit(true),
            builtins: BuiltinRegistry::new(),
            host: SessionHost {
                frontend: ZshFrontend::new(),
                aliases: AliasSnapshot::default(),
                next_source_id: 0,
                jit_enabled: true,
                vm_pool: Vec::new(),
            },
            exit_requested: false,
        }
    }

    /// Creates a session seeded with exported `(key, value)` environment pairs.
    #[must_use]
    pub fn from_env_pairs(
        world: W,
        dialect: DialectId,
        interactive: bool,
        pairs: &[(SmallBytes, SmallBytes)],
    ) -> Self {
        let mut state = ShellState::from_env_pairs_with(dialect, interactive, pairs);
        state.init_zsh_defaults();
        Self {
            state,
            world,
            vm: ShellVm::new_lazy_jit(true),
            builtins: BuiltinRegistry::new(),
            host: SessionHost {
                frontend: ZshFrontend::new(),
                aliases: AliasSnapshot::default(),
                next_source_id: 0,
                jit_enabled: true,
                vm_pool: Vec::new(),
            },
            exit_requested: false,
        }
    }

    /// Returns `true` when an evaluated command explicitly requested shell termination (`exit`).
    #[inline]
    #[must_use]
    pub const fn should_exit(&self) -> bool {
        self.exit_requested
    }

    /// Enables or disables optional Tier-2 JIT compilation (`--no-jit`).
    #[inline]
    pub fn set_jit_enabled(&mut self, enabled: bool) {
        self.host.jit_enabled = enabled;
        self.vm.set_jit_enabled(enabled);
        for vm in &mut self.host.vm_pool {
            vm.set_jit_enabled(enabled);
        }
    }

    /// Returns whether Tier-2 JIT compilation is permitted for hot loops/functions.
    #[inline]
    #[must_use]
    pub const fn jit_enabled(&self) -> bool {
        self.host.jit_enabled
    }

    /// Sets `$0` and positional parameters `$1..$N`.
    pub fn set_invocation_args(&mut self, arg0: SmallBytes, positional: Vec<SmallBytes>) {
        self.state.arg0 = arg0.clone();
        self.state.zsh_argzero = arg0;
        self.state.scopes.set_positional_params(positional);
    }

    /// Evaluates a `-c` command string by parsing all top-level units up front (matching Zsh `-c`).
    pub fn eval_command_string(&mut self, source: &[u8]) -> ExitStatus {
        let res = self.host.eval_batch(
            &mut self.state,
            &mut self.world,
            &mut self.vm,
            &mut self.builtins,
            source,
            false,
        );
        self.handle_eval_result(res)
    }

    /// Evaluates shell source bytes incrementally, updating `SyntaxView` between top-level commands.
    pub fn eval_source(&mut self, source: &[u8]) -> ExitStatus {
        self.eval_source_with_comments(source, false)
    }

    fn eval_source_with_comments(&mut self, source: &[u8], force_comments: bool) -> ExitStatus {
        let res = self.host.eval_incremental(
            &mut self.state,
            &mut self.world,
            &mut self.vm,
            &mut self.builtins,
            source,
            force_comments,
        );
        self.handle_eval_result(res)
    }

    /// Reads and executes a script file via [`OsWorld`].
    pub fn run_file(&mut self, path: &[u8]) -> ExitStatus {
        match read_file_via_world(&mut self.world, path) {
            Ok(bytes) => {
                let path_sb = SmallBytes::from_slice(path);
                let prev_comments = self.state.syntax.interactive_comments;
                let prev_source = self.state.current_source_file.replace(path_sb);
                self.state.syntax.interactive_comments = true;
                let status = self.eval_source_with_comments(&bytes, true);
                self.state.syntax.interactive_comments = prev_comments;
                self.state.current_source_file = prev_source;
                status
            }
            Err(err) => {
                write_session_stderr(
                    &mut self.world,
                    &format!("{}: {err}", String::from_utf8_lossy(path)),
                );
                self.state.last_status = ExitStatus::NOT_FOUND;
                ExitStatus::NOT_FOUND
            }
        }
    }

    /// Reads all commands from standard input (FD 0) and executes them incrementally.
    pub fn run_stdin(&mut self) -> ExitStatus {
        let mut input = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match self.world.read_fd(Fd::STDIN, &mut buf) {
                Ok(0) => break,
                Ok(n) => input.extend_from_slice(&buf[..n]),
                Err(e) if e.is_interrupted() => continue,
                Err(e) => {
                    write_session_stderr(&mut self.world, &format!("stdin read error: {e}"));
                    self.state.last_status = ExitStatus::FAILURE;
                    return ExitStatus::FAILURE;
                }
            }
        }
        self.eval_source(&input)
    }

    /// Sources `path` silently if it exists and is readable (used for `~/.zshenv`, `~/.zshrc`).
    pub fn source_rc_if_exists(&mut self, path: &[u8]) {
        if let Ok(bytes) = read_file_via_world(&mut self.world, path) {
            let path_sb = SmallBytes::from_slice(path);
            let prev_comments = self.state.syntax.interactive_comments;
            let prev_source = self.state.current_source_file.replace(path_sb.clone());
            let prev_script_name = self.state.script_name.replace(path_sb.clone());
            let prev_arg0 = if self
                .state
                .get_zsh_option("function_argzero")
                .unwrap_or(true)
            {
                Some(std::mem::replace(&mut self.state.arg0, path_sb))
            } else {
                None
            };
            self.state.syntax.interactive_comments = true;
            let _ = self.eval_source_with_comments(&bytes, true);
            self.state.syntax.interactive_comments = prev_comments;
            self.state.current_source_file = prev_source;
            self.state.script_name = prev_script_name;
            if let Some(prev) = prev_arg0 {
                self.state.arg0 = prev;
            }
        }
    }

    /// Runs registered `EXIT` trap and `zshexit` hooks once before process exit.
    pub fn run_exit_traps(&mut self) -> ExitStatus {
        let exit_status = self.state.last_status;
        if let Some(TrapAction::Run { source, dialect }) =
            self.state.traps.remove(TrapTrigger::Exit)
        {
            let res =
                self.host
                    .eval_bytes(&mut self.state, &mut self.world, dialect, source.as_bytes());
            if let Err(VmError::Exit(explicit) | VmError::Control(ControlFlow::Exit(explicit))) =
                res
            {
                self.state.last_status = explicit;
                return explicit;
            }
        }
        let dialect = self.state.policy.dialect;
        if let Some(sym) = self.state.interner.lookup(b"TRAPEXIT")
            && (self.state.functions.contains(sym) || self.state.autoloads.contains(sym))
        {
            let res = self
                .host
                .eval_bytes(&mut self.state, &mut self.world, dialect, b"TRAPEXIT");
            if let Err(VmError::Exit(explicit) | VmError::Control(ControlFlow::Exit(explicit))) =
                res
            {
                self.state.last_status = explicit;
                return explicit;
            }
        }
        if let Some(sym) = self.state.interner.lookup(b"zshexit")
            && self.state.functions.contains(sym)
        {
            let _ = self
                .host
                .eval_bytes(&mut self.state, &mut self.world, dialect, b"zshexit");
        }
        let mut hooks = self.state.hooks.zshexit.clone();
        if let Some(arr_sym) = self.state.interner.lookup(b"zshexit_functions")
            && let Some(slot) = self.state.scopes.get(arr_sym, self.state.policy.scope_mode)
            && let Some(val) = slot.value.as_ref()
        {
            for elem in val.as_slice_elements() {
                if !elem.is_empty() && !hooks.contains(&elem) {
                    hooks.push(elem);
                }
            }
        }
        for hook in hooks {
            if let Some(sym) = self.state.interner.lookup(hook.as_bytes())
                && self.state.functions.contains(sym)
            {
                let _ = self.host.eval_bytes(
                    &mut self.state,
                    &mut self.world,
                    dialect,
                    hook.as_bytes(),
                );
            }
        }
        self.state.last_status = exit_status;
        exit_status
    }

    fn handle_eval_result(&mut self, res: Result<ExitStatus, VmError>) -> ExitStatus {
        match res {
            Ok(status) => {
                self.state.last_status = status;
                status
            }
            Err(VmError::Exit(status) | VmError::Control(ControlFlow::Exit(status))) => {
                self.exit_requested = true;
                self.state.last_status = status;
                status
            }
            Err(VmError::Control(ControlFlow::Return(status))) => {
                self.state.last_status = status;
                status
            }
            Err(VmError::Control(
                ControlFlow::Break(_) | ControlFlow::Continue(_) | ControlFlow::Normal,
            )) => {
                self.state.last_status = ExitStatus::SUCCESS;
                ExitStatus::SUCCESS
            }
            Err(VmError::SyntaxError(msg)) => {
                write_session_stderr(&mut self.world, &msg);
                let code = if self.state.policy.dialect == DialectId::Zsh {
                    ExitStatus::FAILURE
                } else {
                    ExitStatus::MISUSE
                };
                self.state.last_status = code;
                code
            }
            Err(err) => {
                write_session_stderr(&mut self.world, &err.to_string());
                self.state.last_status = ExitStatus::FAILURE;
                ExitStatus::FAILURE
            }
        }
    }
}

fn read_file_via_world<W: OsWorld>(world: &mut W, path: &[u8]) -> Result<Vec<u8>, VmError> {
    let nfb = NulFreeBytes::new(path)
        .map_err(|_| VmError::Runtime("path contains interior NUL".to_owned()))?;
    let fd = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 32768];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(e) => {
                let _ = world.close_fd(fd);
                return Err(VmError::Sys(e));
            }
        }
    }
    let _ = world.close_fd(fd);
    Ok(out)
}

fn write_session_stderr<W: OsWorld>(world: &mut W, msg: &str) {
    let mut line = Vec::with_capacity(msg.len() + 6);
    line.extend_from_slice(b"osh: ");
    line.extend_from_slice(msg.as_bytes());
    line.push(b'\n');
    let mut slice = line.as_slice();
    while !slice.is_empty() {
        match world.write_fd(Fd::STDERR, slice) {
            Ok(0) => break,
            Ok(n) => slice = &slice[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
}
