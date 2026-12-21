//! `rkyv`-backed `OSHB` v8 bytecode bundle encoder and decoder for file-backed disk caches and `.zwc`.
//!
//! Layout:
//! - Fixed 80-byte header (`magic = b"OSHB"`, `version = 4`, `schema_hash = BYTECODE_SCHEMA_HASH`,
//!   `checksum = fast_hash64(&bytes[24..])`, `FileStamp(48B)`, `wire_bundle_len: u64`).
//! - 16-byte aligned `rkyv 0.8` `WireBundle` payload at `bytes[80..80 + wire_bundle_len]` holding
//!   the deduplicated file-local symbol table, execution order, eager [`BytecodeChunk`] records,
//!   and lightweight lazy function-definition descriptors.
//! - Optional 0..15 zero padding bytes followed by a 16-byte aligned trailing `body_blob`
//!   containing standalone `rkyv 0.8` [`HirUnit`] archives for deferred function bodies.
//!
//! Because `HEADER_LEN = 80` and `body_blob_start` are both multiples of 16, reading `.oshbc`
//! bundles into an `Arc<AlignedVec<16>>` ([`read_aligned_bundle`]) lets both `WireBundle` and
//! every deferred function body be accessed zero-copy without allocating or validating uncalled
//! function bodies at startup.

#[path = "codec_lazy.rs"]
mod lazy;
#[path = "zwc_manifest.rs"]
mod zwc_manifest;

pub(crate) use lazy::validate_decoded_chunk;
pub use lazy::{CachedEntry, CachedLazyFuncGroup, CachedLazyFuncItem, exec_cached_entry};
pub use zwc_manifest::{ZwcManifest, read_zwc_manifest};

use std::error::Error;
use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use osh_core::{Interner, SmallBytes, SourceId, Symbol, SyntaxOptions};
use osh_hir::{
    CodecError, HirUnit, RedirId, SymbolRemapper, finalize_decoded_hir_unit, pack_syntax_options,
    remap_hir_unit_for_archive, unpack_syntax_options,
};
use osh_sys::FileMeta;
use rkyv::rancor::Error as RkyvError;
use rkyv::util::AlignedVec;
use smallvec::SmallVec;

use crate::bytecode::codec::lazy::{
    WireLazyFuncGroup, decode_lazy_func_group, materialize_lazy_func_group,
    try_encode_lazy_func_group,
};
use crate::bytecode::{
    BytecodeChunk, DEFAULT_HOTNESS_THRESHOLD, DebugHook, LoopMeta, NEXT_CHUNK_ID, Op, UnwindEntry,
};
use crate::osr::runtime::alloc_loop_slots;

/// Four-byte file magic identifying a compiled `osh` bytecode bundle (`.oshbc` / `.zwc`).
pub const BYTECODE_CACHE_MAGIC: [u8; 4] = *b"OSHB";

/// Binary schema version embedded in both the bundle header and cache keys.
///
/// Version `4` extends the 80-byte `OSHB` header with `wire_bundle_len` (`bytes[72..80]`) and a
/// 16-byte aligned trailing `body_blob` for lazy function-body deserialization. Version `5` drops
/// what older parsers made of words that start with `(`, and adds operators of Zsh arithmetic.
/// Version `7` compacts HIR arena node layouts (`WordExpr`, `Stmt`, `GlobPart`, `AssignRhs`).
/// Version `8` removes unused `Op::PushLexicalScope`, `Op::PopLexicalScope`, and `BlockScopeKind::Lexical`.
pub const BYTECODE_CACHE_VERSION: u32 = 8;

/// Compile-time 64-bit FNV-1a fingerprint over the archived IR and bytecode schema source files.
///
/// Automatically rotates whenever any archived `osh-core`, `osh-hir`, or `osh-vm` bytecode schema
/// source file changes, preventing stale `.oshbc` / `.zwc` bundles from reaching `rkyv::access`.
pub const BYTECODE_SCHEMA_HASH: u64 = parse_hex_u64(env!("OSH_BYTECODE_SCHEMA_HASH"));

