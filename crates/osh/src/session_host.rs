//! `SessionHost` evaluation driver implementing [`EvalHost`] with file-backed `bc-v1` / `.zwc` caching.

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SourceId, SyntaxOptions};
use osh_frontend::{DialectFrontend, SourceCursor, SyntaxView};
use osh_state::ShellState;
use osh_sys::{FileMeta, OsWorld};
use osh_vm::bytecode::codec::{CachedEntry, exec_cached_entry};
use osh_vm::bytecode::{BytecodeChunk, Op};
use osh_vm::vm::SharedChunkCache;
use osh_vm::{ControlFlow, FileStamp, ShellVm, VmError, compile_hir, fast_hash64};

use crate::alias_snapshot::AliasSnapshot;
pub(crate) use crate::bc_cache::read_file_with_meta_via_world;
use crate::bc_cache::{
    BytecodeDiskCache, CacheMode, FileCacheCtx, RecordedChunk, compute_eval_cache_key,
    compute_file_cache_key, disabled_reswords_fp, format_file_syntax_error, load_zwc_or_warn,
    write_stderr_all,
};
use crate::dialect_dispatch::AnyFrontend;
use crate::histfile::HistFileTracker;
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
    pub(crate) next_source_id: u32,
    pub(crate) jit_enabled: bool,
    pub(crate) shared_chunk_cache: SharedChunkCache,
    pub(crate) vm_pool: Vec<ShellVm>,
    pub(crate) hist_tracker: HistFileTracker,
    pub(crate) interactive_hist_enabled: bool,
}

impl SessionHost {
    pub(crate) fn for_dialect(dialect: DialectId) -> Self {
        Self {
            frontend: AnyFrontend::for_dialect(dialect),
            aliases: AliasSnapshot::default(),
            bc_cache: BytecodeDiskCache::new(false),
            next_source_id: 0,
            jit_enabled: true,
            shared_chunk_cache: SharedChunkCache::new(),
            vm_pool: Vec::new(),
            hist_tracker: HistFileTracker::default(),
            interactive_hist_enabled: false,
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
            v.set_arith_parser(osh_parse_zsh::parse_arith_str);
            v.set_shared_chunk_cache(&self.shared_chunk_cache);
            v
        });
        vm.set_jit_enabled(self.jit_enabled);
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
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
        let miss = hit.is_none().then_some((key, stamp));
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

        let mut cache_miss: Option<(String, FileStamp)> = None;
        if let Some(fctx) = file_ctx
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
                        last_status = exec_cached_entry(vm, state, world, builtins, self, entry)?;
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

        let mut recorded: Vec<RecordedChunk> = Vec::new();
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

