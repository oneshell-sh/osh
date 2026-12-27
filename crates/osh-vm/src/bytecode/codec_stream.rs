//! Streaming verification and execution for fresh `OSHB` v10 `.zwc` bundles.
//!
//! Avoids allocating an intermediate `Vec<CachedEntry>`, `CachedLazyFuncGroup`, `SmallVec`,
//! and per-function `Arc<LazyHirArchive>` on single-item, single-name top-level function
//! definitions by pre-validating index/bounds invariants zero-alloc and moving each
//! [`LazyHirArchive`] directly into `FuncBody::LazyInline`.

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, SmallBytes, SourceId, Span, Symbol};
use osh_hir::{
    HirVerifyScratch, LazyArchiveContext, LazyHirArchive, StmtId, unpack_syntax_options,
};
use osh_state::{ScopeKind, ShellState, StickyEmulation};
use osh_sys::{FileMeta, OsWorld};
use rkyv::rancor::Error as RkyvError;
use smallvec::SmallVec;

use crate::bytecode::codec::lazy::ArchivedWireLazyFuncItem;
use crate::bytecode::codec::types::{DeferredSourceReader, LazyGroupSource, resolve_chunk_source};
use crate::bytecode::codec::{
    ArchivedWireBundle, ArchivedWireEntryRef, BytecodeCodecError, FileStamp, HEADER_LEN, WireChunk,
    intern_bundle_symbols, materialize_wire_chunk_with_source, parse_and_verify_header,
    validate_body_blob_bounds,
};
use crate::bytecode::compile_hir;
use crate::error::VmError;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::{ShellVm, has_debug_trap};

/// Verified `OSHB` header metadata returned by [`verify_zwc_header_for_meta`].
#[derive(Copy, Clone, Debug)]
pub struct VerifiedZwcHeader {
    pub stamp: FileStamp,
    wire_end: usize,
}

/// Failure modes returned by [`exec_verified_zwc_bundle`].
#[derive(Debug)]
pub enum ZwcStreamError {
    /// Structural or archive validation failed before any chunk executed or function was
    /// registered; callers emit `invalid description` and may safely fall back to source.
    CorruptedBeforeExec(BytecodeCodecError),
    /// Structural or archive validation failed after execution or function registration began;
    /// callers emit `invalid description` and must NOT replay the source from the start.
    CorruptedAfterExec(BytecodeCodecError),
    /// Runtime execution or control-flow error propagated from the VM.
    Vm(VmError),
}

#[inline]
const fn corrupt_error(executed_any: bool, err: BytecodeCodecError) -> ZwcStreamError {
    if executed_any {
        ZwcStreamError::CorruptedAfterExec(err)
    } else {
        ZwcStreamError::CorruptedBeforeExec(err)
    }
}

/// Verifies `OSHB` header, schema hash, and `wire_checksum` before checking file metadata.
///
/// # Errors
///
/// Returns [`BytecodeCodecError::StampMismatch`] only after header and checksum validation pass,
/// or another [`BytecodeCodecError`] variant on truncation or corruption.
pub fn verify_zwc_header_for_meta(
    buf: &Arc<dyn osh_hir::AlignedBytes>,
    expected_meta: FileMeta,
) -> Result<VerifiedZwcHeader, BytecodeCodecError> {
    let hdr = parse_and_verify_header(buf.as_bytes(), None)?;
    let s = hdr.stamp;
    if s.dev != expected_meta.dev
        || s.ino != expected_meta.ino
        || s.size != expected_meta.size
        || s.mtime_sec != expected_meta.mtime_sec
        || s.mtime_nsec != expected_meta.mtime_nsec
    {
        return Err(BytecodeCodecError::StampMismatch);
    }
    Ok(VerifiedZwcHeader {
        stamp: hdr.stamp,
        wire_end: hdr.wire_end,
    })
}

struct LazyRegCtx {
    no_exec_or_debug: bool,
    preserve_root_lineno: bool,
    in_fn: bool,
    src_file_base: Option<SmallBytes>,
    sticky: Option<Box<StickyEmulation>>,
    current_dialect: DialectId,
}

