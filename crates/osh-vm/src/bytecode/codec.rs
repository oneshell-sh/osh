//! Binary `OSHB` bytecode bundle encoder and decoder for file-backed `bc-v1` and `.zwc` caches.
//!
//! Persists compiled [`BytecodeChunk`] sequences (flat [`crate::bytecode::Op`] stream, delta-encoded `pc_lines`,
//! static `unwind` table, `debug_hooks`, `redir_lists`, `loop_meta`, and verified [`osh_hir::HirUnit`]
//! arenas) alongside a 48-byte [`FileStamp`] and a single deduplicated local symbol table so
//! cache hits bypass lexing, parsing, HIR verification, and bytecode compilation altogether.

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use osh_core::{Interner, SmallBytes, SourceId, SyntaxOptions};
use osh_hir::{
    CodecError, HirDecoder, HirEncoder, RedirId, StmtId, pack_syntax_options, unpack_syntax_options,
};
use osh_sys::FileMeta;
use smallvec::SmallVec;

use crate::bytecode::codec_ops::{decode_op, encode_op, validate_decoded_chunk};
use crate::bytecode::{
    BytecodeChunk, DEFAULT_HOTNESS_THRESHOLD, DebugHook, LoopMeta, NEXT_CHUNK_ID, UnwindEntry,
    UnwindKind,
};

/// Four-byte file magic identifying a compiled `osh` bytecode bundle (`.oshbc` / `.zwc`).
pub const BYTECODE_CACHE_MAGIC: [u8; 4] = *b"OSHB";

/// Binary schema version embedded in both the bundle header and cache keys.
///
/// Bump whenever [`BytecodeChunk`], [`crate::bytecode::Op`], or [`osh_hir::HirUnit`] layout changes.
pub const BYTECODE_CACHE_VERSION: u32 = 1;

/// Fixed 64-byte header size: `magic(4) + version(4) + checksum(8) + FileStamp(48)`.
const HEADER_LEN: usize = 64;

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
    StampMismatch,
    ChecksumMismatch,
    TrailingBytes,
    InvalidOpTag,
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
            Self::StampMismatch => f.write_str("OSHB file stamp does not match current file"),
            Self::ChecksumMismatch => f.write_str("OSHB payload checksum mismatch"),
            Self::TrailingBytes => f.write_str("unexpected trailing bytes in OSHB bundle"),
            Self::InvalidOpTag => f.write_str("unknown VM opcode tag in OSHB bundle"),
            Self::InvalidChunkIndex => {
                f.write_str("out-of-bounds index inside OSHB bytecode chunk")
            }
            Self::Hir(err) => write!(f, "HIR payload error: {err}"),
        }
    }
}

impl Error for BytecodeCodecError {}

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

/// Validates the header, version, and payload checksum of an `OSHB` artifact (used by `zcompile -t`).
///
/// # Errors
///
/// Returns [`BytecodeCodecError`] if the buffer is truncated, has bad magic/version, or fails checksum.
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
    let expected_csum = u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8]));
    if fast_hash64(&bytes[16..]) != expected_csum {
        return Err(BytecodeCodecError::ChecksumMismatch);
    }
    Ok(FileStamp::read_le(&bytes[16..HEADER_LEN]))
}

