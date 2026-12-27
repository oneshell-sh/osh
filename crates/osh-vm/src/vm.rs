//! Explicit heap-stack Tier-1 bytecode VM with static unwinding and `osh-jit` integration.

pub(crate) mod assign;
mod autoload;
mod cmd_subst_fast;
pub(crate) mod diag;
mod line_cache;
mod purity;
pub(crate) use purity::{
    is_inproc_pure_builtin, word_is_pure_in_subshell, word_is_pure_no_side_effect,
};
mod coproc;
mod debug_trap;
pub(crate) use debug_trap::has_debug_trap;
pub(crate) mod exec;
pub(crate) mod external;
pub mod fd_ops;
mod host_calls;
pub(crate) mod inproc;
pub(crate) mod mod_autoload;
pub(crate) mod pipeline;
pub(crate) mod pipeline_fast;
mod select_menu;
mod step;
pub(crate) mod sticky;
pub(crate) mod tempfile;
mod time_report;
pub mod trace;
mod traps;
pub use step::report_no_exec_bad_subst;
pub use traps::{SIG_EXIT, run_return_trap, run_trap_text};
mod unwind;
pub(crate) mod xtrace;

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use osh_core::{DialectId, ExitStatus, Fd, Interner, Pid, SmallBytes, Symbol};
use osh_hir::{CmdSubstMode, HirUnit, ProcSubstDir, RuntimeParser, StmtId};
use osh_jit::mir::{MirFuncId, MirFunction};
use osh_jit::{CompiledCode, ForgeJitBackend, JitCompileError, JitOptTier};
use osh_state::ShellState;
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::bytecode::{BytecodeChunk, compile_hir};
use crate::error::{ControlFlow, VmError};
use crate::osr::{JitDisableReason, SharedJitRuntime};
use crate::redir::SavedFdFrame;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::exec::resolve_command_path;
use crate::vm::pipeline::{exec_cmd_subst, exec_proc_subst, sub_unit_for_stmt};

/// Execution context bundling mutable shell state, OS world, builtins, eval host, and VM.
pub struct ExecCtx<'a, W: OsWorld, B: BuiltinDispatcher<W>> {
    pub state: &'a mut ShellState,
    pub world: &'a mut W,
    pub builtins: &'a mut B,
    pub host: &'a mut dyn EvalHost<W>,
    pub vm: &'a mut ShellVm,
}

impl<W: OsWorld, B: BuiltinDispatcher<W>> fmt::Debug for ExecCtx<'_, W, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecCtx")
            .field("vm", &self.vm)
            .finish_non_exhaustive()
    }
}

impl<'a, W: OsWorld, B: BuiltinDispatcher<W>> ExecCtx<'a, W, B> {
    /// Creates an execution context from disjoint mutable handles.
    pub fn new(
        state: &'a mut ShellState,
        world: &'a mut W,
        builtins: &'a mut B,
        host: &'a mut dyn EvalHost<W>,
        vm: &'a mut ShellVm,
    ) -> Self {
        Self {
            state,
            world,
            builtins,
            host,
            vm,
        }
    }
    pub(crate) fn resolve_command_path(&mut self, cmd: &[u8]) -> Option<osh_core::NulFreeBytes> {
        resolve_command_path(self, cmd)
    }
    pub(crate) fn exec_cmd_subst(
        &mut self,
        unit: &HirUnit,
        body: StmtId,
        mode: CmdSubstMode,
    ) -> Result<SmallBytes, VmError> {
        exec_cmd_subst(self, unit, body, mode)
    }
    pub(crate) fn exec_proc_subst(
        &mut self,
        unit: &HirUnit,
        dir: ProcSubstDir,
        body: StmtId,
    ) -> Result<SmallBytes, VmError> {
        exec_proc_subst(self, unit, dir, body)
    }
    pub(crate) fn exec_substatement_in_current_shell(
        &mut self,
        unit: &HirUnit,
        stmt: StmtId,
    ) -> Result<ExitStatus, VmError> {
        let sub = sub_unit_for_stmt(unit, stmt, self.vm.func_line_base);
        self.vm
            .exec_hir_arc(self.state, self.world, self.builtins, self.host, sub)
    }
    pub(crate) fn exec_substatement_isolated(
        &mut self,
        unit: &HirUnit,
        stmt: StmtId,
    ) -> Result<ExitStatus, VmError> {
        let sub = sub_unit_for_stmt(unit, stmt, self.vm.func_line_base);
        let mut child_state = self.state.fork_logical();
        self.vm
            .exec_hir_arc(&mut child_state, self.world, self.builtins, self.host, sub)
    }
}

