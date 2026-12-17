//! `rkyv`-backed `OSHB` bytecode bundle encoder and decoder for file-backed disk caches and `.zwc`.
//!
//! Layout:
//! - Fixed 80-byte header (`magic = b"OSHB"`, `version = 3`, `schema_hash = BYTECODE_SCHEMA_HASH`,
//!   `checksum = fast_hash64(&bytes[24..])`, `FileStamp(48B)`, `reserved = 0u64`).
//! - 16-byte aligned `rkyv 0.8` archive payload containing the deduplicated file-local symbol table
//!   and compiled [`BytecodeChunk`] records.
//!
//! Because `HEADER_LEN = 80` is a multiple of 16, reading `.oshbc` bundles into a 16-byte-aligned
//! private snapshot ([`read_aligned_bundle`]) lets `rkyv::access` validate the payload zero-copy
//! without allocating a second scratch buffer or relying on file-backed mappings.

use std::error::Error;
use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use osh_core::{Interner, SmallBytes, SourceId, Symbol, SyntaxOptions};
use osh_hir::{
    CodecError, HirUnit, RedirId, StmtId, SymbolRemapper, finalize_decoded_hir_unit,
    pack_syntax_options, remap_hir_unit_for_archive, unpack_syntax_options,
};
use osh_sys::FileMeta;
use rkyv::rancor::Error as RkyvError;
use rkyv::util::AlignedVec;
use smallvec::SmallVec;

use crate::bytecode::{
    BytecodeChunk, DEFAULT_HOTNESS_THRESHOLD, DebugHook, LoopMeta, NEXT_CHUNK_ID, Op, UnwindEntry,
    UnwindKind,
};

/// Four-byte file magic identifying a compiled `osh` bytecode bundle (`.oshbc` / `.zwc`).
pub const BYTECODE_CACHE_MAGIC: [u8; 4] = *b"OSHB";

/// Binary schema version embedded in both the bundle header and cache keys.
///
/// Version `3` uses an 80-byte `OSHB` header carrying an automatic compile-time
/// [`BYTECODE_SCHEMA_HASH`] followed by a 16-byte aligned `rkyv 0.8` archive payload.
pub const BYTECODE_CACHE_VERSION: u32 = 3;

/// Compile-time 64-bit FNV-1a fingerprint over the archived IR and bytecode schema source files.
///
/// Automatically rotates whenever any archived `osh-core`, `osh-hir`, or `osh-vm` bytecode schema
/// source file changes, preventing stale `.oshbc` / `.zwc` bundles from reaching `rkyv::access`.
pub const BYTECODE_SCHEMA_HASH: u64 = parse_hex_u64(env!("OSH_BYTECODE_SCHEMA_HASH"));

/// Fixed 80-byte header size:
/// `magic(4) + version(4) + schema_hash(8) + checksum(8) + FileStamp(48) + reserved(8)`.
const HEADER_LEN: usize = 80;

const fn parse_hex_u64(s: &str) -> u64 {
    let bytes = s.as_bytes();
    assert!(
        bytes.len() == 16,
        "OSH_BYTECODE_SCHEMA_HASH must be 16 hex digits"
    );
    let mut acc = 0u64;
    let mut i = 0usize;
    while i < bytes.len() {
        let digit = match bytes[i] {
            b'0'..=b'9' => (bytes[i] - b'0') as u64,
            b'a'..=b'f' => (bytes[i] - b'a' + 10) as u64,
            b'A'..=b'F' => (bytes[i] - b'A' + 10) as u64,
            _ => panic!("invalid hex digit in OSH_BYTECODE_SCHEMA_HASH"),
        };
        acc = (acc << 4) | digit;
        i += 1;
    }
    acc
}

/// Non-zero root sentinel embedded in [`WireBundle`] so trailing zero bytes cannot masquerade as
/// a valid empty archive root.
const WIRE_SENTINEL: u32 = u32::from_le_bytes(BYTECODE_CACHE_MAGIC);

/// File identity and content fingerprint embedded in every `OSHB` bundle header.
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub struct FileStamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub content_hash: u64,
}

impl FileStamp {
    /// Builds a [`FileStamp`] from OS file metadata and source bytes.
    #[inline]
    #[must_use]
    pub fn from_meta_and_bytes(meta: FileMeta, bytes: &[u8]) -> Self {
        Self {
            dev: meta.dev,
            ino: meta.ino,
            size: meta.size,
            mtime_sec: meta.mtime_sec,
            mtime_nsec: meta.mtime_nsec,
            content_hash: fast_hash64(bytes),
        }
    }

    fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.dev.to_le_bytes());
        out.extend_from_slice(&self.ino.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.mtime_sec.to_le_bytes());
        out.extend_from_slice(&self.mtime_nsec.to_le_bytes());
        out.extend_from_slice(&self.content_hash.to_le_bytes());
    }

    fn read_le(slice: &[u8]) -> Self {
        Self {
            dev: u64::from_le_bytes(slice[0..8].try_into().unwrap_or([0; 8])),
            ino: u64::from_le_bytes(slice[8..16].try_into().unwrap_or([0; 8])),
            size: u64::from_le_bytes(slice[16..24].try_into().unwrap_or([0; 8])),
            mtime_sec: i64::from_le_bytes(slice[24..32].try_into().unwrap_or([0; 8])),
            mtime_nsec: i64::from_le_bytes(slice[32..40].try_into().unwrap_or([0; 8])),
            content_hash: u64::from_le_bytes(slice[40..48].try_into().unwrap_or([0; 8])),
        }
    }
}

/// Owned compiled bytecode chunk paired with its parse-time guard metadata.
#[derive(Clone, Debug)]
pub struct CachedChunk {
    pub start_byte: u32,
    pub end_byte: u32,
    pub syntax_opts: SyntaxOptions,
    pub alias_fingerprint: u64,
    pub disabled_reswords_fp: u64,
    pub chunk: Arc<BytecodeChunk>,
}

/// Borrowed view of a [`CachedChunk`] used to encode compiled bundles without cloning.
#[derive(Copy, Clone, Debug)]
pub struct CachedChunkRef<'a> {
    pub start_byte: u32,
    pub end_byte: u32,
    pub syntax_opts: SyntaxOptions,
    pub alias_fingerprint: u64,
    pub disabled_reswords_fp: u64,
    pub chunk: &'a BytecodeChunk,
}

impl CachedChunk {
    /// Borrows this cached chunk for zero-clone serialization.
    #[inline]
    #[must_use]
    pub fn as_ref(&self) -> CachedChunkRef<'_> {
        CachedChunkRef {
            start_byte: self.start_byte,
            end_byte: self.end_byte,
            syntax_opts: self.syntax_opts,
            alias_fingerprint: self.alias_fingerprint,
            disabled_reswords_fp: self.disabled_reswords_fp,
            chunk: &self.chunk,
        }
    }
}

/// Failure modes returned when decoding or validating an `OSHB` bytecode bundle.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum BytecodeCodecError {
    Truncated,
    InvalidMagic,
    VersionMismatch { found: u32, expected: u32 },
    SchemaMismatch { found: u64, expected: u64 },
    StampMismatch,
    ChecksumMismatch,
    TrailingBytes,
    InvalidArchive,
    InvalidChunkIndex,
    Hir(CodecError),
}

impl From<CodecError> for BytecodeCodecError {
    #[inline]
    fn from(err: CodecError) -> Self {
        Self::Hir(err)
    }
}

impl fmt::Display for BytecodeCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated OSHB bytecode bundle"),
            Self::InvalidMagic => f.write_str("invalid OSHB bytecode bundle magic"),
            Self::VersionMismatch { found, expected } => {
                write!(
                    f,
                    "OSHB version mismatch: found {found}, expected {expected}"
                )
            }
            Self::SchemaMismatch { found, expected } => {
                write!(
                    f,
                    "OSHB schema hash mismatch: found {found:#018x}, expected {expected:#018x}"
                )
            }
            Self::StampMismatch => f.write_str("OSHB file stamp does not match current file"),
            Self::ChecksumMismatch => f.write_str("OSHB payload checksum mismatch"),
            Self::TrailingBytes => f.write_str("unexpected trailing bytes in OSHB bundle"),
            Self::InvalidArchive => f.write_str("corrupt or invalid rkyv archive in OSHB bundle"),
            Self::InvalidChunkIndex => {
                f.write_str("out-of-bounds index inside OSHB bytecode chunk")
            }
            Self::Hir(err) => write!(f, "HIR payload error: {err}"),
        }
    }
}

