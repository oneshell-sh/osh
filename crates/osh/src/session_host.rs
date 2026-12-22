//! `SessionHost` evaluation driver implementing [`EvalHost`] with file-backed `bytecode` / `.zwc` caching.

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SourceId};
use osh_parse::{DialectFrontend, SourceCursor, SyntaxView};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::bytecode::codec::exec_cached_entry;
use osh_vm::vm::SharedChunkCache;
use osh_vm::{FileStamp, SharedJitRuntime, ShellVm, VmError, compile_hir};

use crate::alias_snapshot::AliasSnapshot;
pub(crate) use crate::bc_cache::read_file_with_meta_via_world;
use crate::bc_cache::{
    BytecodeDiskCache, CacheMode, FileCacheCtx, RecordedChunk, disabled_reswords_fp,
    format_file_syntax_error, load_zwc_or_warn, write_stderr_all,
};
use crate::dialect_dispatch::AnyFrontend;
use crate::eval_cache::{SmallEvalCache, resume_after_discard};
use crate::histfile_trace::{HistObserverSlot, ObserverSlot};
pub(crate) use osh_parse::diag::ParseOrigin;
use osh_parse::diag::{
    DiagContext, format_comsub_heredoc_warning, format_open_heredoc_warning, format_parse_diag,
    format_sh_syntax_error,
};

#[inline]
pub(crate) fn diag_context(state: &ShellState) -> DiagContext<'_> {
    DiagContext {
        dialect: state.core.options.dialect,
        arg0: state.core.arg0.as_bytes(),
        sh_diag_label: state.sh_diag_label(),
        interactive: state.core.interactive,
        text_line_base: state.core.text_line_base,
        eval_lineno: state.core.options.get(osh_core::OptId::EvalLineno),
        in_eval_frame: state
            .core
            .eval_context
            .last()
            .is_some_and(|t| t.as_bytes() == b"eval"),
        script_is_eval: state.core.script_name.as_ref().map(|s| s.as_bytes()) == Some(b"(eval)"),
        gnu_errfmt: state.core.options.dialect == osh_core::DialectId::Bash
            && state.get_bash_shopt("gnu_errfmt") == Some(true),
    }
}
use crate::stdin_loop::confirm_rm_star_if_needed;

/// Maximum number of warm nested [`ShellVm`] instances cached in [`SessionHost`].
const MAX_POOLED_VMS: usize = 8;

/// Host driver implementing [`EvalHost`] for recursive `eval`, `source`, `autoload`, and `zcompile`.
#[derive(Default, Debug)]
pub(crate) struct SessionHost {
    pub(crate) frontend: AnyFrontend,
    pub(crate) aliases: AliasSnapshot,
    pub(crate) bc_cache: BytecodeDiskCache,
    pub(crate) small_eval_cache: SmallEvalCache,
    pub(crate) next_source_id: u32,
    pub(crate) jit_enabled: bool,
    pub(crate) shared_jit: SharedJitRuntime,
    pub(crate) shared_chunk_cache: SharedChunkCache,
    pub(crate) vm_pool: Vec<ShellVm>,
    pub(crate) hist_observer: HistObserverSlot,
    pub(crate) fg_job_observer: ObserverSlot<osh_vm::FgJobObserver>,
    pub(crate) osr_observer: ObserverSlot<osh_vm::OsrObserver>,
    pub(crate) pipe_observer: ObserverSlot<osh_vm::PipeObserver>,
    pub(crate) bash_hist_prev_on: bool,
    pub(crate) suppress_bash_hist_loop: bool,
    pub(crate) eval_depth: u32,
    /// The lowest address that the stack may reach before another `eval` fails.
    pub(crate) eval_stack_floor: usize,
    /// A syntax error ended a script that Bash reads from its standard input.
    pub(crate) stdin_rejected: bool,
}

struct SuppressBashHistLoopGuard<'a> {
    host: &'a mut SessionHost,
    prev: bool,
}

impl<'a> SuppressBashHistLoopGuard<'a> {
    fn enter(host: &'a mut SessionHost) -> Self {
        let prev = std::mem::replace(&mut host.suppress_bash_hist_loop, true);
        Self { host, prev }
    }
}