#[derive(Debug)]
pub(super) enum IterState {
    ForIn {
        items: Vec<SmallBytes>,
        idx: usize,
    },
    Select {
        items: Vec<SmallBytes>,
        printed_menu: bool,
    },
    Repeat {
        remaining: u64,
    },
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct ActiveLoop {
    pub(super) break_pc: u32,
    pub(super) continue_pc: u32,
    pub(super) iter_depth: usize,
    pub(super) continue_iter_depth: usize,
    pub(super) redir_depth: usize,
    pub(super) lexical_depth: usize,
    pub(super) case_depth: usize,
    pub(super) ran_body: bool,
    pub(crate) last_body_status: ExitStatus,
    pub(crate) osr_ineligible: bool,
}

#[derive(Debug)]
pub(super) struct ActiveCase {
    pub(super) scrutinee: SmallBytes,
    pub(super) matched: bool,
}

#[derive(Debug)]
pub(super) struct PendingAlways {
    pub(super) flow: ControlFlow,
    pub(super) pending_err: Option<VmError>,
    pub(super) saved_status: ExitStatus,
    pub(super) after_pc: u32,
}

/// Heap-allocated shell VM activation frame (enables 2,000+ deep shell recursion on 8 MB stacks).
pub(super) type SavedZshGetopts = (Option<osh_state::Value>, Option<(usize, usize)>);

#[derive(Debug)]
pub(crate) struct CallFrame {
    pub(super) chunk: Arc<BytecodeChunk>,
    pub(crate) pc: usize,
    pub(super) is_function: bool,
    pub(super) caller_redirs_on_return: Option<SavedFdFrame>,
    pub(super) caller_temp_env_on_return: bool,
    pub(super) saved_xtrace: Option<(bool, bool)>,
    pub(super) saved_lineno: Option<u32>,
    pub(super) saved_source_file: Option<Option<SmallBytes>>,
    pub(super) saved_underscore: Option<SmallBytes>,
    pub(super) saved_sticky: Option<Box<crate::vm::sticky::SavedStickyState>>,
    pub(super) saved_optind: Option<SavedZshGetopts>,
    /// `ERR`, `DEBUG` and `RETURN` traps that a Bash function does not inherit.
    pub(super) uninherited_traps: osh_state::TrapTable,
    pub(super) pushed_eval_context: bool,
    pub(super) pushed_call_trace: bool,
    pub(super) zprof_active: bool,
    pub(super) saved_redirs: Vec<(SavedFdFrame, Vec<tempfile::OwnedTempFile>)>,
    pub(super) caller_temp_files: Vec<tempfile::OwnedTempFile>,
    pub(super) lexical_scopes: usize,
    pub(crate) loop_stack: Vec<ActiveLoop>,
    pub(super) iter_stack: Vec<IterState>,
    pub(super) case_stack: Vec<ActiveCase>,
    pub(super) always_stack: Vec<PendingAlways>,
}

impl CallFrame {
    fn new_base(
        chunk: Arc<BytecodeChunk>,
        is_function: bool,
        caller_redirs_on_return: Option<SavedFdFrame>,
        caller_temp_env_on_return: bool,
    ) -> Self {
        Self {
            chunk,
            pc: 0,
            is_function,
            caller_redirs_on_return,
            caller_temp_env_on_return,
            saved_xtrace: None,
            saved_lineno: None,
            saved_source_file: None,
            saved_underscore: None,
            saved_sticky: None,
            saved_optind: None,
            uninherited_traps: osh_state::TrapTable::default(),
            pushed_eval_context: false,
            pushed_call_trace: false,
            zprof_active: false,
            saved_redirs: Vec::new(),
            caller_temp_files: Vec::new(),
            lexical_scopes: 0,
            loop_stack: Vec::new(),
            iter_stack: Vec::new(),
            case_stack: Vec::new(),
            always_stack: Vec::new(),
        }
    }
    fn new_root(chunk: Arc<BytecodeChunk>) -> Self {
        Self::new_base(chunk, false, None, false)
    }
    pub(super) fn new_function(
        chunk: Arc<BytecodeChunk>,
        caller_redirs: SavedFdFrame,
        has_temp_env: bool,
    ) -> Self {
        Self::new_base(chunk, true, Some(caller_redirs), has_temp_env)
    }
}

/// Shared compiled function-bytecode cache shared across top-level and nested `ShellVm`s.
#[derive(Clone, Default, Debug)]
pub struct SharedChunkCache(Arc<Mutex<FxHashMap<u64, Arc<BytecodeChunk>>>>);

impl SharedChunkCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

type SymCacheSlot = Option<(usize, usize, Option<Symbol>)>;

/// Tier-1 register/slot bytecode virtual machine with explicit heap frames and Tier-2 JIT hook.
pub struct ShellVm {
    pub(crate) jit_runtime: SharedJitRuntime,
    chunk_cache: SharedChunkCache,
    last_func_chunk: Option<(u64, Arc<BytecodeChunk>)>,
    reusable_frames: Vec<CallFrame>,
    /// Of the chunk that runs.
    func_line_base: Option<u32>,
    compiled_jit: FxHashMap<u64, Arc<CompiledCode>>,
    pub(crate) func_jit_cache: FxHashMap<u64, crate::osr::CachedFuncJit>,
    pub(crate) func_jit_cache_epoch: u64,
    pub(crate) native_frame_scratch: Option<crate::osr::NativeFrame>,
    pub(crate) osr_scratch: osh_jit::OsrScratch,
    pub(crate) proc_sub_scopes: Vec<Vec<fd_ops::ProcSubEntry>>,
    pub(crate) temp_file_scopes: Vec<Vec<tempfile::OwnedTempFile>>,
    pub(crate) redir_target_scopes: Vec<smallvec::SmallVec<[Fd; 4]>>,
    pub(crate) detached_proc_subs: Vec<Pid>,
    pub(crate) pipe_multio_in: bool,
    pub(crate) pipe_multio_out: bool,
    pub tail_exit_eligible: bool,
    pub(crate) in_tail_exec: bool,
    pub(crate) direct_exec_in_child: bool,
    pub allow_exec_replace: bool,
    pub(crate) argv_scratch: Vec<SmallBytes>,
    pub(crate) sym_underscore: Option<Symbol>,
    sym_cache: [SymCacheSlot; 4],
    /// `(unit, end_offset, line)` of the last line lookup. The weak handle keeps the address from
    /// being reused by another unit.
    pub(crate) last_line_scan: Option<(std::sync::Weak<HirUnit>, usize, u32)>,
    pub(crate) cmd_subst_ran: bool,
    pub(crate) xtrace: xtrace::Recorder,
    pub(crate) runtime_parser: Option<fn(DialectId) -> RuntimeParser>,
    pub(crate) arith_str_depth: u8,
    pub(crate) last_err_aborted: bool,
    start_instant: Instant,
    pub(crate) fg_job_observer: Option<trace::FgJobObserver>,
    pub(crate) osr_observer: Option<trace::OsrObserver>,
    pub(crate) pipe_observer: Option<trace::PipeObserver>,
}

impl fmt::Debug for ShellVm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached_chunks = self.chunk_cache.0.lock().map_or(0, |m| m.len());
        f.debug_struct("ShellVm")
            .field("has_jit", &self.jit_runtime.has_jit())
            .field("jit_enabled", &self.jit_runtime.is_enabled())
            .field("cached_chunks", &cached_chunks)
            .field("compiled_jit_entries", &self.compiled_jit.len())
            .field("osr_compiled", &self.jit_runtime.osr_compiled_count())
            .field("func_compiled", &self.jit_runtime.func_jit_compiled_count())
            .finish()
    }
}

