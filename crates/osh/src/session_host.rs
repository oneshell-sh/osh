//! `SessionHost` evaluation driver implementing [`EvalHost`] with file-backed `bc-v1` / `.zwc` caching.

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SourceId, SyntaxOptions};
use osh_frontend::{DialectFrontend, SourceCursor, SyntaxView};
use osh_state::ShellState;
use osh_sys::{FileMeta, OsWorld};
use osh_vm::bytecode::codec::{CachedEntry, exec_cached_entry};
use osh_vm::vm::SharedChunkCache;
use osh_vm::{
    ControlFlow, FileStamp, SharedJitRuntime, ShellVm, VmError, compile_hir, fast_hash64,
};

use crate::alias_snapshot::AliasSnapshot;
pub(crate) use crate::bc_cache::read_file_with_meta_via_world;
use crate::bc_cache::{
    BytecodeDiskCache, CacheMode, FileCacheCtx, RecordedChunk, compute_eval_cache_key,
    compute_file_cache_key, disabled_reswords_fp, format_file_syntax_error, load_zwc_or_warn,
    write_stderr_all,
};
use crate::dialect_dispatch::AnyFrontend;
use crate::eval_cache::{
    SmallEvalCache, cached_entry_start_line, chunk_is_noop, exec_batch_items, exec_cached_chunks,
    resume_after_discard,
};
use crate::histfile::HistFileTracker;
use crate::parse_diag::{format_open_heredoc_warning, format_parse_diag, format_sh_syntax_error};
use crate::stdin_loop::confirm_rm_star_if_needed;

