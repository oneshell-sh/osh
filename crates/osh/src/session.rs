//! `ShellSession` composition root for `osh`.

use std::path::PathBuf;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_state::{ShellState, TrapAction, TrapTrigger};
use osh_sys::OsWorld;
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError};

pub use crate::alias_snapshot::AliasAdapter;
use crate::bc_cache::FileCacheCtx;
use crate::session_host::{SessionHost, read_file_with_meta_via_world};

/// Complete `osh` shell session wiring [`ShellState`], [`ShellVm`], [`BuiltinRegistry`],
/// and [`OsWorld`] through an internal `SessionHost`.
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
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_arith_parser(osh_parse_zsh::parse_arith_str);
        Self {
            state: ShellState::new(dialect, interactive),
            world,
            vm,
            builtins: BuiltinRegistry::new(),
            host: SessionHost::for_dialect(dialect),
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
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_arith_parser(osh_parse_zsh::parse_arith_str);
        Self {
            state,
            world,
            vm,
            builtins: BuiltinRegistry::new(),
            host: SessionHost::for_dialect(dialect),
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

    /// Returns the number of cached native Forge OSR loop entries compiled on the primary VM.
    #[inline]
    #[must_use]
    pub fn osr_compiled_count(&self) -> usize {
        self.vm.osr_compiled_count()
    }

    /// Enables or disables the file-backed on-disk bytecode cache (`bc-v1`).
    #[inline]
    pub fn set_disk_cache_enabled(&mut self, enabled: bool) {
        self.host.bc_cache.set_enabled(enabled);
    }

    /// Overrides the on-disk bytecode cache directory and enables disk caching.
    pub fn set_disk_cache_dir(&mut self, dir: PathBuf) {
        self.host.bc_cache.set_override_dir(dir);
    }

    /// Overrides the maximum retained `.oshbc` file count (for bounded-eviction tests).
    #[inline]
    pub fn set_disk_cache_max_files(&mut self, max_files: usize) {
        self.host.bc_cache.set_max_files(max_files);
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
        self.eval_source_with_comments(source, false, None)
    }

    fn eval_source_with_comments(
        &mut self,
        source: &[u8],
        force_comments: bool,
        file_ctx: Option<FileCacheCtx<'_>>,
    ) -> ExitStatus {
        let res = self.host.eval_incremental(
            &mut self.state,
            &mut self.world,
            &mut self.vm,
            &mut self.builtins,
            source,
            force_comments,
            file_ctx,
        );
        self.handle_eval_result(res)
    }

    /// Reads and executes a script file via [`OsWorld`].
    pub fn run_file(&mut self, path: &[u8]) -> ExitStatus {
        match read_file_with_meta_via_world(&mut self.world, path) {
            Ok((bytes, meta)) => {
                let path_sb = SmallBytes::from_slice(path);
                let prev_comments = self.state.syntax.interactive_comments;
                let prev_source = self.state.current_source_file.replace(path_sb);
                self.state.syntax.interactive_comments = true;
                let diag_prefix = self.state.zsh_diag_prefix(None);
                let fctx = meta.map(|m| FileCacheCtx {
                    path,
                    meta: m,
                    diag_prefix: &diag_prefix,
                });
                let status = self.eval_source_with_comments(&bytes, true, fctx);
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
        if let Ok((bytes, meta)) = read_file_with_meta_via_world(&mut self.world, path) {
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
            let diag_prefix = self.state.zsh_diag_prefix(None);
            let fctx = meta.map(|m| FileCacheCtx {
                path,
                meta: m,
                diag_prefix: &diag_prefix,
            });
            let _ = self.eval_source_with_comments(&bytes, true, fctx);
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
