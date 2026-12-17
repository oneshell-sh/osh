//! `ShellSession` composition root, `AliasAdapter`, and `EvalHost` implementation for `osh`.

use std::path::PathBuf;
use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes, SourceId};
use osh_frontend::{DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::HirUnit;
use osh_parse_zsh::ZshFrontend;
use osh_state::{ShellState, TrapAction, TrapTrigger};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError};

pub use crate::alias_snapshot::AliasAdapter;
use crate::alias_snapshot::AliasSnapshot;
use crate::hir_cache::{
    CacheMode, HirDiskCache, RecordedUnit, compute_cache_key, disabled_reswords_fp,
};

/// Maximum number of warm nested [`ShellVm`] instances cached in [`SessionHost`].
const MAX_POOLED_VMS: usize = 8;

/// Host driver implementing [`EvalHost`] for recursive `eval`, `source`, and `emulate -c`.
#[derive(Default, Debug)]
pub(crate) struct SessionHost {
    frontend: ZshFrontend,
    aliases: AliasSnapshot,
    hir_cache: HirDiskCache,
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

    #[inline]
    fn current_alias_content_fp(&mut self, state: &ShellState) -> u64 {
        if state.aliases.is_empty() {
            0
        } else {
            self.aliases.sync(&state.aliases, &state.interner);
            self.aliases.content_fingerprint()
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

        let mut cache_miss_key: Option<String> = None;
        if self.hir_cache.is_eligible(source.len()) {
            let mut init_opts = state.syntax;
            if force_comments {
                init_opts.interactive_comments = true;
            }
            let init_alias_fp = self.current_alias_content_fp(state);
            let init_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
            let key = compute_cache_key(
                CacheMode::Incremental,
                source,
                init_opts,
                init_alias_fp,
                init_dis_fp,
                force_comments,
            );
            if let Some(cached_units) =
                self.hir_cache
                    .load(&key, source, source_id, Arc::make_mut(&mut state.interner))
            {
                let mut fallback_pos: Option<usize> = None;
                let mut last_end_and_comments: Option<(u32, bool)> = None;
                for cu in cached_units {
                    let mut cur_opts = state.syntax;
                    if force_comments {
                        cur_opts.interactive_comments = true;
                    }
                    let cur_alias_fp = self.current_alias_content_fp(state);
                    let cur_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
                    if cur_opts == cu.syntax_opts
                        && cur_alias_fp == cu.alias_fingerprint
                        && cur_dis_fp == cu.disabled_reswords_fp
                    {
                        last_end_and_comments =
                            Some((cu.end_byte, cu.syntax_opts.interactive_comments));
                        last_status =
                            vm.exec_hir_arc(state, world, builtins, self, Arc::new(cu.unit))?;
                        state.last_status = last_status;
                    } else {
                        fallback_pos = Some(cu.start_byte as usize);
                        break;
                    }
                }
                if fallback_pos.is_none()
                    && let Some((end_byte, prev_comments)) = last_end_and_comments
                    && (end_byte as usize) < source.len()
                {
                    let cur_comments = force_comments || state.syntax.interactive_comments;
                    if cur_comments != prev_comments {
                        fallback_pos = Some(end_byte as usize);
                    }
                }
                match fallback_pos {
                    None => return Ok(last_status),
                    Some(pos) => cursor.set_pos(pos),
                }
            } else {
                cache_miss_key = Some(key);
            }
        }

        let mut recorded: Vec<RecordedUnit> = Vec::new();
        loop {
            let start_byte = cursor.pos() as u32;
            let mut syntax_opts = state.syntax;
            if force_comments {
                syntax_opts.interactive_comments = true;
            }
            let (parsed, cur_alias_fp) =
                if state.aliases.is_empty() && state.disabled_reswords.is_empty() {
                    let view = SyntaxView::with_options(&syntax_opts);
                    let interner = Arc::make_mut(&mut state.interner);
                    (
                        self.frontend.parse_next_unit(&mut cursor, &view, interner),
                        0,
                    )
                } else {
                    self.aliases.sync(&state.aliases, &state.interner);
                    let alias_fp = self.aliases.content_fingerprint();
                    self.aliases
                        .sync_disabled_reswords(&state.disabled_reswords);
                    let view = SyntaxView::new(&syntax_opts, &self.aliases);
                    let interner = Arc::make_mut(&mut state.interner);
                    (
                        self.frontend.parse_next_unit(&mut cursor, &view, interner),
                        alias_fp,
                    )
                };

            let unit = match parsed {
                Ok(Some(u)) => u,
                Ok(None) => break,
                Err(diag) => return Err(VmError::SyntaxError(diag.to_string())),
            };

            let unit_arc = Arc::new(unit);
            if cache_miss_key.is_some() {
                let end_byte = cursor.pos().max(start_byte as usize) as u32;
                recorded.push(RecordedUnit {
                    start_byte,
                    end_byte,
                    syntax_opts,
                    alias_fingerprint: cur_alias_fp,
                    disabled_reswords_fp: disabled_reswords_fp(&state.disabled_reswords),
                    unit: Arc::clone(&unit_arc),
                });
            }

            last_status = vm.exec_hir_arc(state, world, builtins, self, unit_arc)?;
            state.last_status = last_status;
        }

        if let Some(key) = cache_miss_key {
            self.hir_cache
                .store_recorded(&key, &recorded, &state.interner);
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

        let mut cache_miss_key: Option<String> = None;
        let mut init_alias_fp = 0u64;
        let mut init_dis_fp = 0u64;
        if self.hir_cache.is_eligible(source.len()) {
            init_alias_fp = self.current_alias_content_fp(state);
            init_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
            let key = compute_cache_key(
                CacheMode::Batch,
                source,
                syntax_opts,
                init_alias_fp,
                init_dis_fp,
                force_comments,
            );
            if let Some(cached_units) =
                self.hir_cache
                    .load(&key, source, source_id, Arc::make_mut(&mut state.interner))
            {
                let mut last_status = state.last_status;
                for cu in cached_units {
                    last_status =
                        vm.exec_hir_arc(state, world, builtins, self, Arc::new(cu.unit))?;
                    state.last_status = last_status;
                }
                return Ok(last_status);
            }
            cache_miss_key = Some(key);
        }

        let mut units: Vec<Arc<HirUnit>> = Vec::new();
        let mut recorded: Vec<RecordedUnit> = Vec::new();
        let record = cache_miss_key.is_some();
        let use_aliases = !state.aliases.is_empty() || !state.disabled_reswords.is_empty();
        if use_aliases {
            self.aliases.sync(&state.aliases, &state.interner);
            self.aliases
                .sync_disabled_reswords(&state.disabled_reswords);
        }
        let view = if use_aliases {
            SyntaxView::new(&syntax_opts, &self.aliases)
        } else {
            SyntaxView::with_options(&syntax_opts)
        };
        let interner = Arc::make_mut(&mut state.interner);
        loop {
            let start_byte = cursor.pos() as u32;
            let Some(u) = self
                .frontend
                .parse_next_unit(&mut cursor, &view, interner)
                .map_err(|d| VmError::SyntaxError(d.to_string()))?
            else {
                break;
            };
            let arc = Arc::new(u);
            if record {
                let end_byte = cursor.pos().max(start_byte as usize) as u32;
                recorded.push(RecordedUnit {
                    start_byte,
                    end_byte,
                    syntax_opts,
                    alias_fingerprint: init_alias_fp,
                    disabled_reswords_fp: init_dis_fp,
                    unit: Arc::clone(&arc),
                });
            }
            units.push(arc);
        }

        if let Some(key) = cache_miss_key {
            self.hir_cache
                .store_recorded(&key, &recorded, &state.interner);
        }

        let mut last_status = state.last_status;
        for unit in units {
            last_status = vm.exec_hir_arc(state, world, builtins, self, unit)?;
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
                hir_cache: HirDiskCache::new(false),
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
                hir_cache: HirDiskCache::new(false),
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

    /// Enables or disables the content-addressed on-disk HIR cache.
    #[inline]
    pub fn set_disk_cache_enabled(&mut self, enabled: bool) {
        self.host.hir_cache.set_enabled(enabled);
    }

    /// Overrides the on-disk HIR cache directory and enables disk caching.
    pub fn set_disk_cache_dir(&mut self, dir: PathBuf) {
        self.host.hir_cache.set_override_dir(dir);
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