impl Drop for SuppressBashHistLoopGuard<'_> {
    fn drop(&mut self) {
        self.host.suppress_bash_hist_loop = self.prev;
    }
}

impl SessionHost {
    pub(crate) fn for_dialect(dialect: DialectId) -> Self {
        Self {
            frontend: AnyFrontend::for_dialect(dialect),
            bc_cache: BytecodeDiskCache::new(false),
            jit_enabled: true,
            ..Self::default()
        }
    }

    pub(crate) fn alloc_source_id(&mut self) -> SourceId {
        let id = SourceId(self.next_source_id);
        self.next_source_id = self.next_source_id.wrapping_add(1);
        id
    }

    pub(crate) fn take_vm(&mut self) -> ShellVm {
        let mut vm = self.vm_pool.pop().unwrap_or_else(|| {
            let mut v = ShellVm::new_lazy_jit(self.jit_enabled);
            v.set_runtime_parser(AnyFrontend::runtime_parser);
            v.set_shared_chunk_cache(&self.shared_chunk_cache);
            v.set_shared_jit_runtime(&self.shared_jit);
            v
        });
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        vm.set_shared_jit_runtime(&self.shared_jit);
        vm.set_fg_job_observer(self.fg_job_observer.0.clone());
        vm.set_osr_observer(self.osr_observer.0.clone());
        vm.set_pipe_observer(self.pipe_observer.0.clone());
        vm
    }

    pub(crate) fn return_vm(&mut self, mut vm: ShellVm) {
        vm.tail_exit_eligible = false;
        if self.vm_pool.len() < MAX_POOLED_VMS {
            self.vm_pool.push(vm);
        }
    }