impl Error for BytecodeCodecError {}

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
struct WireBundle {
    symbols: Vec<Vec<u8>>,
    chunks: Vec<WireChunk>,
    sentinel: u32,
}

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
struct WireChunk {
    start_byte: u32,
    end_byte: u32,
    syntax_opts: [u8; 4],
    alias_fingerprint: u64,
    disabled_reswords_fp: u64,
    has_source: bool,
    unit: HirUnit,
    ops: Vec<Op>,
    pc_lines: Vec<u32>,
    debug_hooks: Vec<DebugHook>,
    unwind: Vec<UnwindEntry>,
    redir_lists: Vec<SmallVec<[RedirId; 2]>>,
    loop_meta: Vec<LoopMeta>,
    loop_count: u32,
}

/// Fast deterministic 64-bit word-wise hash for file-stamp fingerprinting and payload integrity.
#[inline]
#[must_use]
pub fn fast_hash64(bytes: &[u8]) -> u64 {
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xbf58_476d_1ce4_e5b9;
    const K3: u64 = 0x94d0_49bb_1331_11eb;

    let mut acc = K1 ^ (bytes.len() as u64).wrapping_mul(K2);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        acc ^= word.wrapping_mul(K2);
        acc = acc.rotate_left(27).wrapping_mul(K1);
    }
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= u64::from(b) << (i * 8);
        }
        acc ^= tail.wrapping_mul(K3);
        acc = acc.rotate_left(31).wrapping_mul(K1);
    }
    acc ^= acc >> 30;
    acc = acc.wrapping_mul(K2);
    acc ^= acc >> 27;
    acc = acc.wrapping_mul(K3);
    acc ^ (acc >> 31)
}

/// Validates the header, version, schema hash, and payload checksum of an `OSHB` artifact
/// (used by `zcompile -t`).
///
/// # Errors
///
/// Returns [`BytecodeCodecError`] if the buffer is truncated, has bad magic/version/schema hash,
/// or fails checksum.
pub fn verify_bytecode_bundle_header(bytes: &[u8]) -> Result<FileStamp, BytecodeCodecError> {
    if bytes.len() < HEADER_LEN {
        return Err(BytecodeCodecError::Truncated);
    }
    if bytes[0..4] != BYTECODE_CACHE_MAGIC {
        return Err(BytecodeCodecError::InvalidMagic);
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != BYTECODE_CACHE_VERSION {
        return Err(BytecodeCodecError::VersionMismatch {
            found: version,
            expected: BYTECODE_CACHE_VERSION,
        });
    }
    let schema_hash = u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8]));
    if schema_hash != BYTECODE_SCHEMA_HASH {
        return Err(BytecodeCodecError::SchemaMismatch {
            found: schema_hash,
            expected: BYTECODE_SCHEMA_HASH,
        });
    }
    let expected_csum = u64::from_le_bytes(bytes[16..24].try_into().unwrap_or([0; 8]));
    if fast_hash64(&bytes[24..]) != expected_csum {
        return Err(BytecodeCodecError::ChecksumMismatch);
    }
    Ok(FileStamp::read_le(&bytes[24..72]))
}