impl LazyRegCtx {
    fn from_state(state: &ShellState) -> Self {
        let mut ctx = Self {
            no_exec_or_debug: false,
            preserve_root_lineno: false,
            in_fn: false,
            src_file_base: None,
            sticky: None,
            current_dialect: state.core.options.dialect,
        };
        ctx.refresh(state);
        ctx
    }

    fn refresh(&mut self, state: &ShellState) {
        let core = &state.core;
        let in_eval_no_lineno = core
            .eval_context
            .last()
            .is_some_and(|tok| tok.as_bytes() == b"eval")
            && !core.options.get(osh_core::OptId::EvalLineno);
        self.no_exec_or_debug = core.options.no_exec() || has_debug_trap(state);
        self.preserve_root_lineno = in_eval_no_lineno
            || core
                .interner
                .lookup(b"ZSH_DEBUG_CMD")
                .is_some_and(|sym| core.scopes.get(sym).is_some_and(|s| s.value.is_some()));
        self.in_fn = state.in_function();
        self.src_file_base = core.current_source_file.clone();
        self.sticky = core.active_sticky.clone();
        self.current_dialect = core.options.dialect;
    }
}

fn validate_stream_plan(
    bytes: &[u8],
    archived: &ArchivedWireBundle,
    body_blob_start: usize,
    body_blob_len: usize,
    src_size: u64,
) -> Result<(), BytecodeCodecError> {
    if !archived.lazy_funcs.is_empty() && !(bytes.as_ptr() as usize).is_multiple_of(16) {
        return Err(BytecodeCodecError::InvalidArchive);
    }
    for entry_ref in archived.order.iter() {
        match entry_ref {
            ArchivedWireEntryRef::Chunk(idx) => {
                let c = archived
                    .chunks
                    .get(idx.to_native() as usize)
                    .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
                let _ = unpack_syntax_options(c.syntax_opts)?;
                if c.has_source {
                    let start_byte = c.start_byte.to_native();
                    let end_byte = c.end_byte.to_native();
                    if start_byte > end_byte || u64::from(end_byte) > src_size {
                        return Err(osh_hir::CodecError::InvalidSourceRange.into());
                    }
                }
            }
            ArchivedWireEntryRef::LazyFunc(idx) => {
                let g = archived
                    .lazy_funcs
                    .get(idx.to_native() as usize)
                    .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
                let _ = unpack_syntax_options(g.syntax_opts)?;
                let start_byte = g.start_byte.to_native();
                let end_byte = g.end_byte.to_native();
                let body_offset = g.body_offset.to_native() as usize;
                let body_len = g.body_len.to_native() as usize;
                let abs_start = body_blob_start
                    .checked_add(body_offset)
                    .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
                if !body_offset.is_multiple_of(16)
                    || body_len == 0
                    || body_offset
                        .checked_add(body_len)
                        .is_none_or(|end| end > body_blob_len)
                    || abs_start
                        .checked_add(body_len)
                        .is_none_or(|end| end > bytes.len())
                {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
                if g.body_has_source && (start_byte > end_byte || u64::from(end_byte) > src_size) {
                    return Err(osh_hir::CodecError::InvalidSourceRange.into());
                }
                if g.items.is_empty() {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
                for item in g.items.iter() {
                    if item.names.is_empty() {
                        return Err(BytecodeCodecError::InvalidChunkIndex);
                    }
                    let _: Option<DialectId> =
                        rkyv::deserialize::<Option<DialectId>, RkyvError>(&item.sticky_emulation)
                            .map_err(|_| BytecodeCodecError::InvalidArchive)?;
                }
            }
        }
    }
    Ok(())
}

fn get_or_create_lazy_ctx(
    shared_ctx: &mut Option<Arc<LazyArchiveContext>>,
    buf: &Arc<dyn osh_hir::AlignedBytes>,
    source_id: SourceId,
    dialect: DialectId,
    path_sb: &SmallBytes,
    src_size: u64,
) -> Arc<LazyArchiveContext> {
    match shared_ctx {
        Some(existing) if existing.expected_dialect == dialect => Arc::clone(existing),
        _ => {
            let created = Arc::new(LazyArchiveContext {
                buf: Arc::clone(buf),
                sym_map: Arc::from([]),
                source_id,
                expected_dialect: dialect,
                deferred_source: Some((path_sb.clone(), src_size)),
            });
            if shared_ctx.is_none() {
                *shared_ctx = Some(Arc::clone(&created));
            }
            created
        }
    }
}

fn resume_after_discard(
    state: &ShellState,
    result: Result<ExitStatus, VmError>,
) -> Result<ExitStatus, VmError> {
    match result {
        Err(VmError::Aborted(status)) if state.core.options.dialect.caps().posix_bash_compat => {
            if state.core.subshell_depth > 0 {
                Err(VmError::Exit(status))
            } else {
                Ok(status)
            }
        }
        other => other,
    }
}

fn trace_flags_for(
    state: &ShellState,
    reg: &LazyRegCtx,
    sym: Symbol,
    item_traced: bool,
) -> (bool, bool) {
    if item_traced {
        (true, true)
    } else if reg.in_fn
        && let Some(prev) = state.core.functions.get(sym)
        && prev.traced
        && state
            .core
            .scopes
            .frames
            .iter()
            .any(|f| matches!(f.kind, ScopeKind::Function { name: active, .. } if active == sym))
    {
        (prev.traced, prev.trace_local)
    } else {
        (false, false)
    }
}

struct LazyItemMeta {
    dialect: DialectId,
    src_file: Option<SmallBytes>,
    src_line: u32,
    defined_at: Span,
    func_line_base: Option<u32>,
}

fn item_meta(
    state: &mut ShellState,
    reg: &LazyRegCtx,
    item: &ArchivedWireLazyFuncItem,
    source_id: SourceId,
) -> Result<LazyItemMeta, BytecodeCodecError> {
    let source_line = item.source_line.to_native();
    if !reg.preserve_root_lineno && source_line != u32::MAX {
        state.core.current_lineno = source_line;
    }
    let sticky_emulation: Option<DialectId> =
        rkyv::deserialize::<Option<DialectId>, RkyvError>(&item.sticky_emulation)
            .map_err(|_| BytecodeCodecError::InvalidArchive)?;
    let dialect = sticky_emulation.unwrap_or(reg.current_dialect);
    let (src_file, src_line) = if reg.src_file_base.is_some() || state.core.current_lineno > 0 {
        (reg.src_file_base.clone(), state.core.current_lineno)
    } else {
        (None, 0)
    };
    let defined_at = Span::new(
        source_id,
        item.defined_at.start.to_native(),
        item.defined_at.end.to_native(),
    );
    let func_line_base = item.func_line_base.as_ref().map(|v| v.to_native());
    Ok(LazyItemMeta {
        dialect,
        src_file,
        src_line,
        defined_at,
        func_line_base,
    })
}

/// Validates and executes a header-verified `OSHB` `.zwc` bundle directly without allocating
/// an intermediate entry list or per-function `Arc<LazyHirArchive>` on single-owner definitions.
///
/// # Errors
///
/// Returns [`ZwcStreamError::CorruptedBeforeExec`] if structural/archive validation fails before
/// any chunk runs or function is registered, [`ZwcStreamError::CorruptedAfterExec`] if corruption
/// is discovered after execution or registration began, or [`ZwcStreamError::Vm`] on execution
/// errors.
#[allow(
    clippy::too_many_arguments,
    reason = "streaming zwc execution takes VM runtime handles and verified bundle metadata"
)]
pub fn exec_verified_zwc_bundle<W: OsWorld, B: BuiltinDispatcher<W>>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    world: &mut W,
    builtins: &mut B,
    host: &mut dyn EvalHost<W>,
    buf: &Arc<dyn osh_hir::AlignedBytes>,
    header: VerifiedZwcHeader,
    src_path: &[u8],
    src_size: u64,
    source_id: SourceId,
) -> Result<ExitStatus, ZwcStreamError> {
    let bytes = buf.as_bytes();
    if header.wire_end < HEADER_LEN || header.wire_end > bytes.len() {
        return Err(ZwcStreamError::CorruptedBeforeExec(
            BytecodeCodecError::Truncated,
        ));
    }
    let payload = &bytes[HEADER_LEN..header.wire_end];
    let archived = rkyv::access::<ArchivedWireBundle, RkyvError>(payload)
        .map_err(|_| ZwcStreamError::CorruptedBeforeExec(BytecodeCodecError::InvalidArchive))?;
    let (body_blob_start, body_blob_len) =
        validate_body_blob_bounds(bytes, header.wire_end, archived)
            .map_err(ZwcStreamError::CorruptedBeforeExec)?;
    validate_stream_plan(bytes, archived, body_blob_start, body_blob_len, src_size)
        .map_err(ZwcStreamError::CorruptedBeforeExec)?;

    let local_syms = intern_bundle_symbols(archived, Arc::make_mut(&mut state.core.interner));
    if !archived.lazy_funcs.is_empty() {
        state.functions_mut().reserve(archived.lazy_funcs.len());
    }
    let path_sb = SmallBytes::from_slice(src_path);
    let group_source = LazyGroupSource::DeferredFile {
        path: &path_sb,
        size: src_size,
    };
    let mut reader = Some(DeferredSourceReader::new(src_path, src_size));
    let mut shared_lazy_ctx: Option<Arc<LazyArchiveContext>> = None;
    let mut verify_scratch = HirVerifyScratch::default();
    let mut reg = LazyRegCtx::from_state(state);
    let mut last_status = state.core.last_status;
    let mut executed_any = false;

    for entry_ref in archived.order.iter() {
        match entry_ref {
            ArchivedWireEntryRef::Chunk(idx) => {
                let archived_chunk =
                    archived
                        .chunks
                        .get(idx.to_native() as usize)
                        .ok_or_else(|| {
                            corrupt_error(executed_any, BytecodeCodecError::InvalidChunkIndex)
                        })?;
                let wire: WireChunk = rkyv::deserialize::<WireChunk, RkyvError>(archived_chunk)
                    .map_err(|_| corrupt_error(executed_any, BytecodeCodecError::InvalidArchive))?;
                let chunk_src = resolve_chunk_source(
                    &group_source,
                    &mut reader,
                    &wire.unit,
                    wire.has_source,
                    wire.start_byte,
                    wire.end_byte,
                )
                .map_err(|e| corrupt_error(executed_any, e.into()))?;
                let cc = materialize_wire_chunk_with_source(
                    wire,
                    &local_syms,
                    source_id,
                    chunk_src,
                    &mut verify_scratch,
                )
                .map_err(|e| corrupt_error(executed_any, e))?;
                executed_any = true;
                let result = vm.exec_chunk(state, world, builtins, host, cc.chunk);
                last_status = resume_after_discard(state, result).map_err(ZwcStreamError::Vm)?;
                state.core.last_status = last_status;
                reg.refresh(state);
            }
            ArchivedWireEntryRef::LazyFunc(idx) => {
                let g = archived
                    .lazy_funcs
                    .get(idx.to_native() as usize)
                    .ok_or_else(|| {
                        corrupt_error(executed_any, BytecodeCodecError::InvalidChunkIndex)
                    })?;
                let syntax_opts = unpack_syntax_options(g.syntax_opts)
                    .map_err(|e| corrupt_error(executed_any, e.into()))?;
                let abs_offset = body_blob_start
                    .checked_add(g.body_offset.to_native() as usize)
                    .ok_or_else(|| {
                        corrupt_error(executed_any, BytecodeCodecError::InvalidChunkIndex)
                    })?;
                let body_len = g.body_len.to_native() as usize;
                let ctx_range = g
                    .body_has_source
                    .then_some((g.start_byte.to_native(), g.end_byte.to_native()));
                let ctx = get_or_create_lazy_ctx(
                    &mut shared_lazy_ctx,
                    buf,
                    source_id,
                    syntax_opts.dialect,
                    &path_sb,
                    src_size,
                );
                let body_checksum = g.body_checksum.to_native();

                if !reg.no_exec_or_debug && g.items.len() == 1 && g.items[0].names.len() == 1 {
                    let item = &g.items[0];
                    let body_root = StmtId(item.body_root.0.to_native());
                    let lazy = LazyHirArchive::new_shared(
                        ctx,
                        abs_offset,
                        body_len,
                        [body_root],
                        ctx_range,
                    )
                    .map_err(|e| corrupt_error(executed_any, e.into()))?
                    .with_self_contained_symbols()
                    .with_body_checksum(body_checksum);
                    let meta = item_meta(state, &reg, item, source_id)
                        .map_err(|e| corrupt_error(executed_any, e))?;
                    let sym =
                        Arc::make_mut(&mut state.core.interner).intern(item.names[0].as_slice());
                    let (traced, trace_local) = trace_flags_for(state, &reg, sym, item.traced);
                    let sticky = reg.sticky.clone();
                    executed_any = true;
                    state.functions_mut().define_lazy_inline(
                        sym,
                        meta.dialect,
                        lazy,
                        body_root,
                        meta.func_line_base,
                        meta.defined_at,
                        meta.src_file,
                        meta.src_line,
                        traced,
                        trace_local,
                        sticky,
                    );
                } else {
                    let mut expected_roots: SmallVec<[StmtId; 1]> =
                        SmallVec::with_capacity(g.items.len());
                    for item in g.items.iter() {
                        expected_roots.push(StmtId(item.body_root.0.to_native()));
                    }
                    let archive = Arc::new(
                        LazyHirArchive::new_shared(
                            ctx,
                            abs_offset,
                            body_len,
                            expected_roots,
                            ctx_range,
                        )
                        .map_err(|e| corrupt_error(executed_any, e.into()))?
                        .with_self_contained_symbols()
                        .with_body_checksum(body_checksum),
                    );
                    if reg.no_exec_or_debug {
                        let unit = archive
                            .try_get_with_interner(Arc::make_mut(&mut state.core.interner))
                            .map_err(|e| {
                                ZwcStreamError::Vm(VmError::Runtime(format!(
                                    "corrupt lazy function bytecode: {e}"
                                )))
                            })?;
                        let chunk = compile_hir(Arc::clone(unit)).map_err(ZwcStreamError::Vm)?;
                        executed_any = true;
                        let result = vm.exec_chunk(state, world, builtins, host, chunk);
                        last_status =
                            resume_after_discard(state, result).map_err(ZwcStreamError::Vm)?;
                        state.core.last_status = last_status;
                        reg.refresh(state);
                        continue;
                    }
                    for item in g.items.iter() {
                        let body_root = StmtId(item.body_root.0.to_native());
                        let meta = item_meta(state, &reg, item, source_id)
                            .map_err(|e| corrupt_error(executed_any, e))?;
                        for raw_name in item.names.iter() {
                            let sym =
                                Arc::make_mut(&mut state.core.interner).intern(raw_name.as_slice());
                            let (traced, trace_local) =
                                trace_flags_for(state, &reg, sym, item.traced);
                            let sticky = reg.sticky.clone();
                            executed_any = true;
                            state.functions_mut().define_lazy_insert(
                                sym,
                                meta.dialect,
                                Arc::clone(&archive),
                                body_root,
                                meta.func_line_base,
                                meta.defined_at,
                                meta.src_file.clone(),
                                meta.src_line,
                                traced,
                                trace_local,
                                sticky,
                            );
                        }
                    }
                }
                state.core.last_status = ExitStatus::SUCCESS;
                last_status = ExitStatus::SUCCESS;
            }
        }
    }
    Ok(last_status)
}