/// Encodes a slice of compiled [`CachedChunkRef`] entries and their [`FileStamp`] into `OSHB`.
#[must_use]
pub fn encode_bytecode_bundle(
    stamp: FileStamp,
    chunks: &[CachedChunkRef<'_>],
    interner: &Interner,
) -> Vec<u8> {
    let mut enc = HirEncoder::new();
    enc.write_var_usize(chunks.len());
    for entry in chunks {
        encode_cached_chunk(&mut enc, *entry);
    }

    let mut out = Vec::with_capacity(HEADER_LEN + 256);
    out.extend_from_slice(&BYTECODE_CACHE_MAGIC);
    out.extend_from_slice(&BYTECODE_CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    stamp.write_le(&mut out);
    enc.write_symbol_table_and_body(&mut out, interner);

    let checksum = fast_hash64(&out[16..]);
    out[8..16].copy_from_slice(&checksum.to_le_bytes());
    out
}

/// Decodes and validates an `OSHB` bytecode bundle into ready-to-execute [`CachedChunk`] entries.
///
/// When `expected_stamp` is `Some`, a stamp mismatch is rejected immediately at byte 64 before
/// checksumming, symbol interning, or chunk allocation.
///
/// # Errors
///
/// Returns [`BytecodeCodecError`] on header, stamp, checksum, or structural validation failure.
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
    let stamp = FileStamp::read_le(&bytes[16..HEADER_LEN]);
    if let Some(expected) = expected_stamp
        && stamp != expected
    {
        return Err(BytecodeCodecError::StampMismatch);
    }
    let expected_csum = u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8]));
    if fast_hash64(&bytes[16..]) != expected_csum {
        return Err(BytecodeCodecError::ChecksumMismatch);
    }

    let mut dec = HirDecoder::from_symbol_table(&bytes[HEADER_LEN..], source_id, interner)?;
    let chunk_count = dec.read_var_usize()?;
    let cap = dec.checked_count(chunk_count)?;
    let mut chunks = Vec::with_capacity(cap);
    if chunk_count > 0 {
        let shared_source = SmallBytes::from_slice(source);
        for _ in 0..chunk_count {
            chunks.push(decode_cached_chunk(&mut dec, &shared_source)?);
        }
    }
    if dec.remaining() != 0 {
        return Err(BytecodeCodecError::TrailingBytes);
    }
    Ok((stamp, chunks))
}

fn encode_cached_chunk(enc: &mut HirEncoder, entry: CachedChunkRef<'_>) {
    enc.write_var_u32(entry.start_byte);
    enc.write_var_u32(entry.end_byte);
    enc.write_bytes(&pack_syntax_options(entry.syntax_opts));
    enc.write_u64_le(entry.alias_fingerprint);
    enc.write_u64_le(entry.disabled_reswords_fp);

    let chunk = entry.chunk;
    enc.write_hir_unit(&chunk.unit);

    enc.write_var_usize(chunk.ops.len());
    for &op in &chunk.ops {
        encode_op(enc, op);
    }

    enc.write_var_usize(chunk.pc_lines.len());
    let mut prev_line = 0i64;
    for &line in &chunk.pc_lines {
        let cur = i64::from(line);
        enc.write_zigzag_i64(cur - prev_line);
        prev_line = cur;
    }

    enc.write_var_usize(chunk.debug_hooks.len());
    for &hook in &chunk.debug_hooks {
        enc.write_var_u32(hook.stmt.0);
        enc.write_var_u32(hook.start_pc);
        enc.write_var_u32(hook.end_pc);
        enc.write_var_u32(hook.lineno);
    }

    enc.write_var_usize(chunk.unwind.len());
    for &u in &chunk.unwind {
        enc.write_var_u32(u.start_pc);
        enc.write_var_u32(u.end_pc);
        match u.kind {
            UnwindKind::RestoreRedir => enc.write_u8(0),
            UnwindKind::PopScope => enc.write_u8(1),
            UnwindKind::PopCase => enc.write_u8(2),
            UnwindKind::RunAlways {
                always_pc,
                after_pc,
            } => {
                enc.write_u8(3);
                enc.write_var_u32(always_pc);
                enc.write_var_u32(after_pc);
            }
            UnwindKind::LeaveSuppressErr => enc.write_u8(4),
        }
    }

    enc.write_var_usize(chunk.redir_lists.len());
    for list in &chunk.redir_lists {
        enc.write_var_usize(list.len());
        for &r in list {
            enc.write_var_u32(r.0);
        }
    }

    enc.write_var_usize(chunk.loop_meta.len());
    for &lm in &chunk.loop_meta {
        enc.write_var_u32(lm.stmt_id.0);
        enc.write_var_u32(lm.cond_pc);
        enc.write_var_u32(lm.exit_pc);
    }
    enc.write_var_u32(chunk.loop_count);
}