/// Encodes a slice of compiled [`CachedChunkRef`] entries and their [`FileStamp`] into `OSHB`.
#[must_use]
pub fn encode_bytecode_bundle(
    stamp: FileStamp,
    chunks: &[CachedChunkRef<'_>],
    interner: &Interner,
) -> Vec<u8> {
    let mut remapper = SymbolRemapper::new();
    let mut wire_chunks = Vec::with_capacity(chunks.len());
    for entry in chunks {
        let chunk = entry.chunk;
        let (unit, has_source) = remap_hir_unit_for_archive(&chunk.unit, &mut remapper);
        let mut ops = chunk.ops.clone();
        remap_op_symbols_encode(&mut ops, &mut remapper);
        wire_chunks.push(WireChunk {
            start_byte: entry.start_byte,
            end_byte: entry.end_byte,
            syntax_opts: pack_syntax_options(entry.syntax_opts),
            alias_fingerprint: entry.alias_fingerprint,
            disabled_reswords_fp: entry.disabled_reswords_fp,
            has_source,
            unit,
            ops,
            pc_lines: chunk.pc_lines.clone(),
            debug_hooks: chunk.debug_hooks.clone(),
            unwind: chunk.unwind.clone(),
            redir_lists: chunk.redir_lists.clone(),
            loop_meta: chunk.loop_meta.clone(),
            loop_count: chunk.loop_count,
        });
    }
    let bundle = WireBundle {
        symbols: remapper.into_table(interner),
        chunks: wire_chunks,
        sentinel: WIRE_SENTINEL,
    };
    let payload = rkyv::to_bytes::<RkyvError>(&bundle)
        .expect("in-memory rkyv serialization of WireBundle cannot fail");

    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&BYTECODE_CACHE_MAGIC);
    out.extend_from_slice(&BYTECODE_CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&BYTECODE_SCHEMA_HASH.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    stamp.write_le(&mut out);
    out.extend_from_slice(&0u64.to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_LEN);
    out.extend_from_slice(&payload);

    let checksum = fast_hash64(&out[24..]);
    out[16..24].copy_from_slice(&checksum.to_le_bytes());
    out
}

/// Reads a bounded private 16-byte-aligned snapshot of an `OSHB` bundle from `reader`.
///
/// Pre-sizes an [`AlignedVec`] from `size_hint` (clamped to `max_bytes`) and caps total bytes read
/// at `max_bytes + 1`, returning `Ok(None)` when the stream exceeds `max_bytes`. Because
/// `HEADER_LEN = 80` is a multiple of 16, `&snapshot[80..]` is 16-byte aligned for direct
/// zero-copy `rkyv::access` without mapping the underlying file.
///
/// # Errors
///
/// Returns an [`io::Error`] if reading from `reader` fails.
pub fn read_aligned_bundle(
    reader: &mut impl Read,
    size_hint: usize,
    max_bytes: usize,
) -> io::Result<Option<AlignedVec<16>>> {
    let mut buf = AlignedVec::<16>::with_capacity(size_hint.min(max_bytes));
    let mut limited = reader.take(max_bytes.saturating_add(1) as u64);
    buf.extend_from_reader(&mut limited)?;
    if buf.len() > max_bytes {
        return Ok(None);
    }
    Ok(Some(buf))
}

/// Decodes and validates an `OSHB` bytecode bundle into ready-to-execute [`CachedChunk`] entries.
///
/// Version and [`BYTECODE_SCHEMA_HASH`] mismatches are rejected before touching `rkyv::access`.
/// When `expected_stamp` is `Some`, a stamp mismatch is rejected immediately at byte 72 before
/// checksumming, symbol interning, or chunk allocation.
///
/// # Errors
///
/// Returns [`BytecodeCodecError`] on header, schema, stamp, checksum, or structural validation
/// failure.
pub fn decode_bytecode_bundle(
    bytes: &[u8],
    expected_stamp: Option<FileStamp>,
    source: &[u8],
    source_id: SourceId,
    interner: &mut Interner,
) -> Result<(FileStamp, Vec<CachedChunk>), BytecodeCodecError> {
    if bytes.len() < HEADER_LEN {
        return Err(BytecodeCodecError::Truncated);
    }
    if bytes[0..4] != BYTECODE_CACHE_MAGIC {
        return Err(BytecodeCodecError::InvalidMagic);
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != BYTECODE_CACHE_VERSION {
        return Err(BytecodeCodecError::VersionMismatch {
            found: version,
            expected: BYTECODE_CACHE_VERSION,
        });
    }
    let schema_hash = u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8]));
    if schema_hash != BYTECODE_SCHEMA_HASH {
        return Err(BytecodeCodecError::SchemaMismatch {
            found: schema_hash,
            expected: BYTECODE_SCHEMA_HASH,
        });
    }
    let stamp = FileStamp::read_le(&bytes[24..72]);
    if let Some(expected) = expected_stamp
        && stamp != expected
    {
        return Err(BytecodeCodecError::StampMismatch);
    }
    let expected_csum = u64::from_le_bytes(bytes[16..24].try_into().unwrap_or([0; 8]));
    if fast_hash64(&bytes[24..]) != expected_csum {
        return Err(BytecodeCodecError::ChecksumMismatch);
    }

    let raw_payload = &bytes[HEADER_LEN..];
    let aligned_storage;
    let payload: &[u8] = if (raw_payload.as_ptr() as usize).is_multiple_of(16) {
        raw_payload
    } else {
        let mut aligned = AlignedVec::<16>::with_capacity(raw_payload.len());
        aligned.extend_from_slice(raw_payload);
        aligned_storage = aligned;
        &aligned_storage
    };

    let archived = rkyv::access::<ArchivedWireBundle, RkyvError>(payload)
        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
    if archived.sentinel != WIRE_SENTINEL {
        return Err(BytecodeCodecError::TrailingBytes);
    }

    let sym_count = archived.symbols.len();
    let additional = sym_count.saturating_sub(interner.len());
    if additional > 0 {
        interner.reserve(additional);
    }
    let mut local_syms = Vec::with_capacity(sym_count);
    for sym_bytes in archived.symbols.iter() {
        local_syms.push(interner.intern(sym_bytes.as_slice()));
    }

    let chunk_count = archived.chunks.len();
    let mut chunks = Vec::with_capacity(chunk_count);
    if chunk_count > 0 {
        let shared_source = SmallBytes::from_slice(source);
        for archived_chunk in archived.chunks.iter() {
            let wire: WireChunk = rkyv::deserialize::<WireChunk, RkyvError>(archived_chunk)
                .map_err(|_| BytecodeCodecError::InvalidArchive)?;
            chunks.push(materialize_wire_chunk(
                wire,
                &local_syms,
                source_id,
                &shared_source,
            )?);
        }
    }
    Ok((stamp, chunks))
}