impl Default for ShellVm {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ShellVm {
    /// Creates a new `ShellVm` with an optional pre-built Tier-2 [`ForgeJitBackend`].
    #[must_use]
    pub fn new(jit: Option<ForgeJitBackend>) -> Self {
        let jit_runtime = match jit {
            Some(backend) => SharedJitRuntime::with_backend(backend),
            None => SharedJitRuntime::new(false),
        };
        Self::with_runtime(jit_runtime)
    }

    fn with_runtime(jit_runtime: SharedJitRuntime) -> Self {
        Self {
            jit_runtime,
            chunk_cache: SharedChunkCache::new(),
            last_func_chunk: None,
            reusable_frames: Vec::new(),
            func_line_base: None,
            compiled_jit: FxHashMap::default(),
            func_jit_cache: FxHashMap::default(),
            func_jit_cache_epoch: 0,
            native_frame_scratch: None,
            osr_scratch: osh_jit::OsrScratch::default(),
            proc_sub_scopes: Vec::new(),
            temp_file_scopes: Vec::new(),
            redir_target_scopes: Vec::new(),
            detached_proc_subs: Vec::new(),
            pipe_multio_in: false,
            pipe_multio_out: false,
            tail_exit_eligible: false,
            in_tail_exec: false,
            direct_exec_in_child: false,
            allow_exec_replace: false,
            argv_scratch: Vec::new(),
            sym_underscore: None,
            sym_cache: [None; 4],
            last_line_scan: None,
            cmd_subst_ran: false,
            xtrace: xtrace::Recorder::default(),
            runtime_parser: None,
            arith_str_depth: 0,
            last_err_aborted: false,
            start_instant: Instant::now(),
            fg_job_observer: None,
            osr_observer: None,
            pipe_observer: None,
        }
    }