/// Parse origin controlling Zsh diagnostic prefixing (`-c`, stdin, or `eval`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ParseOrigin {
    CommandString,
    Stdin,
    Eval,
}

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
    pub(crate) hist_tracker: HistFileTracker,
    pub(crate) interactive_hist_enabled: bool,
    pub(crate) eval_depth: u32,
    /// The lowest address that the stack may reach before another `eval` fails.
    pub(crate) eval_stack_floor: usize,
    /// A syntax error ended a script that Bash reads from its standard input.
    pub(crate) stdin_rejected: bool,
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
        if state.aliases.is_empty() {
            0
        } else {
            self.aliases.sync(&state.aliases, &state.interner);
            self.aliases.content_fingerprint()
        }
    }

    fn exec_chunks<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        chunks: Vec<RecordedChunk>,
        track_eval_lineno: bool,
    ) -> Result<ExitStatus, VmError> {
        exec_batch_items(
            vm,
            state,
            chunks,
            |r| chunk_is_noop(&r.chunk),
            |vm, state, rec| {
                if track_eval_lineno
                    && !state.hot_opt(osh_state::HotOptions::EVAL_LINENO)
                    && let Some(&line) = rec.chunk.pc_lines.first()
                    && line > 0
                {
                    state.current_lineno = line;
                }
                vm.exec_chunk(state, world, builtins, self, rec.chunk)
            },
        )
    }

    fn exec_cached_entries<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        entries: Vec<CachedEntry>,
        eval_lineno_source: Option<&[u8]>,
    ) -> Result<ExitStatus, VmError> {
        exec_batch_items(
            vm,
            state,
            entries,
            |e| matches!(e, CachedEntry::Chunk(c) if chunk_is_noop(&c.chunk)),
            |vm, state, entry| {
                if let Some(src) = eval_lineno_source
                    && !state.hot_opt(osh_state::HotOptions::EVAL_LINENO)
                    && let Some(line) = cached_entry_start_line(src, &entry)
                {
                    state.current_lineno = line;
                }
                exec_cached_entry(vm, state, world, builtins, self, entry)
            },
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "file cache probe carries file identity, syntax, and fingerprint keys"
    )]
    fn load_file_bc_cache(
        &mut self,
        mode: CacheMode,
        path: &[u8],
        meta: FileMeta,
        source: &[u8],
        source_id: SourceId,
        syntax_opts: SyntaxOptions,
        alias_fp: u64,
        dis_fp: u64,
        force_comments: bool,
        state: &mut ShellState,
    ) -> (Option<Vec<CachedEntry>>, Option<(String, FileStamp)>) {
        if !self.bc_cache.is_eligible(source.len()) {
            return (None, None);
        }
        let key = compute_file_cache_key(mode, path, syntax_opts, alias_fp, dis_fp, force_comments);
        let stamp = FileStamp::from_meta_and_bytes(meta, source);
        let hit = self.bc_cache.load(
            &key,
            stamp,
            source,
            source_id,
            Arc::make_mut(&mut state.interner),
        );
        let miss = (hit.is_none() && !self.bc_cache.is_disabled()).then_some((key, stamp));
        (hit, miss)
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
        let mut last_status = state.last_status;
        let allow_tail = vm.tail_exit_eligible;

        let mut cache_miss: Option<(String, FileStamp)> = None;
        if !state.no_exec
            && let Some(fctx) = file_ctx
            && fctx.meta.is_file
        {
            let zwc_hit = load_zwc_or_warn(
                world,
                fctx.diag_prefix,
                fctx.path,
                fctx.meta,
                source,
                source_id,
                Arc::make_mut(&mut state.interner),
            )
            .map(|chunks| chunks.into_iter().map(CachedEntry::Chunk).collect());
            let cached_entries = if zwc_hit.is_some() {
                zwc_hit
            } else {
                let mut init_opts = state.syntax;
                if force_comments {
                    init_opts.interactive_comments = true;
                }
                let init_alias_fp = self.current_alias_content_fp(state);
                let init_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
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
                let mut fallback_pos: Option<usize> = None;
                let mut last_end_and_comments: Option<(u32, bool)> = None;
                for entry in cached_entries {
                    let mut cur_opts = state.syntax;
                    if force_comments {
                        cur_opts.interactive_comments = true;
                    }
                    let cur_alias_fp = self.current_alias_content_fp(state);
                    let cur_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
                    if entry.matches_guard(cur_opts, cur_alias_fp, cur_dis_fp) {
                        last_end_and_comments =
                            Some((entry.end_byte(), entry.syntax_opts().interactive_comments));
                        let result = exec_cached_entry(vm, state, world, builtins, self, entry);
                        last_status = resume_after_discard(state, result)?;
                        state.last_status = last_status;
                    } else {
                        fallback_pos = Some(entry.start_byte() as usize);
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
            state.last_status = st;
            vm.tail_exit_eligible = allow_tail;
            return Ok(st);
        }

        let mut recorded: Vec<RecordedChunk> = Vec::new();
        let mut unit_count = 0usize;
        let mut saw_open_heredoc = false;
        let mut single_chunk = None;
        loop {
            let start_byte = cursor.pos() as u32;
            let mut syntax_opts = state.syntax;
            if force_comments {
                syntax_opts.interactive_comments = true;
            }
            let frontend = self.frontend;
            let (parsed, cur_alias_fp) =
                if state.aliases.is_empty() && state.disabled_reswords.is_empty() {
                    let view = SyntaxView::with_options(&syntax_opts);
                    let interner = Arc::make_mut(&mut state.interner);
                    (frontend.parse_next_unit(&mut cursor, &view, interner), 0)
                } else {
                    self.aliases.sync(&state.aliases, &state.interner);
                    let alias_fp = self.aliases.content_fingerprint();
                    self.aliases
                        .sync_disabled_reswords(&state.disabled_reswords);
                    let view = SyntaxView::new(&syntax_opts, &self.aliases);
                    let interner = Arc::make_mut(&mut state.interner);
                    (
                        frontend.parse_next_unit(&mut cursor, &view, interner),
                        alias_fp,
                    )
                };

            if let Some(open) = cursor.take_open_heredoc()
                && state.policy.dialect != DialectId::Zsh
            {
                saw_open_heredoc = true;
                let msg = format_open_heredoc_warning(state, source, &open);
                write_stderr_all(world, &msg);
            }
            let unit = match parsed {
                Ok(Some(mut u)) => {
                    if u.source_line_base > 0 {
                        u.source_line_base += state.text_line_base;
                    }
                    u
                }
                Ok(None) => break,
                Err(diag) if state.policy.dialect != DialectId::Zsh => {
                    let msg = format_sh_syntax_error(state, source, &diag, origin);
                    write_stderr_all(world, &msg);
                    if diag.discards_line {
                        last_status = ExitStatus::FAILURE;
                        state.last_status = last_status;
                        continue;
                    }
                    self.stdin_rejected |= origin == ParseOrigin::Stdin;
                    vm.tail_exit_eligible = allow_tail;
                    return Ok(ExitStatus::MISUSE);
                }
                Err(diag) => {
                    let msg = match file_ctx {
                        Some(fctx) => format_file_syntax_error(fctx.path, source, &diag, false),
                        None => format_parse_diag(state, source, &diag, origin),
                    };
                    return Err(VmError::SyntaxError(msg));
                }
            };

            if !confirm_rm_star_if_needed(state, world, &unit) {
                last_status = ExitStatus::FAILURE;
                state.last_status = last_status;
                continue;
            }
            if state.no_exec {
                osh_vm::report_no_exec_bad_subst(&unit, state, world);
                last_status = state.last_status;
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
                    disabled_reswords_fp: disabled_reswords_fp(&state.disabled_reswords),
                    chunk: Arc::clone(&chunk),
                });
            }

            vm.tail_exit_eligible =
                allow_tail && cursor.remaining().iter().all(u8::is_ascii_whitespace);
            let result = vm.exec_chunk(state, world, builtins, self, chunk);
            last_status = resume_after_discard(state, result)?;
            state.last_status = last_status;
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
                .store_recorded(&key, stamp, &recorded, &state.interner);
        }
        Ok(last_status)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "batch parse+compile helper carries fixed syntax and cache fingerprints"
    )]
    pub(crate) fn parse_compile_batch(
        &mut self,
        state: &mut ShellState,
        source_id: SourceId,
        source: &[u8],
        syntax_opts: SyntaxOptions,
        alias_fp: u64,
        dis_fp: u64,
        allow_aliases: bool,
        file_diag: Option<(&[u8], bool)>,
        origin: ParseOrigin,
    ) -> Result<Vec<RecordedChunk>, VmError> {
        let mut cursor = SourceCursor::new(source_id, source);
        let use_aliases =
            allow_aliases && (!state.aliases.is_empty() || !state.disabled_reswords.is_empty());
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
        let mut recorded = Vec::new();
        let frontend = self.frontend;
        loop {
            let start_byte = cursor.pos() as u32;
            let parsed = {
                let interner = Arc::make_mut(&mut state.interner);
                frontend.parse_next_unit(&mut cursor, &view, interner)
            };
            let Some(u) = parsed.map_err(|d| {
                let msg = match file_diag {
                    Some((p, wrapped)) => format_file_syntax_error(p, source, &d, wrapped),
                    None => format_parse_diag(state, source, &d, origin),
                };
                VmError::SyntaxError(msg)
            })?
            else {
                break;
            };
            let chunk = compile_hir(Arc::new(u))?;
            let end_byte = cursor.pos().max(start_byte as usize) as u32;
            recorded.push(RecordedChunk {
                start_byte,
                end_byte,
                syntax_opts,
                alias_fingerprint: alias_fp,
                disabled_reswords_fp: dis_fp,
                chunk,
            });
        }
        Ok(recorded)
    }

    /// Parses all top-level statements in `source` up front using the current `SyntaxView`
    /// before executing them (matching Zsh `execstring` for `-c` and `eval`).
    ///
    /// Large batches (`>= 2048` bytes) use 2-hit admission via `eval_seen.bin` so static init
    /// payloads promote to `bc-v1` on the second observation while dynamic hooks never write
    /// `.oshbc` files.
    #[allow(
        clippy::too_many_arguments,
        reason = "batch evaluator accepts parse origin for Zsh diagnostic formatting"
    )]
    pub(crate) fn eval_batch<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
        force_comments: bool,
        origin: ParseOrigin,
    ) -> Result<ExitStatus, VmError> {
        // Only Zsh parses the whole text before it runs the first command.
        if state.policy.dialect != DialectId::Zsh {
            return self.eval_incremental_with_origin(
                state,
                world,
                vm,
                builtins,
                source,
                force_comments,
                None,
                origin,
            );
        }
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        let source_id = self.alloc_source_id();
        let track_eval_lineno =
            origin == ParseOrigin::Eval && state.hot_opt(osh_state::HotOptions::EVAL_LINENO);
        let mut syntax_opts = state.syntax;
        if force_comments {
            syntax_opts.interactive_comments = true;
        }

        let small_eval_key = SmallEvalCache::key_for(self, state, force_comments, source);
        if let Some(key) = small_eval_key
            && let Some(chunks) = self.small_eval_cache.get(key, source)
        {
            return exec_cached_chunks(
                self,
                state,
                world,
                vm,
                builtins,
                &chunks,
                track_eval_lineno,
            );
        }

        let cache_miss = if self.bc_cache.is_eligible(source.len()) {
            let init_alias_fp = self.current_alias_content_fp(state);
            let init_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
            let content_hash = fast_hash64(source);
            let (eval_fp, key) = compute_eval_cache_key(
                content_hash,
                source.len(),
                syntax_opts,
                init_alias_fp,
                init_dis_fp,
                force_comments,
            );
            let stamp = FileStamp {
                dev: 0,
                ino: 0,
                size: source.len() as u64,
                mtime_sec: 0,
                mtime_nsec: 0,
                content_hash,
            };
            if let Some(entries) = self.bc_cache.load(
                &key,
                stamp,
                source,
                source_id,
                Arc::make_mut(&mut state.interner),
            ) && entries
                .iter()
                .all(|e| e.matches_guard(syntax_opts, init_alias_fp, init_dis_fp))
            {
                let lineno_src = track_eval_lineno.then_some(source);
                return self.exec_cached_entries(state, world, vm, builtins, entries, lineno_src);
            }
            Some((eval_fp, key, stamp, init_alias_fp, init_dis_fp))
        } else {
            None
        };

        let (alias_fp, dis_fp) = cache_miss
            .as_ref()
            .map_or((0, 0), |&(_, _, _, afp, dfp)| (afp, dfp));
        let recorded = self.parse_compile_batch(
            state,
            source_id,
            source,
            syntax_opts,
            alias_fp,
            dis_fp,
            true,
            None,
            origin,
        )?;

        if let Some(key) = small_eval_key {
            let chunks: Arc<[Arc<_>]> = recorded.iter().map(|r| Arc::clone(&r.chunk)).collect();
            self.small_eval_cache
                .insert(key, source, Arc::clone(&chunks));
            return exec_cached_chunks(
                self,
                state,
                world,
                vm,
                builtins,
                &chunks,
                track_eval_lineno,
            );
        }
        if let Some((eval_fp, key, stamp, _, _)) = cache_miss
            && self.bc_cache.check_or_record_eval_seen(eval_fp)
        {
            self.bc_cache
                .store_recorded(&key, stamp, &recorded, &state.interner);
        }

        self.exec_chunks(state, world, vm, builtins, recorded, track_eval_lineno)
    }

    /// Batch-evaluates a file-backed `$fpath` autoload file with `bc-v1` / `.zwc` caching.
    #[allow(
        clippy::too_many_arguments,
        reason = "autoload cache path carries file identity and wrapper mode"
    )]
    pub(crate) fn eval_autoload_file<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        path: &[u8],
        meta: FileMeta,
        source: &[u8],
        wrapped: bool,
    ) -> Result<ExitStatus, VmError> {
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        let source_id = self.alloc_source_id();
        let mut syntax_opts = state.syntax;
        syntax_opts.interactive_comments = true;
        let init_alias_fp = self.current_alias_content_fp(state);
        let init_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
        let mode = if wrapped {
            CacheMode::AutoloadWrapped
        } else {
            CacheMode::AutoloadRaw
        };

        let mut cache_miss: Option<(String, FileStamp)> = None;
        if meta.is_file {
            let zwc_diag_prefix = (!wrapped).then(|| state.diag_prefix(None));
            let zwc_hit = zwc_diag_prefix.as_deref().and_then(|prefix| {
                load_zwc_or_warn(
                    world,
                    prefix,
                    path,
                    meta,
                    source,
                    source_id,
                    Arc::make_mut(&mut state.interner),
                )
                .map(|chunks| chunks.into_iter().map(CachedEntry::Chunk).collect())
            });
            let cached = if zwc_hit.is_some() {
                zwc_hit
            } else {
                let (hit, miss) = self.load_file_bc_cache(
                    mode,
                    path,
                    meta,
                    source,
                    source_id,
                    syntax_opts,
                    init_alias_fp,
                    init_dis_fp,
                    false,
                    state,
                );
                cache_miss = miss;
                hit
            };

            if let Some(entries) = cached
                && entries
                    .iter()
                    .all(|e| e.matches_guard(syntax_opts, init_alias_fp, init_dis_fp))
            {
                return self.exec_cached_entries(state, world, vm, builtins, entries, None);
            }
        }

        let recorded = match self.parse_compile_batch(
            state,
            source_id,
            source,
            syntax_opts,
            init_alias_fp,
            init_dis_fp,
            true,
            Some((path, wrapped)),
            ParseOrigin::Eval,
        ) {
            Ok(rec) => rec,
            Err(VmError::SyntaxError(msg)) => {
                let mut line = msg.into_bytes();
                line.push(b'\n');
                write_stderr_all(world, &line);
                return Err(VmError::Control(ControlFlow::Return(ExitStatus::FAILURE)));
            }
            Err(err) => return Err(err),
        };
        if let Some((key, stamp)) = cache_miss {
            self.bc_cache
                .store_recorded(&key, stamp, &recorded, &state.interner);
        }
        self.exec_chunks(state, world, vm, builtins, recorded, false)
    }
}
