//! `ShellSession` composition root for `osh`.

use std::path::PathBuf;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_state::{ShellState, TrapAction, TrapTrigger};
use osh_sys::OsWorld;
use osh_vm::{ControlFlow, EvalHost, JitDisableReason, ShellVm, VmError};

pub use crate::alias_snapshot::AliasAdapter;
use crate::bc_cache::{FileCacheCtx, write_stderr_all};
use crate::dialect_dispatch::AnyFrontend;
use crate::invocation::{argv0_basename, init_session_params};
use crate::session_host::{ParseOrigin, SessionHost, read_file_with_meta_via_world};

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
    raw_argv0: SmallBytes,
    host_argv0: SmallBytes,
    pub(crate) exit_requested: bool,
}

impl<W: OsWorld> ShellSession<W> {
    fn from_state(world: W, mut state: ShellState, dialect: DialectId) -> Self {
        crate::ensure_runtime_hooks_registered();
        let host = SessionHost::for_dialect(dialect);
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_runtime_parser(AnyFrontend::runtime_parser);
        vm.set_shared_jit_runtime(&host.shared_jit);
        state.core.shell_pid = Some(world.pid());
        Self {
            state,
            world,
            vm,
            builtins: BuiltinRegistry::new(),
            host,
            raw_argv0: SmallBytes::from("osh"),
            host_argv0: SmallBytes::empty(),
            exit_requested: false,
        }
    }

    /// Creates a fast, minimal session with no environment scan and lazy JIT initialization.
    #[must_use]
    pub fn new_fast(world: W, dialect: DialectId, interactive: bool) -> Self {
        Self::from_state(world, ShellState::new(dialect, interactive), dialect)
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
        init_session_params(&mut state, &world, b"osh", None, None);
        Self::from_state(world, state, dialect)
    }

    /// Seeds dialect startup parameters after the environment has been imported.
    pub fn init_params(&mut self) {
        self.init_params_with_pwd(None);
    }

    /// Seeds dialect startup parameters using `verified_pwd` for symlink-preserving `$BASH`.
    pub fn init_params_with_pwd(&mut self, verified_pwd: Option<&[u8]>) {
        let host = (!self.host_argv0.is_empty()).then_some(self.host_argv0.as_bytes());
        init_session_params(
            &mut self.state,
            &self.world,
            self.raw_argv0.as_bytes(),
            host,
            verified_pwd,
        );
    }

    /// Records the multicall host `argv[0]` for shims-directory lookup.
    pub fn set_host_argv0(&mut self, argv0: SmallBytes) {
        self.host_argv0 = argv0;
    }

    /// Records the original process `argv[0]` before script-name substitution and updates `$ZSH_NAME`.
    pub fn set_raw_argv0(&mut self, argv0: SmallBytes) {
        self.raw_argv0 = argv0;
        let (base, _) = argv0_basename(self.raw_argv0.as_bytes());
        if !base.is_empty() {
            self.state.core.zsh_name = SmallBytes::from_slice(base);
        }
    }

    /// Returns the shell's display program basename (matching Zsh diagnostic prefixing).
    #[must_use]
    pub fn prog_basename(&self) -> String {
        let raw = if !self.raw_argv0.is_empty() {
            self.raw_argv0.as_bytes()
        } else {
            self.state.core.arg0.as_bytes()
        };
        let base = raw.rsplit(|&b| b == b'/').next().unwrap_or(raw);
        let clean = base.strip_prefix(b"-").unwrap_or(base);
        if clean.is_empty() {
            "osh".to_owned()
        } else {
            String::from_utf8_lossy(clean).into_owned()
        }
    }

    /// Returns `true` when an evaluated command explicitly requested shell termination (`exit`).
    #[inline]
    #[must_use]
    pub const fn should_exit(&self) -> bool {
        self.exit_requested
    }

    /// Marks the session as exiting with `status` (e.g. when `exit` runs inside a ZLE hook).
    #[inline]
    pub(crate) fn request_exit(&mut self, status: ExitStatus) {
        self.exit_requested = true;
        self.state.core.last_status = status;
    }