    /// Attaches a session-wide [`SharedChunkCache`] so nested VMs reuse compiled functions.
    #[inline]
    pub fn set_shared_chunk_cache(&mut self, cache: &SharedChunkCache) {
        if !Arc::ptr_eq(&self.chunk_cache.0, &cache.0) {
            self.chunk_cache = cache.clone();
        }
    }

    #[inline]
    fn lookup_sym_cached(
        &mut self,
        idx: usize,
        interner: &Arc<Interner>,
        name: &[u8],
    ) -> Option<Symbol> {
        let (ptr, len) = (Arc::as_ptr(interner) as usize, interner.len());
        if let Some((c_ptr, c_len, sym)) = self.sym_cache[idx]
            && c_ptr == ptr
            && (sym.is_some() || c_len == len)
        {
            return sym;
        }
        let sym = interner.lookup(name);
        self.sym_cache[idx] = Some((ptr, len, sym));
        sym
    }

    #[inline]
    pub(crate) fn lookup_funcnest_sym(&mut self, interner: &Arc<Interner>) -> Option<Symbol> {
        self.lookup_sym_cached(1, interner, b"FUNCNEST")
    }

    #[inline]
    pub(crate) fn lookup_optind_sym(&mut self, interner: &Arc<Interner>) -> Option<Symbol> {
        self.lookup_sym_cached(2, interner, b"OPTIND")
    }

    /// Attaches a session-wide [`SharedJitRuntime`] shared across top-level and nested VMs.
    #[inline]
    pub fn set_shared_jit_runtime(&mut self, runtime: &SharedJitRuntime) {
        self.jit_runtime = runtime.clone();
    }