/// Fixed 80-byte header size:
/// `magic(4) + version(4) + schema_hash(8) + checksum(8) + FileStamp(48) + wire_bundle_len(8)`.
pub(super) const HEADER_LEN: usize = 80;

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

#[inline]
pub(super) const fn align16(len: usize) -> Option<usize> {
    let Some(sum) = len.checked_add(15) else {
        return None;
    };
    Some(sum & !15)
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

#[derive(Copy, Clone, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Copy, Clone, Debug))]
enum WireEntryRef {
    Chunk(u32),
    LazyFunc(u32),
}

#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub(super) struct WireBundle {
    symbols: Vec<Vec<u8>>,
    order: Vec<WireEntryRef>,
    chunks: Vec<WireChunk>,
    lazy_funcs: Vec<WireLazyFuncGroup>,
    body_blob_len: u64,
    zwc_mapped: bool,
    zwc_members: Vec<Vec<u8>>,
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

pub(super) struct DecodedHeader {
    pub(super) stamp: FileStamp,
    pub(super) wire_end: usize,
}

pub(super) fn parse_and_verify_header(
    bytes: &[u8],
    expected_stamp: Option<FileStamp>,
) -> Result<DecodedHeader, BytecodeCodecError> {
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
    let wire_len_u64 = u64::from_le_bytes(bytes[72..80].try_into().unwrap_or([0; 8]));
    let wire_len = usize::try_from(wire_len_u64).map_err(|_| BytecodeCodecError::Truncated)?;
    let wire_end = HEADER_LEN
        .checked_add(wire_len)
        .filter(|&end| end <= bytes.len())
        .ok_or(BytecodeCodecError::Truncated)?;
    Ok(DecodedHeader { stamp, wire_end })
}

/// Validates the header, version, schema hash, and payload checksum of an `OSHB` artifact
/// (used by `zcompile -t`).
///
/// # Errors
///
/// Returns [`BytecodeCodecError`] if the buffer is truncated, has bad magic/version/schema hash,
/// or fails checksum.
pub fn verify_bytecode_bundle_header(bytes: &[u8]) -> Result<FileStamp, BytecodeCodecError> {
    parse_and_verify_header(bytes, None).map(|hdr| hdr.stamp)
}

/// Encodes a slice of compiled [`CachedChunkRef`] entries and their [`FileStamp`] into `OSHB` v8.
#[must_use]
pub fn encode_bytecode_bundle(
    stamp: FileStamp,
    chunks: &[CachedChunkRef<'_>],
    interner: &Interner,
) -> Vec<u8> {
    encode_bytecode_bundle_with_zwc(stamp, chunks, interner, false, &[])
}

/// Encodes compiled chunks together with `zcompile -t` manifest metadata into `OSHB` v8.
#[must_use]
pub fn encode_bytecode_bundle_with_zwc(
    stamp: FileStamp,
    chunks: &[CachedChunkRef<'_>],
    interner: &Interner,
    zwc_mapped: bool,
    zwc_members: &[SmallBytes],
) -> Vec<u8> {
    let mut remapper = SymbolRemapper::new();
    let mut order = Vec::with_capacity(chunks.len());
    let mut wire_chunks = Vec::new();
    let mut lazy_funcs = Vec::new();
    let mut body_blob = Vec::new();

    for entry in chunks {
        let syntax_opts = pack_syntax_options(entry.syntax_opts);
        if let Some(group) =
            try_encode_lazy_func_group(entry, syntax_opts, &mut remapper, &mut body_blob)
        {
            let idx = u32::try_from(lazy_funcs.len())
                .expect("bundle exceeded u32::MAX lazy function groups");
            lazy_funcs.push(group);
            order.push(WireEntryRef::LazyFunc(idx));
            continue;
        }
        let chunk = entry.chunk;
        let (unit, has_source) = remap_hir_unit_for_archive(&chunk.unit, &mut remapper);
        let mut ops = chunk.ops.clone();
        remap_op_symbols_encode(&mut ops, &mut remapper);
        let idx = u32::try_from(wire_chunks.len()).expect("bundle exceeded u32::MAX chunks");
        wire_chunks.push(WireChunk {
            start_byte: entry.start_byte,
            end_byte: entry.end_byte,
            syntax_opts,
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
        order.push(WireEntryRef::Chunk(idx));
    }

    let body_blob_len = body_blob.len() as u64;
    let bundle = WireBundle {
        symbols: remapper.into_table(interner),
        order,
        chunks: wire_chunks,
        lazy_funcs,
        body_blob_len,
        zwc_mapped,
        zwc_members: zwc_members.iter().map(|m| m.as_bytes().to_vec()).collect(),
        sentinel: WIRE_SENTINEL,
    };
    let payload = rkyv::to_bytes::<RkyvError>(&bundle)
        .expect("in-memory rkyv serialization of WireBundle cannot fail");
    let wire_end = HEADER_LEN + payload.len();
    let body_blob_start = if body_blob.is_empty() {
        wire_end
    } else {
        align16(wire_end).expect("OSHB bundle size overflow")
    };

    let mut out = Vec::with_capacity(body_blob_start + body_blob.len());
    out.extend_from_slice(&BYTECODE_CACHE_MAGIC);
    out.extend_from_slice(&BYTECODE_CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&BYTECODE_SCHEMA_HASH.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    stamp.write_le(&mut out);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_LEN);
    out.extend_from_slice(&payload);
    if !body_blob.is_empty() {
        out.resize(body_blob_start, 0);
        out.extend_from_slice(&body_blob);
    }

    let checksum = fast_hash64(&out[24..]);
    out[16..24].copy_from_slice(&checksum.to_le_bytes());
    out
}

/// Reads a bounded private 16-byte-aligned snapshot of an `OSHB` bundle from `reader`.
///
/// Pre-sizes an [`AlignedVec`] from `size_hint` (clamped to `max_bytes`) and caps total bytes read
/// at `max_bytes + 1`, returning `Ok(None)` when the stream exceeds `max_bytes`. Because
/// `HEADER_LEN = 80` is a multiple of 16, `&snapshot[80..]` and the trailing `body_blob` are both
/// 16-byte aligned for direct zero-copy `rkyv::access`.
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

pub(super) fn validate_body_blob_bounds(
    bytes: &[u8],
    wire_end: usize,
    archived: &ArchivedWireBundle,
) -> Result<(usize, usize), BytecodeCodecError> {
    if archived.sentinel != WIRE_SENTINEL {
        return Err(BytecodeCodecError::TrailingBytes);
    }
    let body_blob_len = usize::try_from(archived.body_blob_len.to_native())
        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
    let (body_blob_start, expected_total) = if body_blob_len == 0 {
        (wire_end, wire_end)
    } else {
        let start = align16(wire_end).ok_or(BytecodeCodecError::InvalidArchive)?;
        if start > bytes.len() || bytes[wire_end..start].iter().any(|&b| b != 0) {
            return Err(BytecodeCodecError::InvalidArchive);
        }
        let total = start
            .checked_add(body_blob_len)
            .ok_or(BytecodeCodecError::InvalidArchive)?;
        (start, total)
    };
    if bytes.len() != expected_total {
        return Err(BytecodeCodecError::TrailingBytes);
    }
    Ok((body_blob_start, body_blob_len))
}

fn intern_bundle_symbols(archived: &ArchivedWireBundle, interner: &mut Interner) -> Vec<Symbol> {
    let sym_count = archived.symbols.len();
    let additional = sym_count.saturating_sub(interner.len());
    if additional > 0 {
        interner.reserve(additional);
    }
    let mut local_syms = Vec::with_capacity(sym_count);
    for sym_bytes in archived.symbols.iter() {
        local_syms.push(interner.intern(sym_bytes.as_slice()));
    }
    local_syms
}

/// Decodes and validates an `OSHB` v8 bundle from an `Arc<AlignedVec<16>>`, keeping pure top-level
/// function bodies deferred inside zero-copy [`osh_hir::LazyHirArchive`] handles.
///
/// # Errors
///
/// Returns [`BytecodeCodecError`] on header, schema, stamp, checksum, alignment, or structural
/// validation failure.
pub fn decode_bytecode_bundle_lazy(
    buf: Arc<AlignedVec<16>>,
    expected_stamp: Option<FileStamp>,
    source: &[u8],
    source_id: SourceId,
    interner: &mut Interner,
) -> Result<(FileStamp, Vec<CachedEntry>), BytecodeCodecError> {
    let bytes = buf.as_slice();
    let hdr = parse_and_verify_header(bytes, expected_stamp)?;
    let payload = &bytes[HEADER_LEN..hdr.wire_end];
    let archived = rkyv::access::<ArchivedWireBundle, RkyvError>(payload)
        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
    let (body_blob_start, body_blob_len) =
        validate_body_blob_bounds(bytes, hdr.wire_end, archived)?;

    let local_syms: Arc<[Symbol]> = intern_bundle_symbols(archived, interner).into();
    let entry_count = archived.order.len();
    let mut entries = Vec::with_capacity(entry_count);
    if entry_count > 0 {
        let shared_source = SmallBytes::from_slice(source);
        for entry_ref in archived.order.iter() {
            match entry_ref {
                ArchivedWireEntryRef::Chunk(idx) => {
                    let archived_chunk = archived
                        .chunks
                        .get(idx.to_native() as usize)
                        .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
                    let wire: WireChunk = rkyv::deserialize::<WireChunk, RkyvError>(archived_chunk)
                        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
                    entries.push(CachedEntry::Chunk(materialize_wire_chunk(
                        wire,
                        &local_syms,
                        source_id,
                        &shared_source,
                    )?));
                }
                ArchivedWireEntryRef::LazyFunc(idx) => {
                    let archived_group = archived
                        .lazy_funcs
                        .get(idx.to_native() as usize)
                        .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
                    let group = decode_lazy_func_group(
                        archived_group,
                        &buf,
                        body_blob_start,
                        body_blob_len,
                        &local_syms,
                        source_id,
                        &shared_source,
                        interner,
                    )?;
                    entries.push(CachedEntry::LazyFunc(group));
                }
            }
        }
    }
    Ok((hdr.stamp, entries))
}

/// Decodes and validates an `OSHB` v8 bytecode bundle into eager ready-to-execute [`CachedChunk`]
/// entries (used by `.zwc` loading and slice-based unit tests).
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
    let hdr = parse_and_verify_header(bytes, expected_stamp)?;
    let raw_payload = &bytes[HEADER_LEN..hdr.wire_end];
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
    let (body_blob_start, body_blob_len) =
        validate_body_blob_bounds(bytes, hdr.wire_end, archived)?;
    let body_blob = &bytes[body_blob_start..body_blob_start + body_blob_len];

    let local_syms = intern_bundle_symbols(archived, interner);
    let entry_count = archived.order.len();
    let mut chunks = Vec::with_capacity(entry_count);
    if entry_count > 0 {
        let shared_source = SmallBytes::from_slice(source);
        for entry_ref in archived.order.iter() {
            match entry_ref {
                ArchivedWireEntryRef::Chunk(idx) => {
                    let archived_chunk = archived
                        .chunks
                        .get(idx.to_native() as usize)
                        .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
                    let wire: WireChunk = rkyv::deserialize::<WireChunk, RkyvError>(archived_chunk)
                        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
                    chunks.push(materialize_wire_chunk(
                        wire,
                        &local_syms,
                        source_id,
                        &shared_source,
                    )?);
                }
                ArchivedWireEntryRef::LazyFunc(idx) => {
                    let archived_group = archived
                        .lazy_funcs
                        .get(idx.to_native() as usize)
                        .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
                    chunks.push(materialize_lazy_func_group(
                        archived_group,
                        body_blob,
                        &local_syms,
                        source_id,
                        &shared_source,
                    )?);
                }
            }
        }
    }
    Ok((hdr.stamp, chunks))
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

    let func_line_base = wire.unit.func_line_base;
    let loop_slots = alloc_loop_slots(wire.loop_meta.len());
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
        loop_slots,
        func_id: None,
        hotness_threshold: DEFAULT_HOTNESS_THRESHOLD,
        func_line_base,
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