    /// Enables or disables optional Tier-2 JIT compilation (`--no-jit`).
    #[inline]
    pub fn set_jit_enabled(&mut self, enabled: bool) {
        self.host.jit_enabled = enabled;
        self.host.shared_jit.set_enabled(enabled);
    }

    /// Returns whether Tier-2 JIT compilation is permitted for hot loops/functions.
    #[inline]
    #[must_use]
    pub fn jit_enabled(&self) -> bool {
        self.host.shared_jit.is_enabled()
    }

    /// Returns the number of cached native Forge OSR loop entries compiled on the primary VM.
    #[inline]
    #[must_use]
    pub fn osr_compiled_count(&self) -> usize {
        self.vm.osr_compiled_count()
    }

    /// Returns the number of functions currently compiled natively as a whole.
    #[inline]
    #[must_use]
    pub fn func_jit_compiled_count(&self) -> usize {
        self.vm.func_jit_compiled_count()
    }

    /// Returns executable bytes currently mapped by the session's shared JIT runtime.
    #[inline]
    #[must_use]
    pub fn jit_mapped_bytes(&self) -> usize {
        self.host.shared_jit.mapped_bytes()
    }

    /// Returns how many times the session's shared JIT runtime flushed after budget exhaustion.
    #[inline]
    #[must_use]
    pub fn jit_flush_count(&self) -> u64 {
        self.host.shared_jit.flush_count()
    }

    /// Returns the reason JIT compilation is disabled on this session, or `None` if enabled.
    #[inline]
    #[must_use]
    pub fn jit_disable_reason(&self) -> Option<JitDisableReason> {
        self.host.shared_jit.disable_reason()
    }

    /// Overrides the executable code byte budget on this session's shared JIT runtime.
    #[inline]
    pub fn set_jit_code_budget_bytes(&self, bytes: usize) {
        self.host.shared_jit.set_code_budget_bytes(bytes);
    }