    /// Creates a new `ShellVm` with lazy Forge JIT instantiation.
    #[must_use]
    pub fn new_lazy_jit(jit_enabled: bool) -> Self {
        Self::with_runtime(SharedJitRuntime::new(jit_enabled))
    }

    /// Registers the frontends that parse arithmetic and parameter references found in values.
    #[inline]
    pub fn set_runtime_parser(&mut self, parser: fn(DialectId) -> RuntimeParser) {
        self.runtime_parser = Some(parser);
    }

    /// Enables or disables lazy Tier-2 OSR compilation (`--no-jit`).
    #[inline]
    pub fn set_jit_enabled(&mut self, enabled: bool) {
        self.jit_runtime.set_enabled(enabled);
    }

    /// Returns `true` when lazy or pre-attached Tier-2 OSR JIT is permitted.
    #[inline]
    #[must_use]
    pub fn jit_enabled(&self) -> bool {
        self.jit_runtime.is_enabled()
    }

    /// Returns `true` when a Tier-2 [`ForgeJitBackend`] has been instantiated or attached.
    #[inline]
    #[must_use]
    pub fn has_jit(&self) -> bool {
        self.jit_runtime.has_jit()
    }

    /// Returns the number of cached native OSR loop entries compiled in this VM's runtime.
    #[inline]
    #[must_use]
    pub fn osr_compiled_count(&self) -> usize {
        self.jit_runtime.osr_compiled_count()
    }

    /// Returns executable bytes currently mapped by the JIT backend.
    #[inline]
    #[must_use]
    pub fn jit_mapped_bytes(&self) -> usize {
        self.jit_runtime.mapped_bytes()
    }

    /// Returns how many times the JIT runtime flushed and retried after budget exhaustion.
    #[inline]
    #[must_use]
    pub fn jit_flush_count(&self) -> u64 {
        self.jit_runtime.flush_count()
    }

    /// Returns the reason JIT compilation is currently disabled, or `None` if enabled.
    #[inline]
    #[must_use]
    pub fn jit_disable_reason(&self) -> Option<JitDisableReason> {
        self.jit_runtime.disable_reason()
    }

    /// Overrides the executable code byte budget on the underlying JIT runtime.
    #[inline]
    pub fn set_jit_code_budget_bytes(&self, bytes: usize) {
        self.jit_runtime.set_code_budget_bytes(bytes);
    }

    /// Flushes all live JIT slots and releases the active arena chunk.
    #[inline]
    pub fn flush_jit_code_cache(&mut self) {
        self.func_jit_cache.clear();
        self.jit_runtime.flush_code_cache();
        self.func_jit_cache_epoch = self.jit_runtime.func_cache_epoch();
    }

    /// Compiles and caches a Tier-2 native entry via the attached [`ForgeJitBackend`].
    ///
    /// # Errors
    /// Returns [`JitCompileError`] on JIT failure, or `Ok(None)` if no backend is attached.
    pub fn compile_mir_jit(
        &mut self,
        func_id: u64,
        mir: &MirFunction,
        tier: JitOptTier,
    ) -> Result<Option<Arc<CompiledCode>>, JitCompileError> {
        let Some(compiled) =
            self.jit_runtime
                .compile_direct(MirFuncId(func_id as u32), mir, tier)?
        else {
            return Ok(None);
        };
        self.compiled_jit.insert(func_id, Arc::clone(&compiled));
        Ok(Some(compiled))
    }

    /// Returns elapsed whole seconds since VM creation (`$SECONDS`).
    #[inline]
    #[must_use]
    pub fn elapsed_seconds(&self) -> u64 {
        self.start_instant.elapsed().as_secs()
    }

    /// Compiles and executes `unit` against `state` and `world`.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on verification, state, OS, runtime, call-depth, or `exit` events.
    pub fn exec_hir<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
        unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        self.exec_hir_arc(state, world, builtins, host, Arc::new(unit.clone()))
    }