    #[inline]
    pub(crate) fn current_alias_content_fp(&mut self, state: &ShellState) -> u64 {
        if state.core.aliases.is_empty() {
            0
        } else {
            self.aliases.sync(&state.core.aliases, &state.core.interner);
            self.aliases.content_fingerprint()
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "incremental evaluator accepts optional file cache identity"
    )]
    pub(crate) fn eval_incremental<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
        force_comments: bool,
        file_ctx: Option<FileCacheCtx<'_>>,
    ) -> Result<ExitStatus, VmError> {
        self.eval_incremental_with_origin(
            state,
            world,
            vm,
            builtins,
            source,
            force_comments,
            file_ctx,
            ParseOrigin::Eval,
        )
    }

    pub(crate) fn exec_zwc_entries<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        entries: Vec<osh_vm::bytecode::codec::CachedEntry>,
    ) -> Result<ExitStatus, VmError> {
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        let lazy_count = entries
            .iter()
            .filter(|e| matches!(e, osh_vm::bytecode::codec::CachedEntry::LazyFunc(_)))
            .count();
        if lazy_count > 0 {
            state.functions_mut().reserve(lazy_count);
        }
        let mut last_status = state.core.last_status;
        for entry in entries {
            let result = exec_cached_entry(vm, state, world, builtins, self, entry);
            last_status = resume_after_discard(state, result)?;
            state.core.last_status = last_status;
        }
        Ok(last_status)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "incremental evaluator accepts optional file cache identity and parse origin"
    )]
    pub(crate) fn eval_incremental_with_origin<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
        force_comments: bool,
        file_ctx: Option<FileCacheCtx<'_>>,
        origin: ParseOrigin,
    ) -> Result<ExitStatus, VmError> {
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        let source_id = self.alloc_source_id();
        let mut cursor = SourceCursor::new(source_id, source);
        let mut last_status = state.core.last_status;
        let allow_tail = vm.tail_exit_eligible;

        let bash_hist_loop_enabled = !self.suppress_bash_hist_loop
            && self.eval_depth == 0
            && !state.core.interactive
            && origin != ParseOrigin::CommandString;
        let bash_hist_is_active = |st: &ShellState| {
            bash_hist_loop_enabled
                && st.core.options.dialect == DialectId::Bash
                && (st.get_bash_option("history") == Some(true)
                    || st.get_bash_option("histexpand") == Some(true))
        };

        let mut cache_miss: Option<(String, FileStamp)> = None;
        if !state.core.options.no_exec()
            && let Some(fctx) = file_ctx
            && fctx.meta.is_file
        {
            let zwc_allowed = !fctx.skip_zwc_probe
                && state.core.options.dialect == DialectId::Zsh
                && self.bc_cache.is_eligible(usize::MAX)
                && !std::env::var_os("OSH_NO_CACHE").is_some_and(|v| !v.is_empty() && v != "0");
            let zwc_hit = zwc_allowed
                .then(|| {
                    load_zwc_or_warn(
                        world,
                        fctx.diag_prefix,
                        fctx.path,
                        fctx.meta,
                        source,
                        source_id,
                        Arc::make_mut(&mut state.core.interner),
                    )
                })
                .flatten();
            let from_zwc = zwc_hit.is_some();
            let cached_entries = if zwc_hit.is_some() {
                zwc_hit
            } else if bash_hist_is_active(state) {
                None
            } else {
                let mut init_opts = state.syntax_view();
                if force_comments {
                    init_opts.interactive_comments = true;
                }
                let init_alias_fp = self.current_alias_content_fp(state);
                let init_dis_fp = disabled_reswords_fp(&state.core.disabled_reswords);
                let (hit, miss) = self.load_file_bc_cache(
                    CacheMode::FileIncremental,
                    fctx.path,
                    fctx.meta,
                    source,
                    source_id,
                    init_opts,
                    init_alias_fp,
                    init_dis_fp,
                    force_comments,
                    state,
                );
                cache_miss = miss;
                hit
            };

            if let Some(cached_entries) = cached_entries {
                let lazy_count = cached_entries
                    .iter()
                    .filter(|e| matches!(e, osh_vm::bytecode::codec::CachedEntry::LazyFunc(_)))
                    .count();
                if lazy_count > 0 {
                    state.functions_mut().reserve(lazy_count);
                }
                let mut fallback_pos: Option<usize> = None;
                let mut last_end_and_comments: Option<(u32, bool)> = None;
                for entry in cached_entries {
                    let guard_ok = if from_zwc {
                        true
                    } else {
                        let mut cur_opts = state.syntax_view();
                        if force_comments {
                            cur_opts.interactive_comments = true;
                        }
                        let cur_alias_fp = self.current_alias_content_fp(state);
                        let cur_dis_fp = disabled_reswords_fp(&state.core.disabled_reswords);
                        !bash_hist_is_active(state)
                            && entry.matches_guard(cur_opts, cur_alias_fp, cur_dis_fp)
                    };
                    if guard_ok {
                        last_end_and_comments =
                            Some((entry.end_byte(), entry.syntax_opts().interactive_comments));
                        let result = exec_cached_entry(vm, state, world, builtins, self, entry);
                        last_status = resume_after_discard(state, result)?;
                        state.core.last_status = last_status;
                    } else {
                        fallback_pos = Some(entry.start_byte() as usize);
                        break;
                    }
                }
                if !from_zwc
                    && fallback_pos.is_none()
                    && let Some((end_byte, prev_comments)) = last_end_and_comments
                    && (end_byte as usize) < source.len()
                {
                    let cur_comments = force_comments || state.syntax_view().interactive_comments;
                    if cur_comments != prev_comments {
                        fallback_pos = Some(end_byte as usize);
                    }
                }
                match fallback_pos {
                    None => return Ok(last_status),
                    Some(pos) => cursor.set_pos(pos),
                }
            }
        }

        let small_eval_key = (origin == ParseOrigin::Eval && file_ctx.is_none())
            .then(|| SmallEvalCache::key_for(self, state, force_comments, source))
            .flatten();
        if let Some(key) = small_eval_key
            && let Some(chunks) = self.small_eval_cache.get(key, source)
            && chunks.len() == 1
        {
            let res = vm.exec_chunk(state, world, builtins, self, Arc::clone(&chunks[0]));
            let st = resume_after_discard(state, res)?;
            state.core.last_status = st;
            vm.tail_exit_eligible = allow_tail;
            return Ok(st);
        }

        let mut recorded: Vec<RecordedChunk> = Vec::new();
        let mut unit_count = 0usize;
        let mut saw_open_heredoc = false;
        let mut single_chunk = None;
        loop {
            crate::bash_script_hist::sync_bash_history_toggle(
                &mut self.bash_hist_prev_on,
                state,
                world,
            );
            if bash_hist_loop_enabled {
                let ws_adv = crate::bash_script_hist::skip_bash_ws_and_comments(
                    cursor.remaining(),
                    state,
                    world,
                );
                if ws_adv > 0 {
                    cursor.set_pos(cursor.pos() + ws_adv);
                    if cursor.remaining().is_empty() {
                        break;
                    }
                }
                let line_num = (source[..cursor.pos()]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count() as u32)
                    + 1
                    + state.core.text_line_base;
                match crate::bash_script_hist::maybe_expand_bash_next_line(
                    cursor.remaining(),
                    line_num,
                    state,
                    world,
                ) {
                    crate::bash_script_hist::BashHistExpStep::None => {}
                    crate::bash_script_hist::BashHistExpStep::PrintOnly(adv) => {
                        cursor.set_pos(cursor.pos() + adv);
                        continue;
                    }
                    crate::bash_script_hist::BashHistExpStep::Error(adv) => {
                        cursor.set_pos(cursor.pos() + adv);
                        last_status = ExitStatus::FAILURE;
                        state.core.last_status = last_status;
                        continue;
                    }
                    crate::bash_script_hist::BashHistExpStep::Expanded(exp_bytes, adv) => {
                        cursor.set_pos(cursor.pos() + adv);
                        crate::bash_script_hist::record_bash_unit_source(&exp_bytes, state, world);
                        let st = {
                            let guard = SuppressBashHistLoopGuard::enter(self);
                            guard.host.eval_incremental_with_origin(
                                state,
                                world,
                                vm,
                                builtins,
                                &exp_bytes,
                                force_comments,
                                None,
                                origin,
                            )
                        }?;
                        last_status = st;
                        state.core.last_status = st;
                        continue;
                    }
                }
            }
            let start_byte = cursor.pos() as u32;
            let mut syntax_opts = state.syntax_view();
            if force_comments {
                syntax_opts.interactive_comments = true;
            }
            let frontend = self.frontend;
            let (parsed, cur_alias_fp) =
                if state.core.aliases.is_empty() && state.core.disabled_reswords.is_empty() {
                    let view = SyntaxView::with_options(&syntax_opts);
                    let interner = Arc::make_mut(&mut state.core.interner);
                    (frontend.parse_next_unit(&mut cursor, &view, interner), 0)
                } else {
                    self.aliases.sync(&state.core.aliases, &state.core.interner);
                    let alias_fp = self.aliases.content_fingerprint();
                    self.aliases
                        .sync_disabled_reswords(&state.core.disabled_reswords);
                    let view = SyntaxView::new(&syntax_opts, &self.aliases);
                    let interner = Arc::make_mut(&mut state.core.interner);
                    (
                        frontend.parse_next_unit(&mut cursor, &view, interner),
                        alias_fp,
                    )
                };

            if let Some((pos, count)) = cursor.take_comsub_unterminated_heredoc()
                && state.core.options.dialect != DialectId::Zsh
            {
                let msg = format_comsub_heredoc_warning(diag_context(state), source, pos, count);
                write_stderr_all(world, &msg);
            }
            if let Some(open) = cursor.take_open_heredoc()
                && state.core.options.dialect != DialectId::Zsh
            {
                saw_open_heredoc = true;
                let msg = format_open_heredoc_warning(diag_context(state), source, &open);
                write_stderr_all(world, &msg);
            }
            let unit = match parsed {
                Ok(Some(mut u)) => {
                    if u.source_line_base > 0 {
                        u.source_line_base += state.core.text_line_base;
                    }
                    u
                }
                Ok(None) => break,
                Err(diag) if state.core.options.dialect != DialectId::Zsh => {
                    let msg = format_sh_syntax_error(diag_context(state), source, &diag, origin);
                    if !diag.discards_line
                        && origin == ParseOrigin::Eval
                        && state
                            .core
                            .eval_context
                            .last()
                            .is_some_and(|t| t.as_bytes() == b"eval")
                    {
                        return Err(VmError::SyntaxError(
                            String::from_utf8_lossy(&msg).into_owned(),
                        ));
                    }
                    write_stderr_all(world, &msg);
                    if diag.discards_line {
                        last_status = ExitStatus::FAILURE;
                        state.core.last_status = last_status;
                        continue;
                    }
                    self.stdin_rejected |= origin == ParseOrigin::Stdin;
                    vm.tail_exit_eligible = allow_tail;
                    return Ok(ExitStatus::MISUSE);
                }
                Err(diag) => {
                    let msg = match file_ctx {
                        Some(fctx) => format_file_syntax_error(fctx.path, source, &diag, false),
                        None => format_parse_diag(diag_context(state), source, &diag, origin),
                    };
                    return Err(VmError::SyntaxError(msg));
                }
            };

            if !confirm_rm_star_if_needed(state, world, &unit) {
                last_status = ExitStatus::FAILURE;
                state.core.last_status = last_status;
                continue;
            }
            if bash_hist_loop_enabled {
                let end_pos = cursor.pos().min(source.len());
                let raw_slice = &source[(start_byte as usize).min(end_pos)..end_pos];
                if raw_slice.contains(&b'\n')
                    && state.core.options.dialect == DialectId::Bash
                    && state.get_bash_option("histexpand") == Some(true)
                {
                    let start_ln = (source[..(start_byte as usize).min(source.len())]
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count() as u32)
                        + 1
                        + state.core.text_line_base;
                    match crate::bash_script_hist::expand_bash_multiline_unit(
                        raw_slice, start_ln, state, world,
                    ) {
                        Ok(Some((exp_bytes, print_only))) => {
                            crate::bash_script_hist::record_bash_unit_source(
                                &exp_bytes, state, world,
                            );
                            if !print_only {
                                let st = {
                                    let guard = SuppressBashHistLoopGuard::enter(self);
                                    guard.host.eval_incremental_with_origin(
                                        state,
                                        world,
                                        vm,
                                        builtins,
                                        &exp_bytes,
                                        force_comments,
                                        None,
                                        origin,
                                    )
                                }?;
                                last_status = st;
                                state.core.last_status = st;
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(()) => {
                            last_status = ExitStatus::FAILURE;
                            state.core.last_status = last_status;
                            continue;
                        }
                    }
                }
                crate::bash_script_hist::record_bash_unit_source(raw_slice, state, world);
            }
            if state.core.options.no_exec() {
                osh_vm::report_no_exec_bad_subst(&unit, state, world);
                last_status = state.core.last_status;
                if cache_miss.is_some() {
                    cache_miss = None;
                    recorded.clear();
                }
                continue;
            }
            let chunk = compile_hir(Arc::new(unit))?;
            unit_count += 1;
            if small_eval_key.is_some() {
                single_chunk = (unit_count == 1).then(|| Arc::clone(&chunk));
            }
            if cache_miss.is_some() {
                let end_byte = cursor.pos().max(start_byte as usize) as u32;
                recorded.push(RecordedChunk {
                    start_byte,
                    end_byte,
                    syntax_opts,
                    alias_fingerprint: cur_alias_fp,
                    disabled_reswords_fp: disabled_reswords_fp(&state.core.disabled_reswords),
                    chunk: Arc::clone(&chunk),
                });
            }

            vm.tail_exit_eligible =
                allow_tail && cursor.remaining().iter().all(u8::is_ascii_whitespace);
            let result = vm.exec_chunk(state, world, builtins, self, chunk);
            last_status = resume_after_discard(state, result)?;
            state.core.last_status = last_status;
        }
        vm.tail_exit_eligible = allow_tail;
        if let Some(key) = small_eval_key
            && !saw_open_heredoc
            && unit_count == 1
            && let Some(chunk) = single_chunk
        {
            self.small_eval_cache
                .insert(key, source, Arc::from([chunk]));
        }

        if let Some((key, stamp)) = cache_miss {
            self.bc_cache
                .store_recorded(&key, stamp, &recorded, &state.core.interner);
        }
        Ok(last_status)
    }
}