fn materialize_wire_chunk(
    mut wire: WireChunk,
    local_syms: &[Symbol],
    source_id: SourceId,
    shared_source: &SmallBytes,
) -> Result<CachedChunk, BytecodeCodecError> {
    let syntax_opts = unpack_syntax_options(wire.syntax_opts)?;
    finalize_decoded_hir_unit(
        &mut wire.unit,
        local_syms,
        source_id,
        shared_source,
        wire.has_source,
        wire.start_byte,
        wire.end_byte,
    )?;
    remap_op_symbols_decode(&mut wire.ops, local_syms)?;

    let chunk = BytecodeChunk {
        chunk_id: NEXT_CHUNK_ID.fetch_add(1, Ordering::Relaxed),
        unit: Arc::new(wire.unit),
        ops: wire.ops,
        pc_lines: wire.pc_lines,
        debug_hooks: wire.debug_hooks,
        unwind: wire.unwind,
        redir_lists: wire.redir_lists,
        loop_meta: wire.loop_meta,
        loop_count: wire.loop_count,
        func_id: None,
        hotness_threshold: DEFAULT_HOTNESS_THRESHOLD,
    };
    validate_decoded_chunk(&chunk)?;

    Ok(CachedChunk {
        start_byte: wire.start_byte,
        end_byte: wire.end_byte,
        syntax_opts,
        alias_fingerprint: wire.alias_fingerprint,
        disabled_reswords_fp: wire.disabled_reswords_fp,
        chunk: Arc::new(chunk),
    })
}

fn remap_op_symbols_encode(ops: &mut [Op], remapper: &mut SymbolRemapper) {
    for op in ops {
        match op {
            Op::ForInInit { var, .. } | Op::ForInNext { var, .. } | Op::SelectNext { var, .. } => {
                *var = remapper.intern(*var);
            }
            _ => {}
        }
    }
}

fn remap_op_symbols_decode(
    ops: &mut [Op],
    local_syms: &[Symbol],
) -> Result<(), BytecodeCodecError> {
    for op in ops {
        match op {
            Op::ForInInit { var, .. } | Op::ForInNext { var, .. } | Op::SelectNext { var, .. } => {
                *var = local_syms
                    .get(var.0 as usize)
                    .copied()
                    .ok_or(CodecError::InvalidSymbolId)?;
            }
            _ => {}
        }
    }
    Ok(())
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
            Op::PushRedirs(idx) => {
                if (idx as usize) >= rlists {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
            Op::ExecSimple(id)
            | Op::ExecPipeline(id)
            | Op::ExecSubshell(id)
            | Op::ExecAsync { stmt: id, .. }
            | Op::ExecCoproc(id)
            | Op::DefFunc(id)
            | Op::CallAnonFunc(id)
            | Op::Flow(id)
            | Op::ForInInit { stmt: id, .. } => check_stmt(id)?,
            Op::ExecArithCmd(id) | Op::ExecArithEval(id) => {
                if (id.0 as usize) >= ariths {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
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
                    Some(osh_hir::Stmt::Case { arms, .. }) if (arm_idx as usize) < arms.len() => {}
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
    Ok(())
}
