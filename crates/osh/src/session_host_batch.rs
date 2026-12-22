//! Batch and autoload evaluation helpers for [`SessionHost`].

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SourceId, SyntaxOptions};
use osh_parse::{DialectFrontend, SourceCursor, SyntaxView};
use osh_state::ShellState;
use osh_sys::{FileMeta, OsWorld};
use osh_vm::bytecode::codec::{CachedEntry, exec_cached_entry};
use osh_vm::{ControlFlow, FileStamp, ShellVm, VmError, compile_hir, fast_hash64};

use crate::bc_cache::{
    CacheMode, RecordedChunk, compute_eval_cache_key, compute_file_cache_key, disabled_reswords_fp,
    format_file_syntax_error, load_zwc_or_warn, write_stderr_all,
};
use crate::eval_cache::{
    SmallEvalCache, cached_entry_start_line, chunk_is_noop, exec_batch_items, exec_cached_chunks,
};
use crate::session_host::diag_context;
use crate::session_host::{ParseOrigin, SessionHost};
use osh_parse::diag::format_parse_diag;

impl SessionHost {
    pub(crate) fn exec_chunks<W: OsWorld>(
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
                    && !state.core.options.get(osh_core::OptId::EvalLineno)
                    && let Some(&line) = rec.chunk.pc_lines.first()
                    && line > 0
                {
                    state.core.current_lineno = line;
                }
                vm.exec_chunk(state, world, builtins, self, rec.chunk)
            },
        )
    }

    pub(crate) fn exec_cached_entries<W: OsWorld>(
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
                    && !state.core.options.get(osh_core::OptId::EvalLineno)
                    && let Some(line) = cached_entry_start_line(src, &entry)
                {
                    state.core.current_lineno = line;
                }
                exec_cached_entry(vm, state, world, builtins, self, entry)
            },
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "file cache probe carries file identity, syntax, and fingerprint keys"
    )]
    pub(crate) fn load_file_bc_cache(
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
            Arc::make_mut(&mut state.core.interner),
        );
        let miss = (hit.is_none() && !self.bc_cache.is_disabled()).then_some((key, stamp));
        (hit, miss)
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
        let use_aliases = allow_aliases
            && (!state.core.aliases.is_empty() || !state.core.disabled_reswords.is_empty());
        if use_aliases {
            self.aliases.sync(&state.core.aliases, &state.core.interner);
            self.aliases
                .sync_disabled_reswords(&state.core.disabled_reswords);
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
                let interner = Arc::make_mut(&mut state.core.interner);
                frontend.parse_next_unit(&mut cursor, &view, interner)
            };
            let Some(u) = parsed.map_err(|d| {
                let msg = match file_diag {
                    Some((p, wrapped)) => format_file_syntax_error(p, source, &d, wrapped),
                    None => format_parse_diag(diag_context(state), source, &d, origin),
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
    /// payloads promote to `bytecode` on the second observation while dynamic hooks never write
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
        if state.core.options.dialect != DialectId::Zsh {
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
            origin == ParseOrigin::Eval && state.core.options.get(osh_core::OptId::EvalLineno);
        let mut syntax_opts = state.syntax_view();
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
            let init_dis_fp = disabled_reswords_fp(&state.core.disabled_reswords);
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
                Arc::make_mut(&mut state.core.interner),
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
                .store_recorded(&key, stamp, &recorded, &state.core.interner);
        }

        self.exec_chunks(state, world, vm, builtins, recorded, track_eval_lineno)
    }

    /// Batch-evaluates a file-backed `$fpath` autoload file with `bytecode` / `.zwc` caching.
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
        let mut syntax_opts = state.syntax_view();
        syntax_opts.interactive_comments = true;
        let init_alias_fp = self.current_alias_content_fp(state);
        let init_dis_fp = disabled_reswords_fp(&state.core.disabled_reswords);
        let mode = if wrapped {
            CacheMode::AutoloadWrapped
        } else {
            CacheMode::AutoloadRaw
        };

        let mut cache_miss: Option<(String, FileStamp)> = None;
        if meta.is_file {
            let zwc_allowed = !wrapped
                && state.core.options.dialect == DialectId::Zsh
                && self.bc_cache.is_eligible(usize::MAX)
                && !std::env::var_os("OSH_NO_CACHE").is_some_and(|v| !v.is_empty() && v != "0");
            let zwc_hit = zwc_allowed
                .then(|| {
                    let prefix = state.diag_prefix(None);
                    load_zwc_or_warn(
                        world,
                        &prefix,
                        path,
                        meta,
                        source,
                        source_id,
                        Arc::make_mut(&mut state.core.interner),
                    )
                })
                .flatten();
            let from_zwc = zwc_hit.is_some();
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
                && (from_zwc
                    || entries
                        .iter()
                        .all(|e| e.matches_guard(syntax_opts, init_alias_fp, init_dis_fp)))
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
                .store_recorded(&key, stamp, &recorded, &state.core.interner);
        }
        self.exec_chunks(state, world, vm, builtins, recorded, false)
    }
}