            let unit = match parsed {
                Ok(Some(u)) => u,
                Ok(None) => break,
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
            let chunk = compile_hir(Arc::new(unit))?;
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

            last_status = vm.exec_chunk(state, world, builtins, self, chunk)?;
            state.last_status = last_status;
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
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        let source_id = self.alloc_source_id();
        let track_eval_lineno =
            origin == ParseOrigin::Eval && state.hot_opt(osh_state::HotOptions::EVAL_LINENO);
        let mut syntax_opts = state.syntax;
        if force_comments {
            syntax_opts.interactive_comments = true;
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
        let syntax_opts = state.syntax;
        let init_alias_fp = self.current_alias_content_fp(state);
        let init_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
        let mode = if wrapped {
            CacheMode::AutoloadWrapped
        } else {
            CacheMode::AutoloadRaw
        };

        let mut cache_miss: Option<(String, FileStamp)> = None;
        if meta.is_file {
            let zwc_diag_prefix = (!wrapped).then(|| state.zsh_diag_prefix(None));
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

fn chunk_is_noop(chunk: &BytecodeChunk) -> bool {
    chunk
        .ops
        .iter()
        .all(|o| matches!(o, Op::Nop | Op::ReturnFrame))
}

fn exec_batch_items<T>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    items: Vec<T>,
    is_noop: impl Fn(&T) -> bool,
    mut run_one: impl FnMut(&mut ShellVm, &mut ShellState, T) -> Result<ExitStatus, VmError>,
) -> Result<ExitStatus, VmError> {
    let allow_tail = vm.tail_exit_eligible;
    let last_exec = allow_tail
        .then(|| items.iter().rposition(|it| !is_noop(it)))
        .flatten();
    let mut res = Ok(state.last_status);
    for (idx, item) in items.into_iter().enumerate() {
        vm.tail_exit_eligible = allow_tail && last_exec == Some(idx);
        res = run_one(vm, state, item);
        match res {
            Ok(st) => state.last_status = st,
            Err(_) => break,
        }
    }
    vm.tail_exit_eligible = allow_tail;
    res
}

fn cached_entry_start_line(source: &[u8], entry: &CachedEntry) -> Option<u32> {
    if let CachedEntry::Chunk(c) = entry
        && let Some(&ln) = c.chunk.pc_lines.first()
        && ln > 0
    {
        return Some(ln);
    }
    let pos = (entry.start_byte() as usize).min(source.len());
    let ws = source[pos..]
        .iter()
        .take_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    Some(1 + source[..pos + ws].iter().filter(|&&b| b == b'\n').count() as u32)
}

/// Formats a parse diagnostic for user-facing stderr output.
fn format_parse_diag(
    state: &ShellState,
    source: &[u8],
    diag: &osh_frontend::Diagnostic,
    origin: ParseOrigin,
) -> String {
    let raw = format_diag_for_dialect(state.policy.dialect, diag);
    if state.policy.dialect != DialectId::Zsh || source.starts_with(b"__osh_e_") {
        return raw;
    }
    let use_end = origin != ParseOrigin::Eval
        && (diag.span.end as usize) == source.len()
        && matches!(
            raw.as_str(),
            "unmatched '" | "unmatched \"" | "parse error near `$('"
        );
    let offset = (if use_end {
        diag.span.end
    } else {
        diag.span.start
    }) as usize;
    let line = 1 + source[..offset.min(source.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count();

    let in_eval = origin == ParseOrigin::Eval
        && state.hot_opt(osh_state::HotOptions::EVAL_LINENO)
        && (state
            .eval_context
            .last()
            .is_some_and(|t| t.as_bytes() == b"eval")
            || state.script_name.as_ref().map(|s| s.as_bytes()) == Some(b"(eval)"));
    if in_eval {
        return prefix_diag_lines(&raw, &format!("(eval):{line}: "));
    }
    let prog = diag_prog_name(state);
    match origin {
        ParseOrigin::CommandString => prefix_diag_lines(&raw, &format!("{prog}:{line}: ")),
        ParseOrigin::Stdin => prefix_diag_lines(&raw, &format!("{prog}: ")),
        ParseOrigin::Eval => raw,
    }
}

fn diag_prog_name(state: &ShellState) -> String {
    let raw = state.arg0.as_bytes();
    let base = raw.rsplit(|&b| b == b'/').next().unwrap_or(raw);
    let clean = base.strip_prefix(b"-").unwrap_or(base);
    if clean.is_empty() {
        "osh".to_owned()
    } else {
        String::from_utf8_lossy(clean).into_owned()
    }
}

fn prefix_diag_lines(raw: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(raw.len() + prefix.len());
    for (idx, part) in raw.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let clean = part.strip_prefix("osh: ").unwrap_or(part);
        out.push_str(prefix);
        out.push_str(clean);
    }
    out
}

fn format_diag_for_dialect(dialect: DialectId, diag: &osh_frontend::Diagnostic) -> String {
    if dialect != DialectId::Zsh {
        return diag.to_string();
    }
    match diag.message.as_str() {
        "unterminated single-quoted string" => "unmatched '".to_owned(),
        "unterminated double-quoted string" => "unmatched \"".to_owned(),
        other => other.to_owned(),
    }
}