fn decode_cached_chunk(
    dec: &mut HirDecoder<'_>,
    shared_source: &SmallBytes,
) -> Result<CachedChunk, BytecodeCodecError> {
    let start_byte = dec.read_var_u32()?;
    let end_byte = dec.read_var_u32()?;
    let raw_opts = dec.read_slice(4)?;
    let syntax_opts = unpack_syntax_options([raw_opts[0], raw_opts[1], raw_opts[2], raw_opts[3]])?;
    let alias_fingerprint = dec.read_u64_le()?;
    let disabled_reswords_fp = dec.read_u64_le()?;

    let unit = Arc::new(dec.read_hir_unit_shared(shared_source, start_byte, end_byte)?);

    let ops_len = dec.read_var_usize()?;
    let mut ops = Vec::with_capacity(dec.checked_count(ops_len)?);
    for _ in 0..ops_len {
        ops.push(decode_op(dec)?);
    }

    let lines_len = dec.read_var_usize()?;
    let mut pc_lines = Vec::with_capacity(dec.checked_count(lines_len)?);
    let mut prev_line = 0i64;
    for _ in 0..lines_len {
        let delta = dec.read_zigzag_i64()?;
        let cur = prev_line
            .checked_add(delta)
            .ok_or(BytecodeCodecError::InvalidChunkIndex)?;
        let line = u32::try_from(cur).map_err(|_| BytecodeCodecError::InvalidChunkIndex)?;
        pc_lines.push(line);
        prev_line = cur;
    }

    let hooks_len = dec.read_var_usize()?;
    let mut debug_hooks = Vec::with_capacity(dec.checked_count(hooks_len)?);
    for _ in 0..hooks_len {
        debug_hooks.push(DebugHook {
            stmt: StmtId(dec.read_var_u32()?),
            start_pc: dec.read_var_u32()?,
            end_pc: dec.read_var_u32()?,
            lineno: dec.read_var_u32()?,
        });
    }

    let unwind_len = dec.read_var_usize()?;
    let mut unwind = Vec::with_capacity(dec.checked_count(unwind_len)?);
    for _ in 0..unwind_len {
        let start_pc = dec.read_var_u32()?;
        let end_pc = dec.read_var_u32()?;
        let kind = match dec.read_u8()? {
            0 => UnwindKind::RestoreRedir,
            1 => UnwindKind::PopScope,
            2 => UnwindKind::PopCase,
            3 => UnwindKind::RunAlways {
                always_pc: dec.read_var_u32()?,
                after_pc: dec.read_var_u32()?,
            },
            4 => UnwindKind::LeaveSuppressErr,
            _ => return Err(BytecodeCodecError::InvalidOpTag),
        };
        unwind.push(UnwindEntry {
            start_pc,
            end_pc,
            kind,
        });
    }

    let redir_lists_len = dec.read_var_usize()?;
    let mut redir_lists = Vec::with_capacity(dec.checked_count(redir_lists_len)?);
    for _ in 0..redir_lists_len {
        let n = dec.read_var_usize()?;
        let mut list = SmallVec::with_capacity(dec.checked_count(n)?);
        for _ in 0..n {
            list.push(RedirId(dec.read_var_u32()?));
        }
        redir_lists.push(list);
    }

    let loop_meta_len = dec.read_var_usize()?;
    let mut loop_meta = Vec::with_capacity(dec.checked_count(loop_meta_len)?);
    for _ in 0..loop_meta_len {
        loop_meta.push(LoopMeta {
            stmt_id: StmtId(dec.read_var_u32()?),
            cond_pc: dec.read_var_u32()?,
            exit_pc: dec.read_var_u32()?,
        });
    }
    let loop_count = dec.read_var_u32()?;

    let chunk = BytecodeChunk {
        chunk_id: NEXT_CHUNK_ID.fetch_add(1, Ordering::Relaxed),
        unit,
        ops,
        pc_lines,
        debug_hooks,
        unwind,
        redir_lists,
        loop_meta,
        loop_count,
        func_id: None,
        hotness_threshold: DEFAULT_HOTNESS_THRESHOLD,
    };
    validate_decoded_chunk(&chunk)?;

    Ok(CachedChunk {
        start_byte,
        end_byte,
        syntax_opts,
        alias_fingerprint,
        disabled_reswords_fp,
        chunk: Arc::new(chunk),
    })
}
