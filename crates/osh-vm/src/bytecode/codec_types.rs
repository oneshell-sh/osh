//! Shared bytecode bundle metadata, error, and deferred-source types for `OSHB` codecs.

use std::error::Error;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use osh_core::{SmallBytes, SyntaxOptions, fast_hash64};
use osh_hir::{CodecError, HirUnit, Stmt};
use osh_sys::FileMeta;

use crate::bytecode::BytecodeChunk;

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

    pub(super) fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.dev.to_le_bytes());
        out.extend_from_slice(&self.ino.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.mtime_sec.to_le_bytes());
        out.extend_from_slice(&self.mtime_nsec.to_le_bytes());
        out.extend_from_slice(&self.content_hash.to_le_bytes());
    }

    pub(super) fn read_le(slice: &[u8]) -> Self {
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

/// Source input backing for lazy bundle decoding.
#[derive(Copy, Clone, Debug)]
pub enum BundleSource<'a> {
    /// Already-loaded script source bytes.
    Bytes(&'a [u8]),
    /// Deferred on-disk source file validated against `size` and read only when needed.
    DeferredFile { path: &'a [u8], size: u64 },
}

pub(super) enum LazyGroupSource<'a> {
    Inline(&'a SmallBytes),
    DeferredFile { path: &'a SmallBytes, size: u64 },
}

pub(super) struct DeferredSourceReader<'a> {
    path: &'a [u8],
    expected_size: u64,
    file: Option<Result<std::fs::File, ()>>,
}

impl<'a> DeferredSourceReader<'a> {
    pub(super) const fn new(path: &'a [u8], expected_size: u64) -> Self {
        Self {
            path,
            expected_size,
            file: None,
        }
    }

    pub(super) fn read_slice(&mut self, start: u32, end: u32) -> Option<SmallBytes> {
        let len = end.checked_sub(start)? as usize;
        if len == 0 {
            return Some(SmallBytes::empty());
        }
        let file = self
            .file
            .get_or_insert_with(|| {
                #[cfg(unix)]
                let os_path = Path::new(
                    <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(self.path),
                );
                #[cfg(not(unix))]
                let os_path = Path::new(std::str::from_utf8(self.path).map_err(|_| ())?);
                let f = std::fs::File::open(os_path).map_err(|_| ())?;
                if f.metadata().map_err(|_| ())?.len() != self.expected_size {
                    return Err(());
                }
                Ok(f)
            })
            .as_mut()
            .ok()?;
        file.seek(SeekFrom::Start(u64::from(start))).ok()?;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf).ok()?;
        Some(SmallBytes::from(buf))
    }
}

pub(super) fn resolve_chunk_source(
    source: &LazyGroupSource<'_>,
    reader: &mut Option<DeferredSourceReader<'_>>,
    unit: &HirUnit,
    has_source: bool,
    start_byte: u32,
    end_byte: u32,
) -> Result<Option<SmallBytes>, CodecError> {
    if !has_source {
        return Ok(None);
    }
    match *source {
        LazyGroupSource::Inline(shared) => shared
            .try_slice(start_byte as usize..end_byte as usize)
            .map(Some)
            .ok_or(CodecError::InvalidSourceRange),
        LazyGroupSource::DeferredFile { size, .. } => {
            if start_byte > end_byte || u64::from(end_byte) > size {
                return Err(CodecError::InvalidSourceRange);
            }
            let needs_src = unit
                .stmts
                .iter()
                .any(|(s, _)| matches!(s, Stmt::FuncDef { .. }));
            if !needs_src {
                return Ok(None);
            }
            Ok(reader
                .as_mut()
                .and_then(|r| r.read_slice(start_byte, end_byte)))
        }
    }
}
