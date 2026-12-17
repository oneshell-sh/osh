//! `SessionHost` evaluation driver implementing [`EvalHost`] with file-backed `bc-v1` / `.zwc` caching.

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{
    AliasMode, DialectId, ExitStatus, NulFreeBytes, SmallBytes, SourceId, SyntaxOptions,
};
use osh_frontend::{DialectFrontend, SourceCursor, SyntaxView};
use osh_hir::HirUnit;
use osh_parse_zsh::ZshFrontend;
use osh_state::ShellState;
use osh_sys::{FileMeta, OpenFlags, OsWorld};
use osh_vm::vm::SharedChunkCache;
use osh_vm::{ControlFlow, EvalHost, FileStamp, ShellVm, VmError, compile_hir, fast_hash64};

use crate::alias_snapshot::AliasSnapshot;
use crate::bc_cache::{
    BytecodeDiskCache, CacheMode, FileCacheCtx, RecordedChunk, compute_eval_cache_key,
    compute_file_cache_key, disabled_reswords_fp, encode_recorded_bundle, try_load_zwc,
};

/// Maximum number of warm nested [`ShellVm`] instances cached in [`SessionHost`].
const MAX_POOLED_VMS: usize = 8;

/// Host driver implementing [`EvalHost`] for recursive `eval`, `source`, `autoload`, and `zcompile`.
#[derive(Default, Debug)]
pub(crate) struct SessionHost {
    pub(crate) frontend: ZshFrontend,
    pub(crate) aliases: AliasSnapshot,
    pub(crate) bc_cache: BytecodeDiskCache,
    pub(crate) next_source_id: u32,
    pub(crate) jit_enabled: bool,
    pub(crate) shared_chunk_cache: SharedChunkCache,
    pub(crate) vm_pool: Vec<ShellVm>,
}

impl SessionHost {
    pub(crate) fn new() -> Self {
        Self {
            frontend: ZshFrontend::new(),
            aliases: AliasSnapshot::default(),
            bc_cache: BytecodeDiskCache::new(false),
            next_source_id: 0,
            jit_enabled: true,
            shared_chunk_cache: SharedChunkCache::new(),
            vm_pool: Vec::new(),
        }
    }

    fn alloc_source_id(&mut self) -> SourceId {
        let id = SourceId(self.next_source_id);
        self.next_source_id = self.next_source_id.wrapping_add(1);
        id
    }

