//! Lazy top-level function-definition encoding, decoding, execution, and chunk validation
//! for `OSHB` v4 bytecode bundles.

use std::sync::Arc;

use osh_core::{
    DialectId, ExitStatus, Interner, SmallBytes, SourceId, Span, Symbol, SyntaxOptions,
};
use osh_hir::stmt::ArchivedHirUnit;
use osh_hir::{
    CodecError, HirUnit, LazyHirArchive, Stmt, StmtId, SymbolRemapper, encode_hir_unit_aligned,
    finalize_decoded_hir_unit, unpack_syntax_options,
};
use osh_state::{ScopeKind, ShellState};
use osh_sys::OsWorld;
use rkyv::rancor::Error as RkyvError;
use rkyv::util::AlignedVec;
use smallvec::SmallVec;

use crate::bytecode::codec::{BytecodeCodecError, CachedChunk, CachedChunkRef, align16};
use crate::bytecode::{BytecodeChunk, Op, UnwindKind, compile_hir};
use crate::error::VmError;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::{ShellVm, vm_has_debug_trap};

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub(super) struct WireLazyFuncItem {
    pub(super) names: Vec<Vec<u8>>,
    pub(super) body_root: StmtId,
    pub(super) func_line_base: Option<u32>,
    pub(super) source_line: u32,
    pub(super) defined_at: Span,
    pub(super) sticky_emulation: Option<DialectId>,
    pub(super) traced: bool,
}

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub(super) struct WireLazyFuncGroup {
    pub(super) start_byte: u32,
    pub(super) end_byte: u32,
    pub(super) syntax_opts: [u8; 4],
    pub(super) alias_fingerprint: u64,
    pub(super) disabled_reswords_fp: u64,
    pub(super) body_offset: u32,
    pub(super) body_len: u32,
    pub(super) body_has_source: bool,
    pub(super) items: Vec<WireLazyFuncItem>,
}

/// One decoded function registration inside a [`CachedLazyFuncGroup`].
#[derive(Clone, Debug)]
pub struct CachedLazyFuncItem {
    pub names: SmallVec<[Symbol; 1]>,
    pub body_root: StmtId,
    pub func_line_base: Option<u32>,
    pub source_line: u32,
    pub defined_at: Span,
    pub sticky_emulation: Option<DialectId>,
    pub traced: bool,
}

/// Guard-checked top-level pure `FuncDef` chunk whose body [`HirUnit`] stays archived until used.
#[derive(Clone, Debug)]
pub struct CachedLazyFuncGroup {
    pub start_byte: u32,
    pub end_byte: u32,
    pub syntax_opts: SyntaxOptions,
    pub alias_fingerprint: u64,
    pub disabled_reswords_fp: u64,
    pub archive: Arc<LazyHirArchive>,
    pub items: SmallVec<[CachedLazyFuncItem; 1]>,
}

/// One decoded top-level entry in an `OSHB` v4 bundle, preserving exact source execution order.
#[derive(Clone, Debug)]
pub enum CachedEntry {
    Chunk(CachedChunk),
    LazyFunc(CachedLazyFuncGroup),
}

impl CachedEntry {
    /// Start byte offset of this entry in the source file.
    #[inline]
    #[must_use]
    pub const fn start_byte(&self) -> u32 {
        match self {
            Self::Chunk(c) => c.start_byte,
            Self::LazyFunc(g) => g.start_byte,
        }
    }

    /// End byte offset of this entry in the source file.
    #[inline]
    #[must_use]
    pub const fn end_byte(&self) -> u32 {
        match self {
            Self::Chunk(c) => c.end_byte,
            Self::LazyFunc(g) => g.end_byte,
        }
    }

    /// Syntax options captured when this entry was parsed.
    #[inline]
    #[must_use]
    pub const fn syntax_opts(&self) -> SyntaxOptions {
        match self {
            Self::Chunk(c) => c.syntax_opts,
            Self::LazyFunc(g) => g.syntax_opts,
        }
    }

    /// Returns `true` when parse-time syntax options, alias fingerprint, and disabled-resword
    /// fingerprint all match the current execution environment.
    #[inline]
    #[must_use]
    pub fn matches_guard(&self, syntax_opts: SyntaxOptions, alias_fp: u64, dis_fp: u64) -> bool {
        match self {
            Self::Chunk(c) => {
                c.syntax_opts == syntax_opts
                    && c.alias_fingerprint == alias_fp
                    && c.disabled_reswords_fp == dis_fp
            }
            Self::LazyFunc(g) => {
                g.syntax_opts == syntax_opts
                    && g.alias_fingerprint == alias_fp
                    && g.disabled_reswords_fp == dis_fp
            }
        }
    }
}