    /// Compiles and executes an `Arc<HirUnit>` using the explicit heap-stack VM loop.
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on verification, state, OS, runtime, call-depth, or `exit` events.
    pub fn exec_hir_arc<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
        unit: Arc<HirUnit>,
    ) -> Result<ExitStatus, VmError> {
        let root_chunk = compile_hir(unit)?;
        self.exec_chunk(state, world, builtins, host, root_chunk)
    }

    pub(super) fn get_or_compile_function(
        &mut self,
        entry: &osh_state::FunctionEntry,
        interner: &mut osh_core::Interner,
    ) -> Result<Arc<BytecodeChunk>, VmError> {
        let func_id = entry.id;
        if let Some((cached_id, ref chunk)) = self.last_func_chunk
            && cached_id == func_id
        {
            return Ok(Arc::clone(chunk));
        }
        if let Ok(map) = self.chunk_cache.0.lock()
            && let Some(chunk) = map.get(&func_id)
        {
            let hit = Arc::clone(chunk);
            self.last_func_chunk = Some((func_id, Arc::clone(&hit)));
            return Ok(hit);
        }
        let hir = entry
            .try_hir_with_interner(interner)
            .map_err(|e| VmError::Runtime(format!("corrupt lazy function bytecode: {e}")))?;
        let compiled = crate::bytecode::compile_hir_subroot(
            Arc::clone(hir),
            entry.root,
            entry.func_line_base,
            Some(func_id),
        )?;
        if let Ok(mut map) = self.chunk_cache.0.lock() {
            map.insert(func_id, Arc::clone(&compiled));
        }
        self.last_func_chunk = Some((func_id, Arc::clone(&compiled)));
        Ok(compiled)
    }

    /// Executes an already-compiled, validated [`BytecodeChunk`] directly (skipping `verify_hir` and `compile_hir`).
    ///
    /// # Errors
    ///
    /// Returns [`VmError`] on state, OS, runtime, call-depth, or `exit` events.
    pub fn exec_chunk<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
        root_chunk: Arc<BytecodeChunk>,
    ) -> Result<ExitStatus, VmError> {
        if state.core.options.no_exec() {
            step::report_no_exec_bad_subst(&root_chunk.unit, state, world);
            return Ok(state.core.last_status);
        }
        let mut frames = std::mem::take(&mut self.reusable_frames);
        frames.clear();
        self.push_proc_sub_scope();
        let outer_line_base =
            std::mem::replace(&mut self.func_line_base, root_chunk.func_line_base);
        let res = (|| -> Result<ExitStatus, VmError> {
            let pushed_base_eval_ctx = state.core.eval_context.is_empty();
            if pushed_base_eval_ctx {
                let base = if state.core.interactive || state.core.script_name.is_some() {
                    "toplevel"
                } else {
                    "cmdarg"
                };
                state.core.eval_context.push(SmallBytes::from(base));
            }
            state.core.trap_run.names_command |= state.core.options.dialect.caps().bash_ext
                && state.core.interner.lookup(b"BASH_COMMAND").is_some();
            let mut cur_chunk = Arc::clone(&root_chunk);
            let in_eval_no_lineno = state
                .core
                .eval_context
                .last()
                .is_some_and(|tok| tok.as_bytes() == b"eval")
                && !state.core.options.get(osh_core::OptId::EvalLineno);
            let preserve_root_lineno = in_eval_no_lineno
                || self
                    .lookup_sym_cached(0, &state.core.interner, b"ZSH_DEBUG_CMD")
                    .is_some_and(|sym| {
                        state
                            .core
                            .scopes
                            .get(sym)
                            .is_some_and(|slot| slot.value.is_some())
                    });
            let mut root_frame = CallFrame::new_root(root_chunk);
            root_frame.pushed_eval_context = pushed_base_eval_ctx;
            frames.push(root_frame);

            loop {
                if traps::check_deadline_expired(state, world) {
                    self.drain_all_frames(&mut frames, state, world, host);
                    return Ok(traps::host_abort_status(state));
                }
                if state.core.options.no_exec() {
                    step::report_no_exec_bad_subst(&cur_chunk.unit, state, world);
                    self.drain_all_frames(&mut frames, state, world, host);
                    return Ok(state.core.last_status);
                }
                let Some(frame) = frames.last_mut() else {
                    return Ok(state.core.last_status);
                };
                if frame.pc >= frame.chunk.ops.len() {
                    let finished = frames.pop().expect("checked non-empty");
                    let was_fn = finished.is_function;
                    let trap_flow = self.cleanup_finished_frame(finished, state, world, host)?;
                    if let Some(flow) = trap_flow {
                        self.unwind_or_drain(&mut frames, flow, None, state, world, host)?;
                    } else if was_fn && !frames.is_empty() {
                        let err_flow = traps::check_err_action(self, state, world, host)?;
                        if !matches!(err_flow, ControlFlow::Normal) {
                            self.unwind_or_drain(&mut frames, err_flow, None, state, world, host)?;
                        }
                        if let Some(caller) = frames.last() {
                            let (pc, chunk) = (caller.pc as u32, Arc::clone(&caller.chunk));
                            self.handle_debug_after(&mut frames, &chunk, pc, state, world, host)?;
                        }
                    }
                    continue;
                }

                let (cur_pc, op, frame_is_fn) =
                    (frame.pc, frame.chunk.ops[frame.pc], frame.is_function);
                if !Arc::ptr_eq(&cur_chunk, &frame.chunk) {
                    cur_chunk = Arc::clone(&frame.chunk);
                    self.func_line_base = cur_chunk.func_line_base;
                }
                if (frame_is_fn || !preserve_root_lineno)
                    && let Some(&ln) = cur_chunk.pc_lines.get(cur_pc)
                    && ln != u32::MAX
                {
                    state.core.current_lineno = ln;
                }
                if self.before_op(&mut frames, &cur_chunk, cur_pc, state, world, host)? {
                    continue;
                }
                let pre_depth = frames.len();
                frames.last_mut().expect("active frame").pc = cur_pc + 1;
                self.in_tail_exec =
                    self.tail_exit_eligible && unwind::is_tail_exit_op(op, &frames, state);
                let mut op_res =
                    self.execute_op(&mut frames, &cur_chunk, op, state, world, builtins, host);
                if state.core.options.dialect.caps().diag_style == osh_core::DiagStyle::PosixBash {
                    op_res = op_res.map_err(|err| diag::report_sh_error(err, state, world));
                }
                self.in_tail_exec = false;

                match op_res {
                    Ok(ControlFlow::Normal) => {
                        if frames.len() == pre_depth
                            && debug_trap::has_debug_trap(state)
                            && let Some(active) = frames.last()
                        {
                            let pc = active.pc as u32;
                            self.handle_debug_after(
                                &mut frames,
                                &cur_chunk,
                                pc,
                                state,
                                world,
                                host,
                            )?;
                        }
                    }
                    Ok(flow) | Err(VmError::Control(flow)) => {
                        self.unwind_or_drain(&mut frames, flow, None, state, world, host)?;
                    }
                    Err(VmError::Exit(st)) => {
                        self.unwind_or_drain(
                            &mut frames,
                            ControlFlow::Exit(st),
                            None,
                            state,
                            world,
                            host,
                        )?;
                    }
                    Err(err) => {
                        self.unwind_or_drain(
                            &mut frames,
                            ControlFlow::Normal,
                            Some(err),
                            state,
                            world,
                            host,
                        )?;
                    }
                }
            }
        })();
        self.func_line_base = outer_line_base;
        let chunk_psubs = self.pop_proc_sub_scope(state);
        self.cleanup_proc_subs(state, world, chunk_psubs);
        frames.clear();
        if self.reusable_frames.capacity() < frames.capacity() {
            self.reusable_frames = frames;
        }
        self.sync_func_jit_cache(&state.core.functions);
        res
    }
}
