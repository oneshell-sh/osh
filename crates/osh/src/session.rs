//! `ShellSession` composition root, `AliasAdapter`, and `EvalHost` implementation for `osh`.

use std::collections::HashMap;
use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, Interner, NulFreeBytes, SmallBytes, SourceId};
use osh_frontend::{AliasLookup, DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::HirUnit;
use osh_parse_zsh::ZshFrontend;
use osh_state::{AliasTable, ShellState, TrapAction, TrapTrigger};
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

/// Fingerprint-cached owned alias snapshot so parsing can borrow `&dyn AliasLookup`
/// simultaneously with `&mut Interner` without cloning `Interner`.
#[derive(Default, Debug)]
struct AliasSnapshot {
    fingerprint: u64,
    normal: HashMap<SmallBytes, SmallBytes>,
    global: HashMap<SmallBytes, SmallBytes>,
    suffix: HashMap<SmallBytes, SmallBytes>,
}

impl AliasSnapshot {
    fn sync(&mut self, table: &AliasTable, interner: &Interner) {
        let fp = table.fingerprint();
        if self.fingerprint == fp {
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
}

/// Host driver implementing [`EvalHost`] for recursive `eval`, `source`, and `emulate -c`.
#[derive(Default, Debug)]
struct SessionHost {
    frontend: ZshFrontend,
    aliases: AliasSnapshot,
    next_source_id: u32,
    jit_enabled: bool,
}

impl SessionHost {
    fn alloc_source_id(&mut self) -> SourceId {
        let id = SourceId(self.next_source_id);
        self.next_source_id = self.next_source_id.wrapping_add(1);
        id
    }

    fn eval_incremental<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let source_id = self.alloc_source_id();
        let mut cursor = SourceCursor::new(source_id, source);
        let mut last_status = state.last_status;

        loop {
            let syntax_opts = state.syntax;
            let parsed = if state.aliases.is_empty() {
                let view = SyntaxView::with_options(&syntax_opts);
                let interner = Arc::make_mut(&mut state.interner);
                self.frontend.parse_next_unit(&mut cursor, &view, interner)
            } else {
                self.aliases.sync(&state.aliases, &state.interner);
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
        let mut nested_vm = ShellVm::new_lazy_jit(self.jit_enabled);
        let mut builtins = BuiltinRegistry::new();
        let res = self.eval_incremental(state, world, &mut nested_vm, &mut builtins, source);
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
        let res = self.eval_bytes(state, world, target_dialect, &bytes);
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
        let mut nested_vm = ShellVm::new_lazy_jit(self.jit_enabled);
        let mut builtins = BuiltinRegistry::new();
        nested_vm.exec_hir(state, world, &mut builtins, self, unit)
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
    vm: ShellVm,
    builtins: BuiltinRegistry,
    host: SessionHost,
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
            },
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
        Self {
            state: ShellState::from_env_pairs_with(dialect, interactive, pairs),
            world,
            vm: ShellVm::new_lazy_jit(true),
            builtins: BuiltinRegistry::new(),
            host: SessionHost {
                frontend: ZshFrontend::new(),
                aliases: AliasSnapshot::default(),
                next_source_id: 0,
                jit_enabled: true,
            },
        }
    }

    /// Enables or disables optional Tier-2 JIT compilation (`--no-jit`).
    #[inline]
    pub fn set_jit_enabled(&mut self, enabled: bool) {
        self.host.jit_enabled = enabled;
        self.vm.set_jit_enabled(enabled);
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

    /// Evaluates shell source bytes incrementally, updating `SyntaxView` between top-level commands.
    pub fn eval_source(&mut self, source: &[u8]) -> ExitStatus {
        let res = self.host.eval_incremental(
            &mut self.state,
            &mut self.world,
            &mut self.vm,
            &mut self.builtins,
            source,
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
                let status = self.eval_source(&bytes);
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
            let _ = self.eval_source(&bytes);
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
        if let Some(sym) = self.state.interner.lookup(b"zshexit")
            && self.state.functions.contains(sym)
        {
            let _ = self
                .host
                .eval_bytes(&mut self.state, &mut self.world, dialect, b"zshexit");
        }
        let hooks = self.state.hooks.zshexit.clone();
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
            Err(
                VmError::Exit(status)
                | VmError::Control(ControlFlow::Exit(status) | ControlFlow::Return(status)),
            ) => {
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
                self.state.last_status = ExitStatus::MISUSE;
                ExitStatus::MISUSE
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
    let mut buf = [0u8; 4096];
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