/// Detects pure top-level `FuncDef` chunks (single `FuncDef` or `Seq` chain of `FuncDef`s with
/// static non-`TRAP*` names) and appends their 16-byte-aligned archived [`HirUnit`] to `body_blob`.
pub(super) fn try_encode_lazy_func_group(
    entry: &CachedChunkRef<'_>,
    syntax_opts_packed: [u8; 4],
    remapper: &mut SymbolRemapper,
    body_blob: &mut Vec<u8>,
) -> Option<WireLazyFuncGroup> {
    let chunk = entry.chunk;
    if chunk.ops.is_empty()
        || !chunk.unwind.is_empty()
        || !chunk.redir_lists.is_empty()
        || chunk.loop_count != 0
    {
        return None;
    }

    let ops = match chunk.ops.split_last() {
        Some((Op::ReturnFrame, body_ops)) if !body_ops.is_empty() => body_ops,
        _ => return None,
    };

    let mut items = Vec::with_capacity(ops.len());
    for (pc, &op) in ops.iter().enumerate() {
        let stmt_id = match op {
            Op::DefFunc(id) => id,
            Op::Safepoint | Op::Nop => continue,
            _ => return None,
        };
        let (Stmt::FuncDef { names, body, attrs }, span) = chunk.unit.stmt(stmt_id)? else {
            return None;
        };
        if names.is_empty() {
            return None;
        }
        let mut lit_names = Vec::with_capacity(names.len());
        for &word_id in names {
            let lit = chunk.unit.word_literal(word_id)?;
            if lit.as_bytes().starts_with(b"TRAP") {
                return None;
            }
            lit_names.push(lit.as_bytes().to_vec());
        }
        let func_line_base = chunk.unit.file_line_at_offset(span.start);
        let source_line = chunk.pc_lines.get(pc).copied().unwrap_or(u32::MAX);
        items.push(WireLazyFuncItem {
            names: lit_names,
            body_root: *body,
            func_line_base,
            source_line,
            defined_at: *span,
            sticky_emulation: attrs.sticky_emulation,
            traced: attrs.traced,
        });
    }
    if items.is_empty() {
        return None;
    }

    let body_offset = u32::try_from(body_blob.len()).ok()?;
    let (encoded_unit, body_has_source) = encode_hir_unit_aligned(&chunk.unit, remapper);
    let body_len = u32::try_from(encoded_unit.len()).ok()?;
    let padded_end = align16(body_blob.len().checked_add(encoded_unit.len())?)?;
    body_blob.extend_from_slice(&encoded_unit);
    body_blob.resize(padded_end, 0);

    Some(WireLazyFuncGroup {
        start_byte: entry.start_byte,
        end_byte: entry.end_byte,
        syntax_opts: syntax_opts_packed,
        alias_fingerprint: entry.alias_fingerprint,
        disabled_reswords_fp: entry.disabled_reswords_fp,
        body_offset,
        body_len,
        body_has_source,
        items,
    })
}