    fn take_vm(&mut self) -> ShellVm {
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
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        let source_id = self.alloc_source_id();
        let mut cursor = SourceCursor::new(source_id, source);
        let mut last_status = state.last_status;

        let mut cache_miss: Option<(String, FileStamp)> = None;
        if let Some(fctx) = file_ctx
            && fctx.meta.is_file
        {
            let zwc_hit = try_load_zwc(
                world,
                fctx.path,
                fctx.meta,
                source,
                source_id,
                Arc::make_mut(&mut state.interner),
            );
            let cached_chunks = if zwc_hit.is_some() {
                zwc_hit
            } else if self.bc_cache.is_eligible(source.len()) {
                let mut init_opts = state.syntax;
                if force_comments {
                    init_opts.interactive_comments = true;
                }
                let init_alias_fp = self.current_alias_content_fp(state);
                let init_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
                let key = compute_file_cache_key(
                    CacheMode::FileIncremental,
                    fctx.path,
                    init_opts,
                    init_alias_fp,
                    init_dis_fp,
                    force_comments,
                );
                let stamp = FileStamp::from_meta_and_bytes(fctx.meta, source);
                let hit = self.bc_cache.load(
                    &key,
                    stamp,
                    source,
                    source_id,
                    Arc::make_mut(&mut state.interner),
                );
                if hit.is_none() {
                    cache_miss = Some((key, stamp));
                }
                hit
            } else {
                None
            };

            if let Some(cached_chunks) = cached_chunks {
                let mut fallback_pos: Option<usize> = None;
                let mut last_end_and_comments: Option<(u32, bool)> = None;
                for cc in cached_chunks {
                    let mut cur_opts = state.syntax;
                    if force_comments {
                        cur_opts.interactive_comments = true;
                    }
                    let cur_alias_fp = self.current_alias_content_fp(state);
                    let cur_dis_fp = disabled_reswords_fp(&state.disabled_reswords);
                    if cur_opts == cc.syntax_opts
                        && cur_alias_fp == cc.alias_fingerprint
                        && cur_dis_fp == cc.disabled_reswords_fp
                    {
                        last_end_and_comments =
                            Some((cc.end_byte, cc.syntax_opts.interactive_comments));
                        last_status = vm.exec_chunk(state, world, builtins, self, cc.chunk)?;
                        state.last_status = last_status;
                    } else {
                        fallback_pos = Some(cc.start_byte as usize);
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
    fn parse_compile_batch(
        &mut self,
        state: &mut ShellState,
        source_id: SourceId,
        source: &[u8],
        syntax_opts: SyntaxOptions,
        alias_fp: u64,
        dis_fp: u64,
        allow_aliases: bool,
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
    pub(crate) fn eval_batch<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        vm: &mut ShellVm,
        builtins: &mut BuiltinRegistry,
        source: &[u8],
        force_comments: bool,
    ) -> Result<ExitStatus, VmError> {
        vm.set_shared_chunk_cache(&self.shared_chunk_cache);
        let source_id = self.alloc_source_id();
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
            if let Some(chunks) = self.bc_cache.load(
                &key,
                stamp,
                source,
                source_id,
                Arc::make_mut(&mut state.interner),
            ) && chunks.iter().all(|c| {
                c.syntax_opts == syntax_opts
                    && c.alias_fingerprint == init_alias_fp
                    && c.disabled_reswords_fp == init_dis_fp
            }) {
                let mut last_status = state.last_status;
                for cc in chunks {
                    last_status = vm.exec_chunk(state, world, builtins, self, cc.chunk)?;
                    state.last_status = last_status;
                }
                return Ok(last_status);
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
        )?;

        if let Some((eval_fp, key, stamp, _, _)) = cache_miss
            && self.bc_cache.check_or_record_eval_seen(eval_fp)
        {
            self.bc_cache
                .store_recorded(&key, stamp, &recorded, &state.interner);
        }

        let mut last_status = state.last_status;
        for rec in recorded {
            last_status = vm.exec_chunk(state, world, builtins, self, rec.chunk)?;
            state.last_status = last_status;
        }
        Ok(last_status)
    }

    /// Batch-evaluates a file-backed `$fpath` autoload file with `bc-v1` / `.zwc` caching.
    #[allow(
        clippy::too_many_arguments,
        reason = "autoload cache path carries file identity and wrapper mode"
    )]
    fn eval_autoload_file<W: OsWorld>(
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
            let zwc_hit = if !wrapped {
                try_load_zwc(
                    world,
                    path,
                    meta,
                    source,
                    source_id,
                    Arc::make_mut(&mut state.interner),
                )
            } else {
                None
            };
            let cached = if zwc_hit.is_some() {
                zwc_hit
            } else if self.bc_cache.is_eligible(source.len()) {
                let key = compute_file_cache_key(
                    mode,
                    path,
                    syntax_opts,
                    init_alias_fp,
                    init_dis_fp,
                    false,
                );
                let stamp = FileStamp::from_meta_and_bytes(meta, source);
                let hit = self.bc_cache.load(
                    &key,
                    stamp,
                    source,
                    source_id,
                    Arc::make_mut(&mut state.interner),
                );
                if hit.is_none() {
                    cache_miss = Some((key, stamp));
                }
                hit
            } else {
                None
            };

            if let Some(chunks) = cached
                && chunks.iter().all(|c| {
                    c.syntax_opts == syntax_opts
                        && c.alias_fingerprint == init_alias_fp
                        && c.disabled_reswords_fp == init_dis_fp
                })
            {
                let mut last_status = state.last_status;
                for cc in chunks {
                    last_status = vm.exec_chunk(state, world, builtins, self, cc.chunk)?;
                    state.last_status = last_status;
                }
                return Ok(last_status);
            }
        }

        let recorded = self.parse_compile_batch(
            state,
            source_id,
            source,
            syntax_opts,
            init_alias_fp,
            init_dis_fp,
            true,
        )?;
        if let Some((key, stamp)) = cache_miss {
            self.bc_cache
                .store_recorded(&key, stamp, &recorded, &state.interner);
        }
        let mut last_status = state.last_status;
        for rec in recorded {
            last_status = vm.exec_chunk(state, world, builtins, self, rec.chunk)?;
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
        let (bytes, meta) = read_file_with_meta_via_world(world, path.as_bytes())?;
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
        let fctx = meta.map(|m| FileCacheCtx {
            path: path.as_bytes(),
            meta: m,
        });
        let res = self.eval_incremental(
            state,
            world,
            &mut nested_vm,
            &mut builtins,
            &bytes,
            true,
            fctx,
        );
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

    fn eval_autoload_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        dialect: DialectId,
        path: &SmallBytes,
        meta: FileMeta,
        source: &[u8],
        wrapped: bool,
    ) -> Result<ExitStatus, VmError> {
        let prev_dialect = state.policy.dialect;
        if prev_dialect != dialect {
            state.policy_mut().dialect = dialect;
        }
        let mut nested_vm = self.take_vm();
        let mut builtins = BuiltinRegistry::new();
        let res = self.eval_autoload_file(
            state,
            world,
            &mut nested_vm,
            &mut builtins,
            path.as_bytes(),
            meta,
            source,
            wrapped,
        );
        self.return_vm(nested_vm);
        if state.policy.dialect != prev_dialect {
            state.policy_mut().dialect = prev_dialect;
        }
        res
    }

    fn compile_zwc_file(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        src_path: &SmallBytes,
        zwc_path: &SmallBytes,
        unaliased: bool,
    ) -> Result<ExitStatus, VmError> {
        let (bytes, meta_opt) = read_file_with_meta_via_world(world, src_path.as_bytes())?;
        let meta = meta_opt.unwrap_or(FileMeta {
            size: bytes.len() as u64,
            is_file: true,
            ..FileMeta::default()
        });
        let source_id = self.alloc_source_id();
        let mut syntax_opts = state.syntax;
        syntax_opts.interactive_comments = true;
        if unaliased {
            syntax_opts.alias_mode = AliasMode::Disabled;
        }
        let alias_fp = if unaliased {
            0
        } else {
            self.current_alias_content_fp(state)
        };
        let dis_fp = disabled_reswords_fp(&state.disabled_reswords);
        let recorded = self.parse_compile_batch(
            state,
            source_id,
            &bytes,
            syntax_opts,
            alias_fp,
            dis_fp,
            !unaliased,
        )?;
        let stamp = FileStamp::from_meta_and_bytes(meta, &bytes);
        let encoded = encode_recorded_bundle(stamp, &recorded, &state.interner);
        write_file_via_world(world, zwc_path.as_bytes(), &encoded)?;
        Ok(ExitStatus::SUCCESS)
    }
}

pub(crate) fn read_file_with_meta_via_world<W: OsWorld>(
    world: &mut W,
    path: &[u8],
) -> Result<(Vec<u8>, Option<FileMeta>), VmError> {
    let nfb = NulFreeBytes::new(path)
        .map_err(|_| VmError::Runtime("path contains interior NUL".to_owned()))?;
    let meta = world.stat(&nfb).ok();
    let fd = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0)?;
    let init_cap = meta
        .filter(|m| m.is_file)
        .map_or(0, |m| (m.size as usize).min(4 * 1024 * 1024));
    let mut out = Vec::with_capacity(init_cap);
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
    Ok((out, meta))
}

fn write_file_via_world<W: OsWorld>(
    world: &mut W,
    path: &[u8],
    data: &[u8],
) -> Result<(), VmError> {
    let nfb = NulFreeBytes::new(path)
        .map_err(|_| VmError::Runtime("path contains interior NUL".to_owned()))?;
    let fd = world.open_fd(&nfb, OpenFlags::WRITE_TRUNC, 0o644)?;
    let mut slice = data;
    while !slice.is_empty() {
        match world.write_fd(fd, slice) {
            Ok(0) => {
                let _ = world.close_fd(fd);
                return Err(VmError::Runtime("short write".to_owned()));
            }
            Ok(n) => slice = &slice[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => {
                let _ = world.close_fd(fd);
                return Err(VmError::Sys(e));
            }
        }
    }
    let _ = world.close_fd(fd);
    Ok(())
}