    /// Enables or disables the file-backed on-disk bytecode cache (`bytecode`).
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
        self.state.core.arg0 = arg0.clone();
        self.state.core.arg0_explicit = true;
        self.state.core.zsh_argzero = arg0;
        self.state.core.scopes.set_positional_params(positional);
    }

    /// Evaluates a `-c` command string by parsing all top-level units up front (matching Zsh `-c`).
    pub fn eval_command_string(&mut self, source: &[u8]) -> ExitStatus {
        let prev_tail = self.vm.tail_exit_eligible;
        self.vm.tail_exit_eligible =
            !self.state.core.interactive && self.state.core.eval_context.is_empty();
        let force_comments = self.state.core.options.dialect == DialectId::Zsh;
        let res = self.host.eval_batch(
            &mut self.state,
            &mut self.world,
            &mut self.vm,
            &mut self.builtins,
            source,
            force_comments,
            ParseOrigin::CommandString,
        );
        self.vm.tail_exit_eligible = prev_tail;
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

    /// Imports an exported Bash function (`BASH_FUNC_<name>%%='() { ... }'`), rejecting
    /// malformed syntax, trailing commands, or trailing redirections (CVE-2014-6271/6278/7169).
    pub fn import_bash_func(&mut self, raw_name: &[u8], body: &[u8]) {
        if raw_name.is_empty()
            || raw_name.iter().any(|&b| {
                b == 0
                    || b.is_ascii_whitespace()
                    || matches!(b, b'#' | b'=' | b'$' | b'(' | b')' | b'/' | b';')
            })
        {
            return;
        }
        let trimmed = body.trim_ascii_start();
        if !trimmed.starts_with(b"()") {
            return;
        }
        let after_parens = trimmed[2..].trim_ascii_start();
        if !after_parens.starts_with(b"{") {
            return;
        }
        let mut src = Vec::with_capacity(raw_name.len() + 1 + trimmed.len());
        src.extend_from_slice(raw_name);
        src.push(b' ');
        src.extend_from_slice(trimmed);
        let source_id = self.host.alloc_source_id();
        let mut cursor = osh_parse::SourceCursor::new(source_id, &src);
        let syntax = self.state.syntax_view();
        let view = osh_parse::SyntaxView::with_options(&syntax);
        let frontend = AnyFrontend::for_dialect(DialectId::Bash);
        let parsed = {
            let interner = std::sync::Arc::make_mut(&mut self.state.core.interner);
            <AnyFrontend as osh_parse::DialectFrontend>::parse_next_unit(
                &frontend,
                &mut cursor,
                &view,
                interner,
            )
        };
        let Ok(Some(unit)) = parsed else {
            return;
        };
        if !cursor.remaining().iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Some((osh_hir::Stmt::FuncDef { names, body, attrs }, span)) = unit.stmt(unit.root)
        else {
            return;
        };
        if names.len() != 1 || attrs.has_trailing_redirs {
            return;
        }
        let body_id = *body;
        let span = *span;
        let sym = self.state.intern(raw_name);
        std::sync::Arc::make_mut(&mut self.state.core.functions).define_with_root(
            sym,
            DialectId::Bash,
            std::sync::Arc::new(unit),
            body_id,
            None,
            span,
            None,
        );
    }

    /// Pretty-prints a Bash script file without executing it (`--pretty-print`).
    pub fn pretty_print_file(&mut self, path: &[u8]) -> ExitStatus {
        let Ok((bytes, _)) = read_file_with_meta_via_world(&mut self.world, path) else {
            return ExitStatus::NOT_FOUND;
        };
        let source_id = self.host.alloc_source_id();
        let mut cursor = osh_parse::SourceCursor::new(source_id, &bytes);
        let mut out = Vec::new();
        let mut first = true;
        let frontend = AnyFrontend::for_dialect(DialectId::Bash);
        loop {
            let syntax = self.state.syntax_view();
            let view = osh_parse::SyntaxView::with_options(&syntax);
            let parsed = {
                let interner = std::sync::Arc::make_mut(&mut self.state.core.interner);
                <AnyFrontend as osh_parse::DialectFrontend>::parse_next_unit(
                    &frontend,
                    &mut cursor,
                    &view,
                    interner,
                )
            };
            match parsed {
                Ok(Some(unit)) => {
                    let formatted = osh_hir::bash_text::format_bash_command(
                        &unit,
                        osh_hir::bash_text::CommandPart::Whole(unit.root),
                        &self.state.core.interner,
                    );
                    if !first {
                        out.extend_from_slice(b"\n\n");
                    }
                    first = false;
                    out.extend_from_slice(&formatted);
                }
                Ok(None) => break,
                Err(_) => return ExitStatus::MISUSE,
            }
        }
        if !out.is_empty() {
            out.extend_from_slice(b"\n\n");
            let _ = osh_sys::write_all_fd(&mut self.world, Fd::STDOUT, &out);
        }
        ExitStatus::SUCCESS
    }

    /// Reads and executes a script file via [`OsWorld`], honoring Zsh `PATH_SCRIPT`.
    pub fn run_file(&mut self, path: &[u8]) -> ExitStatus {
        let is_bash = self.state.core.options.dialect == DialectId::Bash;
        if is_bash
            && let Ok(nfb) = osh_core::NulFreeBytes::new(path)
            && self.world.stat(&nfb).is_ok_and(|m| m.is_dir)
        {
            let p = String::from_utf8_lossy(path);
            let msg = format!("{p}: {p}: Is a directory\n");
            write_stderr_all(&mut self.world, msg.as_bytes());
            self.state.core.last_status = ExitStatus::NOT_EXECUTABLE;
            return ExitStatus::NOT_EXECUTABLE;
        }
        let loaded = match read_file_with_meta_via_world(&mut self.world, path) {
            Ok(ok) => Ok((path.to_vec(), ok.0, ok.1)),
            Err(err) => {
                if (is_bash || self.state.get_zsh_option("pathscript") == Some(true))
                    && !path.is_empty()
                    && !path.contains(&b'/')
                {
                    self.try_read_path_script(path).ok_or(err)
                } else {
                    Err(err)
                }
            }
        };
        match loaded {
            Ok((resolved_path, bytes, meta)) => {
                if is_bash && bytes.contains(&0) {
                    let p = String::from_utf8_lossy(&resolved_path);
                    let name = String::from_utf8_lossy(path);
                    let msg = format!("{name}: {p}: cannot execute binary file\n");
                    write_stderr_all(&mut self.world, msg.as_bytes());
                    self.state.core.last_status = ExitStatus::NOT_EXECUTABLE;
                    return ExitStatus::NOT_EXECUTABLE;
                }
                let path_sb = SmallBytes::from_slice(&resolved_path);
                let prev_source = self.state.core.current_source_file.replace(path_sb.clone());
                let prev_script_name = self.state.core.script_name.replace(path_sb);
                let diag_prefix = self.state.diag_prefix(None);
                let fctx = meta.map(|m| FileCacheCtx {
                    path: &resolved_path,
                    meta: m,
                    diag_prefix: &diag_prefix,
                    skip_zwc_probe: false,
                });
                let status = self.eval_source_with_comments(&bytes, true, fctx);
                self.state.core.current_source_file = prev_source;
                self.state.core.script_name = prev_script_name;
                status
            }
            Err(err) => {
                let prog = if self.raw_argv0.is_empty() {
                    "osh".to_owned()
                } else {
                    String::from_utf8_lossy(self.raw_argv0.as_bytes()).into_owned()
                };
                let path_s = String::from_utf8_lossy(path);
                let reason = match err {
                    osh_vm::VmError::Sys(sys) => sys.reason(),
                    other => other.to_string(),
                };
                let msg = if is_bash {
                    format!("{prog}: {path_s}: {reason}\n")
                } else {
                    format!("{prog}: can't open input file: {path_s}\n")
                };
                write_stderr_all(&mut self.world, msg.as_bytes());
                self.state.core.last_status = ExitStatus::NOT_FOUND;
                ExitStatus::NOT_FOUND
            }
        }
    }

    fn try_read_path_script(
        &mut self,
        name: &[u8],
    ) -> Option<(Vec<u8>, Vec<u8>, Option<osh_sys::FileMeta>)> {
        let core = &self.state.core;
        let path_val = core
            .interner
            .lookup(b"PATH")
            .and_then(|sym| core.scopes.get(sym))
            .and_then(|slot| slot.value.as_ref())
            .map(|v| v.to_scalar_bytes(b':'))?;
        for dir in path_val.as_bytes().split(|&b| b == b':') {
            let mut candidate = Vec::with_capacity(dir.len() + 1 + name.len());
            if dir.is_empty() {
                candidate.extend_from_slice(name);
            } else {
                candidate.extend_from_slice(dir);
                if !candidate.ends_with(b"/") {
                    candidate.push(b'/');
                }
                candidate.extend_from_slice(name);
            }
            if let Ok((bytes, meta)) = read_file_with_meta_via_world(&mut self.world, &candidate)
                && meta.is_none_or(|m| !m.is_dir)
            {
                return Some((candidate, bytes, meta));
            }
        }
        None
    }

    /// Sources `path` silently if it exists and is readable (used for `~/.zshenv`, `~/.zshrc`).
    pub fn source_rc_if_exists(&mut self, path: &[u8]) {
        if let Ok((bytes, meta)) = read_file_with_meta_via_world(&mut self.world, path) {
            let path_sb = SmallBytes::from_slice(path);
            let prev_source = self.state.core.current_source_file.replace(path_sb.clone());
            let prev_script_name = self.state.core.script_name.replace(path_sb.clone());
            let prev_arg0 = if self
                .state
                .get_zsh_option("function_argzero")
                .unwrap_or(true)
            {
                Some(std::mem::replace(&mut self.state.core.arg0, path_sb))
            } else {
                None
            };
            let diag_prefix = self.state.diag_prefix(None);
            let fctx = meta.map(|m| FileCacheCtx {
                path,
                meta: m,
                diag_prefix: &diag_prefix,
                skip_zwc_probe: false,
            });
            let _ = self.eval_source_with_comments(&bytes, true, fctx);
            self.state.core.current_source_file = prev_source;
            self.state.core.script_name = prev_script_name;
            if let Some(prev) = prev_arg0 {
                self.state.core.arg0 = prev;
            }
        }
    }

    /// Runs registered `EXIT` trap and `zshexit` hooks once before process exit.
    pub fn run_exit_traps(&mut self) -> ExitStatus {
        if self.state.core.suppress_exit_trap {
            return self.state.core.last_status;
        }
        let exit_status = self.state.core.last_status;
        if let Some(TrapAction::Run { source, dialect }) =
            self.state.core.traps.remove(TrapTrigger::Exit)
        {
            let (state, world) = (&mut self.state, &mut self.world);
            let res = osh_vm::run_trap_text(
                state,
                world,
                &mut self.host,
                TrapTrigger::Exit,
                dialect,
                &source,
            );
            if let Err(VmError::Exit(explicit) | VmError::Control(ControlFlow::Exit(explicit))) =
                res
            {
                self.state.core.last_status = explicit;
                return explicit;
            }
        }
        if let Some(sym) = self.state.core.interner.lookup(b"TRAPEXIT")
            && (self.state.core.functions.contains(sym)
                || self.state.session.autoloads.contains(sym))
        {
            let res = self.host.call_function(
                &mut self.state,
                &mut self.world,
                b"TRAPEXIT",
                &[osh_state::signal_arg(osh_vm::SIG_EXIT)],
            );
            if let Err(VmError::Exit(explicit) | VmError::Control(ControlFlow::Exit(explicit))) =
                res
            {
                self.state.core.last_status = explicit;
                return explicit;
            }
        }
        if let Some(sym) = self.state.core.interner.lookup(b"zshexit")
            && self.state.core.functions.contains(sym)
        {
            let _ = self
                .host
                .call_function(&mut self.state, &mut self.world, b"zshexit", &[]);
        }
        let mut hooks = self.state.session.hooks.zshexit.clone();
        if let Some(arr_sym) = self.state.core.interner.lookup(b"zshexit_functions")
            && let Some(slot) = self.state.core.scopes.get(arr_sym)
            && let Some(val) = slot.value.as_ref()
        {
            for elem in val.as_slice_elements() {
                if !elem.is_empty() && !hooks.contains(&elem) {
                    hooks.push(elem);
                }
            }
        }
        for hook in hooks {
            if let Some(sym) = self.state.core.interner.lookup(hook.as_bytes())
                && self.state.core.functions.contains(sym)
            {
                let _ =
                    self.host
                        .call_function(&mut self.state, &mut self.world, hook.as_bytes(), &[]);
            }
        }
        self.state.core.last_status = exit_status;
        exit_status
    }

    pub(crate) fn handle_eval_result(&mut self, res: Result<ExitStatus, VmError>) -> ExitStatus {
        match res {
            Ok(status) => {
                self.state.core.last_status = status;
                status
            }
            Err(VmError::Exit(status) | VmError::Control(ControlFlow::Exit(status))) => {
                self.exit_requested = true;
                self.state.core.last_status = status;
                status
            }
            Err(VmError::Aborted(status)) => {
                let core = &mut self.state.core;
                if !core.interactive && !core.options.get(osh_core::OptId::ContinueOnError) {
                    self.exit_requested = true;
                }
                core.last_status = status;
                status
            }
            Err(VmError::Control(ControlFlow::Return(status))) => {
                self.state.core.last_status = status;
                status
            }
            Err(VmError::Control(
                ControlFlow::Break(_) | ControlFlow::Continue(_) | ControlFlow::Normal,
            )) => {
                self.state.core.last_status = ExitStatus::SUCCESS;
                ExitStatus::SUCCESS
            }
            Err(VmError::SyntaxError(msg)) => {
                if self.state.core.options.dialect == DialectId::Zsh {
                    let mut line = msg.into_bytes();
                    line.push(b'\n');
                    write_stderr_all(&mut self.world, &line);
                } else {
                    write_session_stderr(&mut self.world, &msg);
                }
                let code = if self.state.core.options.dialect == DialectId::Zsh {
                    ExitStatus::FAILURE
                } else {
                    ExitStatus::MISUSE
                };
                self.state.core.last_status = code;
                code
            }
            Err(err) => {
                self.write_runtime_error(&err.to_string());
                let core = &mut self.state.core;
                if !core.interactive && !core.options.get(osh_core::OptId::ContinueOnError) {
                    self.exit_requested = true;
                }
                core.last_status = ExitStatus::FAILURE;
                ExitStatus::FAILURE
            }
        }
    }

    fn write_runtime_error(&mut self, msg: &str) {
        if self.state.core.options.dialect.caps().diag_style == osh_core::DiagStyle::PosixBash {
            write_session_stderr(&mut self.world, msg);
            return;
        }
        let mut buf = self.zsh_session_diag_prefix();
        buf.extend_from_slice(msg.as_bytes());
        buf.push(b'\n');
        write_stderr_all(&mut self.world, &buf);
    }

    fn zsh_session_diag_prefix(&self) -> Vec<u8> {
        let mut top_ctx: Option<&[u8]> = None;
        for frame in self.state.core.eval_context.iter().rev() {
            match frame.as_bytes() {
                b"shfunc" | b"file" => return self.state.diag_prefix(None),
                b"eval" if self.state.core.options.get(osh_core::OptId::EvalLineno) => {
                    return self.state.diag_prefix(None);
                }
                b"toplevel" | b"cmdarg" => {
                    top_ctx = Some(frame.as_bytes());
                    break;
                }
                _ => {}
            }
        }
        let prog = self.prog_basename();
        let label: &[u8] = self
            .state
            .core
            .current_source_file
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(SmallBytes::as_bytes)
            .unwrap_or_else(|| prog.as_bytes());
        let include_line = self.state.core.current_lineno > 0
            && (self.state.core.current_source_file.is_some()
                || (top_ctx != Some(b"toplevel") && label != b"osh"));
        let mut buf = Vec::with_capacity(label.len() + 16);
        buf.extend_from_slice(label);
        if include_line {
            buf.push(b':');
            buf.extend_from_slice(self.state.core.current_lineno.to_string().as_bytes());
        }
        buf.extend_from_slice(b": ");
        buf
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

#[cfg(test)]
mod tests {
    use super::*;
    use osh_sys::MockWorld;

    fn zsh_session_with_stdin(stdin: &[u8]) -> ShellSession<MockWorld> {
        let mut world = MockWorld::new();
        world.set_stdin(stdin);
        let mut session = ShellSession::new_fast(world, DialectId::Zsh, false);
        session.set_raw_argv0(SmallBytes::from("../Src/zsh"));
        session.set_invocation_args(SmallBytes::from("../Src/zsh"), Vec::new());
        session
    }

    #[test]
    fn stdin_sets_toplevel_eval_context_and_aborts_on_readonly_error() {
        let mut s = zsh_session_with_stdin(b"echo $zsh_eval_context\n");
        assert_eq!(s.run_stdin(), ExitStatus::SUCCESS);
        assert_eq!(s.world.stdout_bytes(), b"toplevel\n");

        let mut s2 = zsh_session_with_stdin(b"readonly foo\nfoo=bar set output\necho output\n");
        assert_eq!(s2.run_stdin(), ExitStatus::FAILURE);
        assert_eq!(s2.world.stdout_bytes(), b"");
        assert_eq!(s2.world.stderr_bytes(), b"zsh: read-only variable: foo\n");
    }

    #[test]
    fn eval_lineno_toggled_mid_eval_advances_outer_eval_lines() {
        let mut s = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
        let script = br#"eval 'setopt NO_eval_lineno
eval '\''print $LINENO'\''
setopt eval_lineno
eval '\''print $LINENO'\'''"#;
        assert_eq!(s.eval_command_string(script), ExitStatus::SUCCESS);
        assert_eq!(s.world.stdout_bytes(), b"2\n1\n");
    }

    #[test]
    fn only_typed_lines_depend_on_interactivecomments() {
        let mut world = MockWorld::new();
        world.add_file(
            "/on",
            b"print file # c\nsetopt interactivecomments\n".to_vec(),
        );
        let mut s = ShellSession::new_fast(world, DialectId::Zsh, true);
        s.eval_source(b"print typed # c\neval 'print eval # c'\n");
        s.source_rc_if_exists(b"/on");
        s.eval_source(b"print typed # c\n");
        assert_eq!(s.world.stdout_bytes(), b"typed # c\neval\nfile\ntyped\n");
    }
}