/// Validates and decodes an archived [`WireLazyFuncGroup`] without touching its body [`HirUnit`].
#[allow(
    clippy::too_many_arguments,
    reason = "lazy group decoding validates offsets against bundle backing buffer and shared source"
)]
pub(super) fn decode_lazy_func_group(
    archived: &ArchivedWireLazyFuncGroup,
    buf: &Arc<AlignedVec<16>>,
    body_blob_start: usize,
    body_blob_len: usize,
    local_syms: &Arc<[Symbol]>,
    source_id: SourceId,
    shared_source: &SmallBytes,
    interner: &mut Interner,
) -> Result<CachedLazyFuncGroup, BytecodeCodecError> {
    let syntax_opts = unpack_syntax_options(archived.syntax_opts)?;
    let start_byte = archived.start_byte.to_native();
    let end_byte = archived.end_byte.to_native();
    let body_offset = archived.body_offset.to_native() as usize;
    let body_len = archived.body_len.to_native() as usize;
    if !body_offset.is_multiple_of(16)
        || body_len == 0
        || body_offset
            .checked_add(body_len)
            .is_none_or(|end| end > body_blob_len)
    {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    let abs_offset = body_blob_start
        .checked_add(body_offset)
        .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
    let unit_source = if archived.body_has_source {
        let slice = shared_source
            .try_slice(start_byte as usize..end_byte as usize)
            .ok_or(CodecError::InvalidSourceRange)?;
        Some(slice)
    } else {
        None
    };

    if archived.items.is_empty() {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    let mut items = SmallVec::with_capacity(archived.items.len());
    let mut expected_roots: SmallVec<[StmtId; 1]> = SmallVec::with_capacity(archived.items.len());
    for item in archived.items.iter() {
        if item.names.is_empty() {
            return Err(BytecodeCodecError::InvalidChunkIndex);
        }
        let mut names = SmallVec::with_capacity(item.names.len());
        for raw_name in item.names.iter() {
            names.push(interner.intern(raw_name.as_slice()));
        }
        let sticky_emulation: Option<DialectId> =
            rkyv::deserialize::<Option<DialectId>, RkyvError>(&item.sticky_emulation)
                .map_err(|_| BytecodeCodecError::InvalidArchive)?;
        let defined_at = Span::new(
            source_id,
            item.defined_at.start.to_native(),
            item.defined_at.end.to_native(),
        );
        let body_root = StmtId(item.body_root.0.to_native());
        expected_roots.push(body_root);
        items.push(CachedLazyFuncItem {
            names,
            body_root,
            func_line_base: item.func_line_base.as_ref().map(|v| v.to_native()),
            source_line: item.source_line.to_native(),
            defined_at,
            sticky_emulation,
            traced: item.traced,
        });
    }

    let archive = Arc::new(LazyHirArchive::new(
        Arc::clone(buf),
        abs_offset,
        body_len,
        source_id,
        syntax_opts.dialect,
        expected_roots,
        Arc::clone(local_syms),
        unit_source,
    )?);
    archive
        .validate_archived_header()
        .map_err(|_| BytecodeCodecError::InvalidArchive)?;

    Ok(CachedLazyFuncGroup {
        start_byte,
        end_byte,
        syntax_opts,
        alias_fingerprint: archived.alias_fingerprint.to_native(),
        disabled_reswords_fp: archived.disabled_reswords_fp.to_native(),
        archive,
        items,
    })
}

/// Eagerly materializes an archived [`WireLazyFuncGroup`] into a [`CachedChunk`] (for `.zwc` and
/// legacy slice callers of [`crate::bytecode::codec::decode_bytecode_bundle`]).
pub(super) fn materialize_lazy_func_group(
    archived: &ArchivedWireLazyFuncGroup,
    body_blob: &[u8],
    local_syms: &[Symbol],
    source_id: SourceId,
    shared_source: &SmallBytes,
) -> Result<CachedChunk, BytecodeCodecError> {
    let syntax_opts = unpack_syntax_options(archived.syntax_opts)?;
    let start_byte = archived.start_byte.to_native();
    let end_byte = archived.end_byte.to_native();
    let body_offset = archived.body_offset.to_native() as usize;
    let body_len = archived.body_len.to_native() as usize;
    if !body_offset.is_multiple_of(16)
        || body_len == 0
        || body_offset
            .checked_add(body_len)
            .is_none_or(|end| end > body_blob.len())
    {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    let raw_slice = &body_blob[body_offset..body_offset + body_len];
    let aligned_storage;
    let slice: &[u8] = if (raw_slice.as_ptr() as usize).is_multiple_of(16) {
        raw_slice
    } else {
        let mut aligned = AlignedVec::<16>::with_capacity(raw_slice.len());
        aligned.extend_from_slice(raw_slice);
        aligned_storage = aligned;
        &aligned_storage
    };
    let archived_unit = rkyv::access::<ArchivedHirUnit, RkyvError>(slice)
        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
    let mut unit: HirUnit = rkyv::deserialize::<HirUnit, RkyvError>(archived_unit)
        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
    if unit.dialect != syntax_opts.dialect
        || archived.items.is_empty()
        || archived.items.iter().any(|item| {
            item.names.is_empty() || unit.stmt(StmtId(item.body_root.0.to_native())).is_none()
        })
    {
        return Err(BytecodeCodecError::InvalidArchive);
    }
    finalize_decoded_hir_unit(
        &mut unit,
        local_syms,
        source_id,
        shared_source,
        archived.body_has_source,
        start_byte,
        end_byte,
    )?;
    let chunk = compile_hir(Arc::new(unit)).map_err(|_| BytecodeCodecError::InvalidArchive)?;
    validate_decoded_chunk(&chunk)?;

    Ok(CachedChunk {
        start_byte,
        end_byte,
        syntax_opts,
        alias_fingerprint: archived.alias_fingerprint.to_native(),
        disabled_reswords_fp: archived.disabled_reswords_fp.to_native(),
        chunk,
    })
}

/// Executes a decoded [`CachedEntry`], registering lazy function groups directly in O(1) without
/// deserializing their bodies unless `NO_EXEC` or a `DEBUG` trap is active.
///
/// # Errors
///
/// Propagates any [`VmError`] from chunk execution or fallback compilation.
pub fn exec_cached_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    world: &mut W,
    builtins: &mut B,
    host: &mut dyn EvalHost<W>,
    entry: CachedEntry,
) -> Result<ExitStatus, VmError> {
    match entry {
        CachedEntry::Chunk(cc) => vm.exec_chunk(state, world, builtins, host, cc.chunk),
        CachedEntry::LazyFunc(group) => {
            exec_lazy_func_group(vm, state, world, builtins, host, &group)
        }
    }
}

fn exec_lazy_func_group<W: OsWorld, B: BuiltinDispatcher<W>>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    world: &mut W,
    builtins: &mut B,
    host: &mut dyn EvalHost<W>,
    group: &CachedLazyFuncGroup,
) -> Result<ExitStatus, VmError> {
    if state.no_exec || vm_has_debug_trap(state) {
        let unit = group
            .archive
            .try_get()
            .map_err(|e| VmError::Runtime(format!("corrupt lazy function bytecode: {e}")))?;
        let chunk = compile_hir(Arc::clone(unit))?;
        return vm.exec_chunk(state, world, builtins, host, chunk);
    }

    let in_eval_no_lineno = state
        .eval_context
        .last()
        .is_some_and(|tok| tok.as_bytes() == b"eval")
        && !state.hot_opt(osh_state::HotOptions::EVAL_LINENO);
    let preserve_root_lineno = in_eval_no_lineno
        || state.interner.lookup(b"ZSH_DEBUG_CMD").is_some_and(|sym| {
            state
                .scopes
                .get(sym, state.policy.scope_mode)
                .is_some_and(|slot| slot.value.is_some())
        });
    let in_fn = state.in_function();

    for item in &group.items {
        if !preserve_root_lineno && item.source_line != u32::MAX {
            state.current_lineno = item.source_line;
        }
        let dialect = item.sticky_emulation.unwrap_or(state.policy.dialect);
        let has_source = state.current_source_file.is_some() || state.current_lineno > 0;
        let (src_file, src_line) = if has_source {
            (state.current_source_file.clone(), state.current_lineno)
        } else {
            (None, 0)
        };
        for &sym in &item.names {
            let (traced, trace_local) = if item.traced {
                (true, true)
            } else if in_fn
                && let Some(prev) = state.functions.get(sym)
                && prev.traced
                && state.scopes.frames.iter().any(
                    |f| matches!(f.kind, ScopeKind::Function { name: active, .. } if active == sym),
                )
            {
                (prev.traced, prev.trace_local)
            } else {
                (false, false)
            };
            let sticky = state.active_sticky.clone();
            let _ = state.functions_mut().define_lazy(
                sym,
                dialect,
                Arc::clone(&group.archive),
                item.body_root,
                item.func_line_base,
                item.defined_at,
                src_file.clone(),
                src_line,
                traced,
                trace_local,
                sticky,
            );
        }
    }

    state.last_status = ExitStatus::SUCCESS;
    Ok(ExitStatus::SUCCESS)
}

pub(crate) fn validate_decoded_chunk(chunk: &BytecodeChunk) -> Result<(), BytecodeCodecError> {
    let op_len = chunk.ops.len();
    if op_len == 0 {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    if !chunk.pc_lines.is_empty() && chunk.pc_lines.len() != op_len {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    if chunk.loop_meta.len() != chunk.loop_count as usize {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    let stmts = chunk.unit.stmts.len();
    let words = chunk.unit.words.len();
    let redirs = chunk.unit.redirs.len();
    let ariths = chunk.unit.ariths.len();
    let conds = chunk.unit.conds.len();
    let rlists = chunk.redir_lists.len();

    let check_pc = |pc: u32| -> Result<(), BytecodeCodecError> {
        if (pc as usize) <= op_len {
            Ok(())
        } else {
            Err(BytecodeCodecError::InvalidChunkIndex)
        }
    };
    let check_stmt = |id: StmtId| -> Result<(), BytecodeCodecError> {
        if (id.0 as usize) < stmts {
            Ok(())
        } else {
            Err(BytecodeCodecError::InvalidChunkIndex)
        }
    };

    for &op in &chunk.ops {
        match op {
            Op::Nop
            | Op::SetStatus(_)
            | Op::PopRedirs
            | Op::PushLexicalScope
            | Op::PopLexicalScope
            | Op::RecordSinglePipeStatus
            | Op::NegateStatus
            | Op::SuppressErrEnter
            | Op::SuppressErrLeave
            | Op::LoopMarkBody
            | Op::LoopExit
            | Op::CaseEnd
            | Op::TryAlwaysEnd
            | Op::Safepoint
            | Op::ReturnFrame => {}
            Op::PushRedirs { idx, fail_target } => {
                if (idx as usize) >= rlists {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
                check_pc(fail_target)?;
            }
            Op::ExecSimple(id)
            | Op::ExecDecl(id)
            | Op::ExecPipeline(id)
            | Op::ExecSubshell(id)
            | Op::ExecAsync { stmt: id, .. }
            | Op::ExecCoproc(id)
            | Op::DefFunc(id)
            | Op::CallAnonFunc(id)
            | Op::Flow(id)
            | Op::ForInInit { stmt: id, .. } => check_stmt(id)?,
            Op::ExecArithCmd(id) | Op::ForArith { expr: id, .. } if (id.0 as usize) >= ariths => {
                return Err(BytecodeCodecError::InvalidChunkIndex);
            }
            Op::ExecArithCmd(_) => {}
            Op::ForArith { exit_pc, .. } => check_pc(exit_pc)?,
            Op::ExecCondCmd(id) => {
                if (id.0 as usize) >= conds {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
            Op::Jump(pc)
            | Op::JumpIfZero(pc)
            | Op::JumpIfNonZero(pc)
            | Op::ForInNext { exit_pc: pc, .. }
            | Op::SelectNext { exit_pc: pc, .. }
            | Op::RepeatNext { exit_pc: pc } => check_pc(pc)?,
            Op::LoopEnter {
                loop_id,
                break_pc,
                continue_pc,
            } => {
                if loop_id >= chunk.loop_count {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
                check_pc(break_pc)?;
                check_pc(continue_pc)?;
            }
            Op::LoopBackedge { loop_id, target_pc } => {
                if loop_id >= chunk.loop_count {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
                check_pc(target_pc)?;
            }
            Op::RepeatInit { count_word } | Op::CaseInit(count_word) => {
                if (count_word.0 as usize) >= words {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
            Op::CaseTestArm {
                stmt,
                arm_idx,
                next_test_pc,
            } => {
                check_stmt(stmt)?;
                match chunk.unit.stmt(stmt).map(|(s, _)| s) {
                    Some(Stmt::Case { arms, .. }) if (arm_idx as usize) < arms.len() => {}
                    _ => return Err(BytecodeCodecError::InvalidChunkIndex),
                }
                check_pc(next_test_pc)?;
            }
            Op::EnterAlwaysNormal {
                always_pc,
                after_pc,
            } => {
                check_pc(always_pc)?;
                check_pc(after_pc)?;
            }
        }
    }

    for list in &chunk.redir_lists {
        for &r in list {
            if (r.0 as usize) >= redirs {
                return Err(BytecodeCodecError::InvalidChunkIndex);
            }
        }
    }
    for &u in &chunk.unwind {
        check_pc(u.start_pc)?;
        check_pc(u.end_pc)?;
        if u.start_pc > u.end_pc {
            return Err(BytecodeCodecError::InvalidChunkIndex);
        }
        if let UnwindKind::RunAlways {
            always_pc,
            after_pc,
        } = u.kind
        {
            check_pc(always_pc)?;
            check_pc(after_pc)?;
        }
    }
    for &h in &chunk.debug_hooks {
        check_stmt(h.stmt)?;
        check_pc(h.start_pc)?;
        check_pc(h.end_pc)?;
        if h.start_pc > h.end_pc {
            return Err(BytecodeCodecError::InvalidChunkIndex);
        }
    }
    for &lm in &chunk.loop_meta {
        check_stmt(lm.stmt_id)?;
        check_pc(lm.cond_pc)?;
        check_pc(lm.exit_pc)?;
    }
    osh_hir::verify_hir(&chunk.unit).map_err(|_| BytecodeCodecError::InvalidArchive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::codec::{
        BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BYTECODE_SCHEMA_HASH, FileStamp, WireBundle,
        WireEntryRef, decode_bytecode_bundle, decode_bytecode_bundle_lazy, fast_hash64,
        read_aligned_bundle,
    };

    fn pack_custom_lazy_bundle(
        syntax_opts: SyntaxOptions,
        body_root: StmtId,
        body_bytes: &[u8],
    ) -> Vec<u8> {
        let padded_len = align16(body_bytes.len()).unwrap();
        let mut body_blob = body_bytes.to_vec();
        body_blob.resize(padded_len, 0);
        let bundle = WireBundle {
            symbols: Vec::new(),
            order: vec![WireEntryRef::LazyFunc(0)],
            chunks: Vec::new(),
            lazy_funcs: vec![WireLazyFuncGroup {
                start_byte: 0,
                end_byte: 0,
                syntax_opts: osh_hir::pack_syntax_options(syntax_opts),
                alias_fingerprint: 0,
                disabled_reswords_fp: 0,
                body_offset: 0,
                body_len: body_bytes.len() as u32,
                body_has_source: false,
                items: vec![WireLazyFuncItem {
                    names: vec![b"bad_fn".to_vec()],
                    body_root,
                    func_line_base: None,
                    source_line: 1,
                    defined_at: Span::new(SourceId(0), 0, 0),
                    sticky_emulation: None,
                    traced: false,
                }],
            }],
            body_blob_len: body_blob.len() as u64,
            sentinel: u32::from_le_bytes(BYTECODE_CACHE_MAGIC),
        };
        let wire = rkyv::to_bytes::<RkyvError>(&bundle).unwrap();
        let wire_end = 80 + wire.len();
        let body_start = align16(wire_end).unwrap();
        let mut out = Vec::with_capacity(body_start + body_blob.len());
        out.extend_from_slice(&BYTECODE_CACHE_MAGIC);
        out.extend_from_slice(&BYTECODE_CACHE_VERSION.to_le_bytes());
        out.extend_from_slice(&BYTECODE_SCHEMA_HASH.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&[0u8; 48]); // zero FileStamp
        out.extend_from_slice(&(wire.len() as u64).to_le_bytes());
        out.extend_from_slice(&wire);
        out.resize(body_start, 0);
        out.extend_from_slice(&body_blob);
        let csum = fast_hash64(&out[24..]);
        out[16..24].copy_from_slice(&csum.to_le_bytes());
        out
    }

    #[test]
    fn lazy_bundle_rejects_corrupt_body_oob_root_and_dialect_mismatch_even_with_valid_checksum() {
        let mut unit = HirUnit::new(DialectId::Zsh);
        let sp = Span::new(SourceId(0), 0, 1);
        let body = unit.alloc_stmt(Stmt::Empty, sp);
        unit.set_root(body);
        let mut remapper = SymbolRemapper::new();
        let (valid_body, _) = encode_hir_unit_aligned(&unit, &mut remapper);
        let zsh_opts = SyntaxOptions::for_dialect(DialectId::Zsh, false);
        let bash_opts = SyntaxOptions::for_dialect(DialectId::Bash, false);

        for bytes in [
            // 1. Corrupted lazy body bytes with valid bundle checksum.
            pack_custom_lazy_bundle(zsh_opts, body, &[0xFFu8; 64]),
            // 2. Out-of-bounds body_root with valid archived HirUnit and checksum.
            pack_custom_lazy_bundle(zsh_opts, StmtId(77), &valid_body),
            // 3. Mismatched dialect (Bash guard vs Zsh archived HirUnit).
            pack_custom_lazy_bundle(bash_opts, body, &valid_body),
        ] {
            let aligned = read_aligned_bundle(
                &mut std::io::Cursor::new(&bytes),
                bytes.len(),
                bytes.len() + 64,
            )
            .unwrap()
            .unwrap();
            let err = decode_bytecode_bundle_lazy(
                Arc::new(aligned),
                Some(FileStamp::default()),
                b"",
                SourceId(1),
                &mut Interner::new(),
            )
            .unwrap_err();
            assert_eq!(err, BytecodeCodecError::InvalidArchive);

            let eager_err = decode_bytecode_bundle(
                &bytes,
                Some(FileStamp::default()),
                b"",
                SourceId(1),
                &mut Interner::new(),
            )
            .unwrap_err();
            assert_eq!(eager_err, BytecodeCodecError::InvalidArchive);
        }
    }
}
