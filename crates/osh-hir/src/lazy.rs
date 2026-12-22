//! Lazy 16-byte-aligned `rkyv` archive handle for deferred [`HirUnit`] deserialization.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use osh_core::policy::ArchivedDialectId;
use osh_core::{DialectId, SmallBytes, SourceId, Symbol};
use rkyv::rancor::Error as RkyvError;
use rkyv::util::AlignedVec;
use smallvec::SmallVec;

use crate::codec::{
    CodecError, SymbolRemapper, finalize_decoded_hir_unit_with_source, remap_hir_unit_for_archive,
};
use crate::ids::StmtId;
use crate::stmt::{ArchivedHirUnit, HirUnit};
use crate::verify::verify_hir;

#[inline]
const fn archived_dialect_matches(archived: ArchivedDialectId, expected: DialectId) -> bool {
    matches!(
        (archived, expected),
        (ArchivedDialectId::Zsh, DialectId::Zsh)
            | (ArchivedDialectId::Posix, DialectId::Posix)
            | (ArchivedDialectId::Bash, DialectId::Bash)
    )
}

/// 16-byte-aligned read-only byte backing for zero-copy `rkyv` bundle archives.
pub trait AlignedBytes: Send + Sync + std::fmt::Debug {
    /// Returns the contiguous 16-byte-aligned byte slice.
    fn as_bytes(&self) -> &[u8];
}

impl AlignedBytes for AlignedVec<16> {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        self.as_slice()
    }
}

/// Source backing for a [`LazyHirArchive`], materialized only if the function body is decoded.
#[derive(Clone, Debug, Default)]
pub enum LazySource {
    /// No source slice is attached.
    #[default]
    None,
    /// In-memory source slice retained from the parent script buffer.
    Inline(SmallBytes),
    /// Byte slice read lazily from `path` on first decode (only when file size matches).
    FileSlice {
        path: SmallBytes,
        start: u32,
        end: u32,
        expected_size: u64,
    },
}

impl LazySource {
    /// Materializes the source slice on demand, returning `None` if absent or unreadable.
    #[must_use]
    pub fn materialize(&self) -> Option<SmallBytes> {
        match self {
            Self::None => None,
            Self::Inline(bytes) => Some(bytes.clone()),
            Self::FileSlice {
                path,
                start,
                end,
                expected_size,
            } => read_file_slice(path.as_bytes(), *start, *end, *expected_size),
        }
    }
}

fn read_file_slice(path: &[u8], start: u32, end: u32, expected_size: u64) -> Option<SmallBytes> {
    let len = end.checked_sub(start)? as usize;
    #[cfg(unix)]
    let os_path = Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path));
    #[cfg(not(unix))]
    let os_path = Path::new(std::str::from_utf8(path).ok()?);
    let mut file = std::fs::File::open(os_path).ok()?;
    if file.metadata().ok()?.len() != expected_size {
        return None;
    }
    if len == 0 {
        return Some(SmallBytes::empty());
    }
    file.seek(SeekFrom::Start(u64::from(start))).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(SmallBytes::from(buf))
}

/// Per-bundle shared backing and metadata referenced by every [`LazyHirArchive`] in one bundle.
#[derive(Debug)]
pub struct LazyArchiveContext {
    pub buf: Arc<dyn AlignedBytes>,
    pub sym_map: Arc<[Symbol]>,
    pub source_id: SourceId,
    pub expected_dialect: DialectId,
    pub deferred_source: Option<(SmallBytes, u64)>,
}

/// Compact source reference stored inside each [`LazyHirArchive`].
#[derive(Clone, Debug, Default)]
enum LazySourceRef {
    #[default]
    None,
    Inline(SmallBytes),
    ContextFileSlice {
        start: u32,
        end: u32,
    },
    FileSlice {
        path: SmallBytes,
        start: u32,
        end: u32,
        expected_size: u64,
    },
}

impl LazySourceRef {
    fn materialize(&self, ctx: &LazyArchiveContext) -> Option<SmallBytes> {
        match self {
            Self::None => None,
            Self::Inline(bytes) => Some(bytes.clone()),
            Self::ContextFileSlice { start, end } => {
                let (path, expected_size) = ctx.deferred_source.as_ref()?;
                read_file_slice(path.as_bytes(), *start, *end, *expected_size)
            }
            Self::FileSlice {
                path,
                start,
                end,
                expected_size,
            } => read_file_slice(path.as_bytes(), *start, *end, *expected_size),
        }
    }
}

/// Lazily deserialized [`HirUnit`] backed by a 16-byte-aligned slice inside a shared bundle buffer.
///
/// Uncalled functions keep only this lightweight handle and pay zero heap [`HirUnit`] arena
/// allocation until first accessed via [`Self::try_get`].
#[derive(Debug)]
pub struct LazyHirArchive {
    ctx: Arc<LazyArchiveContext>,
    offset: usize,
    len: usize,
    expected_roots: SmallVec<[StmtId; 1]>,
    source: LazySourceRef,
    body_checksum: Option<u64>,
    decoded: OnceLock<Result<Arc<HirUnit>, CodecError>>,
}

impl LazyHirArchive {
    /// Constructs a bounds- and alignment-checked lazy archive handle.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::InvalidSourceRange`] if the backing pointer or `offset` is not
    /// 16-byte aligned, `len == 0`, or `offset + len` exceeds `buf.as_bytes().len()`.
    #[allow(
        clippy::too_many_arguments,
        reason = "lazy archive handle carries buffer slice, expected dialect/roots, and symbol map"
    )]
    pub fn new(
        buf: Arc<dyn AlignedBytes>,
        offset: usize,
        len: usize,
        source_id: SourceId,
        expected_dialect: DialectId,
        expected_roots: impl IntoIterator<Item = StmtId>,
        sym_map: Arc<[Symbol]>,
        source: Option<SmallBytes>,
    ) -> Result<Self, CodecError> {
        let ctx = Arc::new(LazyArchiveContext {
            buf,
            sym_map,
            source_id,
            expected_dialect,
            deferred_source: None,
        });
        let mut archive = Self::new_shared(ctx, offset, len, expected_roots, None)?;
        if let Some(bytes) = source {
            archive.source = LazySourceRef::Inline(bytes);
        }
        Ok(archive)
    }

    /// Constructs a lazy archive handle sharing a bundle-wide [`LazyArchiveContext`].
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::InvalidSourceRange`] if the backing pointer or `offset` is not
    /// 16-byte aligned, `len == 0`, or `offset + len` exceeds `ctx.buf.as_bytes().len()`.
    pub fn new_shared(
        ctx: Arc<LazyArchiveContext>,
        offset: usize,
        len: usize,
        expected_roots: impl IntoIterator<Item = StmtId>,
        context_file_range: Option<(u32, u32)>,
    ) -> Result<Self, CodecError> {
        let bytes = ctx.buf.as_bytes();
        if !(bytes.as_ptr() as usize).is_multiple_of(16)
            || !offset.is_multiple_of(16)
            || len == 0
            || offset.checked_add(len).is_none_or(|end| end > bytes.len())
        {
            return Err(CodecError::InvalidSourceRange);
        }
        let source = match context_file_range {
            Some((start, end)) => LazySourceRef::ContextFileSlice { start, end },
            None => LazySourceRef::None,
        };
        Ok(Self {
            ctx,
            offset,
            len,
            expected_roots: expected_roots.into_iter().collect(),
            source,
            body_checksum: None,
            decoded: OnceLock::new(),
        })
    }

    /// Replaces the archive's deferred source backing (e.g. with [`LazySource::FileSlice`]).
    #[inline]
    #[must_use]
    pub fn with_lazy_source(mut self, source: LazySource) -> Self {
        self.source = match source {
            LazySource::None => LazySourceRef::None,
            LazySource::Inline(bytes) => LazySourceRef::Inline(bytes),
            LazySource::FileSlice {
                path,
                start,
                end,
                expected_size,
            } => LazySourceRef::FileSlice {
                path,
                start,
                end,
                expected_size,
            },
        };
        self
    }

    /// Attaches an expected 64-bit `fast_hash64` checksum verified before decoding the body.
    #[inline]
    #[must_use]
    pub const fn with_body_checksum(mut self, checksum: u64) -> Self {
        self.body_checksum = Some(checksum);
        self
    }

    /// Validates the archived [`HirUnit`] header in-place without deserializing or heap-allocating.
    ///
    /// Verifies `rkyv` bytecheck invariants, matching [`DialectId`], and that both the unit root
    /// and every expected function body root are in bounds of `archived.stmts`.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::InvalidArchive`] if archive validation, dialect check, or root bounds
    /// check fails.
    pub fn validate_archived_header(&self) -> Result<(), CodecError> {
        let slice = &self.ctx.buf.as_bytes()[self.offset..self.offset + self.len];
        if let Some(expected) = self.body_checksum
            && osh_core::fast_hash64(slice) != expected
        {
            return Err(CodecError::InvalidArchive);
        }
        let archived = rkyv::access::<ArchivedHirUnit, RkyvError>(slice)
            .map_err(|_| CodecError::InvalidArchive)?;
        if !archived_dialect_matches(archived.dialect, self.ctx.expected_dialect) {
            return Err(CodecError::InvalidArchive);
        }
        let stmt_count = archived.stmts.len();
        if (archived.root.0.to_native() as usize) >= stmt_count {
            return Err(CodecError::InvalidArchive);
        }
        for &root in &self.expected_roots {
            if (root.0 as usize) >= stmt_count {
                return Err(CodecError::InvalidArchive);
            }
        }
        Ok(())
    }

    /// Returns `true` if the archived [`HirUnit`] has already been deserialized into memory.
    #[inline]
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.decoded.get().is_some_and(Result::is_ok)
    }

    /// Returns the materialized [`HirUnit`], decoding and verifying it once on first call.
    ///
    /// Fast path is a single atomic `OnceLock::get()` load. Any decode or verification failure
    /// is cached and returned as [`Err`] rather than silently fabricating an empty [`HirUnit`].
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] if validation, deserialization, symbol finalization, dialect/root
    /// checks, or HIR verification fail.
    #[inline]
    pub fn try_get(&self) -> Result<&Arc<HirUnit>, CodecError> {
        if let Some(res) = self.decoded.get() {
            return res.as_ref().map_err(|&e| e);
        }
        self.try_get_slow()
    }

    #[cold]
    fn try_get_slow(&self) -> Result<&Arc<HirUnit>, CodecError> {
        self.decoded
            .get_or_init(|| self.decode_now())
            .as_ref()
            .map_err(|&e| e)
    }

    /// Decodes, finalizes, and structurally verifies the archived [`HirUnit`].
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] if `rkyv` validation/deserialization, dialect/root checks,
    /// symbol/FD finalization, or HIR verification fails.
    pub fn decode_now(&self) -> Result<Arc<HirUnit>, CodecError> {
        let slice = &self.ctx.buf.as_bytes()[self.offset..self.offset + self.len];
        if let Some(expected) = self.body_checksum
            && osh_core::fast_hash64(slice) != expected
        {
            return Err(CodecError::InvalidArchive);
        }
        let archived = rkyv::access::<ArchivedHirUnit, RkyvError>(slice)
            .map_err(|_| CodecError::InvalidArchive)?;
        if !archived_dialect_matches(archived.dialect, self.ctx.expected_dialect) {
            return Err(CodecError::InvalidArchive);
        }
        let mut unit: HirUnit = rkyv::deserialize::<HirUnit, RkyvError>(archived)
            .map_err(|_| CodecError::InvalidArchive)?;
        if unit.dialect != self.ctx.expected_dialect {
            return Err(CodecError::InvalidArchive);
        }
        for &root in &self.expected_roots {
            if unit.stmt(root).is_none() {
                return Err(CodecError::InvalidArchive);
            }
        }
        finalize_decoded_hir_unit_with_source(
            &mut unit,
            &self.ctx.sym_map,
            self.ctx.source_id,
            self.source.materialize(&self.ctx),
        )?;
        verify_hir(&unit).map_err(|_| CodecError::InvalidArchive)?;
        Ok(Arc::new(unit))
    }
}

/// Remaps symbols, strips `unit.source`, and serializes `unit` into a standalone
/// 16-byte-aligned `rkyv` archive buffer.
///
/// Returns `(aligned_bytes, had_source)`.
#[must_use]
pub fn encode_hir_unit_aligned(
    unit: &HirUnit,
    remapper: &mut SymbolRemapper,
) -> (AlignedVec<16>, bool) {
    let (remapped, has_source) = remap_hir_unit_for_archive(unit, remapper);
    let bytes = rkyv::to_bytes::<RkyvError>(&remapped)
        .expect("in-memory rkyv serialization of HirUnit cannot fail");
    (bytes, has_source)
}

#[cfg(test)]
mod tests {
    use osh_core::{Interner, Span};
    use smallvec::smallvec;

    use super::*;
    use crate::stmt::{SimpleCmd, Stmt};
    use crate::word::{ParamExpand, WordExpr, WordPart};

    #[test]
    fn lazy_archive_defers_deserialization_and_remaps_symbols() {
        let mut interner1 = Interner::new();
        let sym_x1 = interner1.intern_str("lazy_var");
        let span = Span::new(SourceId(1), 0, 14);
        let mut unit = HirUnit::new(DialectId::Zsh);
        unit.source = Some(SmallBytes::from("echo $lazy_var"));
        let cmd = unit.alloc_word(WordExpr::literal("echo", false), span);
        let arg = unit.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::Param(Box::new(ParamExpand::named(sym_x1)))],
                concat_override: None,
            },
            span,
        );
        let root = unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: vec![],
                args: smallvec![cmd, arg],
                redirs: smallvec![],
            }),
            span,
        );
        unit.set_root(root);

        let mut remapper = SymbolRemapper::new();
        let (encoded, has_source) = encode_hir_unit_aligned(&unit, &mut remapper);
        assert!(has_source);
        let sym_table = remapper.into_table(&interner1);

        let mut interner2 = Interner::new();
        let _ = interner2.intern_str("shift_0");
        let _ = interner2.intern_str("shift_1");
        let sym_map: Arc<[Symbol]> = sym_table
            .iter()
            .map(|b| interner2.intern(b))
            .collect::<Vec<_>>()
            .into();

        // Place archive at a non-zero 16-byte-aligned offset inside a larger AlignedVec.
        let mut buf = AlignedVec::<16>::new();
        buf.extend_from_slice(&[0u8; 32]);
        buf.extend_from_slice(&encoded);
        let lazy = LazyHirArchive::new(
            Arc::new(buf),
            32,
            encoded.len(),
            SourceId(42),
            DialectId::Zsh,
            [root],
            sym_map,
            Some(SmallBytes::from("echo $lazy_var")),
        )
        .unwrap();

        assert!(!lazy.is_loaded());
        assert_eq!(lazy.validate_archived_header(), Ok(()));
        assert!(!lazy.is_loaded(), "header validation must not deserialize");
        let decoded = lazy.try_get().unwrap();
        assert!(lazy.is_loaded());
        assert_eq!(decoded.stmts[0].1.source, SourceId(42));
        assert_eq!(
            decoded.source.as_ref().map(SmallBytes::as_bytes),
            Some(b"echo $lazy_var".as_slice())
        );
        // Second call hits OnceLock fast path and returns the identical Arc.
        assert!(Arc::ptr_eq(decoded, lazy.try_get().unwrap()));
    }

    #[test]
    fn lazy_archive_rejects_misaligned_empty_or_oob_slices() {
        let mut buf = AlignedVec::<16>::new();
        buf.extend_from_slice(&[0u8; 32]);
        let buf: Arc<dyn super::AlignedBytes> = Arc::new(buf);
        let syms: Arc<[Symbol]> = Vec::new().into();

        assert_eq!(
            LazyHirArchive::new(
                Arc::clone(&buf),
                8,
                16,
                SourceId(0),
                DialectId::Zsh,
                [],
                Arc::clone(&syms),
                None
            )
            .unwrap_err(),
            CodecError::InvalidSourceRange
        );
        assert_eq!(
            LazyHirArchive::new(
                Arc::clone(&buf),
                0,
                0,
                SourceId(0),
                DialectId::Zsh,
                [],
                Arc::clone(&syms),
                None
            )
            .unwrap_err(),
            CodecError::InvalidSourceRange
        );
        assert_eq!(
            LazyHirArchive::new(
                Arc::clone(&buf),
                16,
                32,
                SourceId(0),
                DialectId::Zsh,
                [],
                Arc::clone(&syms),
                None
            )
            .unwrap_err(),
            CodecError::InvalidSourceRange
        );
    }

    #[test]
    fn lazy_archive_try_get_and_header_validation_reject_corrupt_oob_and_dialect_mismatch() {
        // 1. Corrupt bytes: never fabricate an empty HirUnit.
        let mut corrupt = AlignedVec::<16>::new();
        corrupt.extend_from_slice(&[0xFFu8; 64]);
        let lazy_bad = LazyHirArchive::new(
            Arc::new(corrupt),
            0,
            64,
            SourceId(1),
            DialectId::Zsh,
            [StmtId(0)],
            Vec::new().into(),
            None,
        )
        .unwrap();
        assert_eq!(
            lazy_bad.validate_archived_header(),
            Err(CodecError::InvalidArchive)
        );
        assert_eq!(lazy_bad.try_get().unwrap_err(), CodecError::InvalidArchive);
        assert!(!lazy_bad.is_loaded());
        assert_eq!(lazy_bad.try_get().unwrap_err(), CodecError::InvalidArchive);

        // 2. Valid archived Zsh unit with 1 statement: reject OOB expected root and Bash dialect.
        let interner = Interner::new();
        let mut unit = HirUnit::new(DialectId::Zsh);
        let sp = Span::new(SourceId(0), 0, 1);
        let root = unit.alloc_stmt(Stmt::Empty, sp);
        unit.set_root(root);
        let mut remapper = SymbolRemapper::new();
        let (encoded, _) = encode_hir_unit_aligned(&unit, &mut remapper);
        let _ = remapper.into_table(&interner);
        let buf_len = encoded.len();
        let expected_csum = osh_core::fast_hash64(&encoded);
        let buf: Arc<dyn super::AlignedBytes> = Arc::new(encoded);
        let syms: Arc<[Symbol]> = Vec::new().into();

        let oob = LazyHirArchive::new(
            Arc::clone(&buf),
            0,
            buf_len,
            SourceId(0),
            DialectId::Zsh,
            [StmtId(99)],
            Arc::clone(&syms),
            None,
        )
        .unwrap();
        assert_eq!(
            oob.validate_archived_header(),
            Err(CodecError::InvalidArchive)
        );
        assert_eq!(oob.try_get().unwrap_err(), CodecError::InvalidArchive);

        let wrong_dialect = LazyHirArchive::new(
            Arc::clone(&buf),
            0,
            buf_len,
            SourceId(0),
            DialectId::Bash,
            [root],
            syms,
            None,
        )
        .unwrap();
        assert_eq!(
            wrong_dialect.validate_archived_header(),
            Err(CodecError::InvalidArchive)
        );
        assert_eq!(
            wrong_dialect.try_get().unwrap_err(),
            CodecError::InvalidArchive
        );

        // 3. Per-body checksum passes on intact bytes and rejects a 1-bit flip on first decode.
        let mut flipped = buf.as_bytes().to_vec();
        let mid = flipped.len() / 2;
        flipped[mid] ^= 0x01;
        let mut flipped_aligned = AlignedVec::<16>::with_capacity(flipped.len());
        flipped_aligned.extend_from_slice(&flipped);
        let ok_csum = LazyHirArchive::new(
            Arc::clone(&buf),
            0,
            buf_len,
            SourceId(0),
            DialectId::Zsh,
            [root],
            Vec::new().into(),
            None,
        )
        .unwrap()
        .with_body_checksum(expected_csum);
        assert!(ok_csum.try_get().is_ok());

        let bad_csum = LazyHirArchive::new(
            Arc::new(flipped_aligned),
            0,
            flipped.len(),
            SourceId(0),
            DialectId::Zsh,
            [root],
            Vec::new().into(),
            None,
        )
        .unwrap()
        .with_body_checksum(expected_csum);
        assert_eq!(
            bad_csum.validate_archived_header(),
            Err(CodecError::InvalidArchive)
        );
        assert_eq!(bad_csum.try_get().unwrap_err(), CodecError::InvalidArchive);
    }

    #[test]
    fn lazy_source_file_slice_reads_exact_range_and_handles_drift() {
        let dir = std::env::temp_dir().join(format!(
            "osh-lazy-src-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("script.zsh");
        let full = b"line1\nline2\necho $lazy_var\nline4\n";
        std::fs::write(&path, full).unwrap();
        let start = 12u32;
        let end = 26u32;
        let path_sb = SmallBytes::from_slice(path.to_string_lossy().as_bytes());

        let mut unit = HirUnit::new(DialectId::Zsh);
        let sp = Span::new(SourceId(0), start, end);
        unit.source_byte_base = start;
        unit.source_line_base = 3;
        unit.source = Some(SmallBytes::from_slice(&full[start as usize..end as usize]));
        let root = unit.alloc_stmt(Stmt::Empty, sp);
        unit.set_root(root);

        let mut remapper = SymbolRemapper::new();
        let (encoded, has_source) = encode_hir_unit_aligned(&unit, &mut remapper);
        assert!(has_source);
        let buf: Arc<dyn super::AlignedBytes> = Arc::new(encoded);

        let ok = LazyHirArchive::new(
            Arc::clone(&buf),
            0,
            buf.as_bytes().len(),
            SourceId(7),
            DialectId::Zsh,
            [root],
            Vec::new().into(),
            None,
        )
        .unwrap()
        .with_lazy_source(LazySource::FileSlice {
            path: path_sb.clone(),
            start,
            end,
            expected_size: full.len() as u64,
        });
        let decoded = ok.try_get().unwrap();
        assert_eq!(decoded.source_slice(sp), Some(&b"echo $lazy_var"[..]));
        assert_eq!(decoded.file_line_at_offset(start), Some(3));

        // Size mismatch returns None gracefully without failing decode.
        let bad_size = LazyHirArchive::new(
            Arc::clone(&buf),
            0,
            buf.as_bytes().len(),
            SourceId(7),
            DialectId::Zsh,
            [root],
            Vec::new().into(),
            None,
        )
        .unwrap()
        .with_lazy_source(LazySource::FileSlice {
            path: path_sb,
            start,
            end,
            expected_size: full.len() as u64 + 1,
        });
        assert_eq!(bad_size.try_get().unwrap().source, None);

        // Missing file returns None gracefully without failing decode.
        let missing = LazyHirArchive::new(
            buf,
            0,
            bad_size.len,
            SourceId(7),
            DialectId::Zsh,
            [root],
            Vec::new().into(),
            None,
        )
        .unwrap()
        .with_lazy_source(LazySource::FileSlice {
            path: SmallBytes::from_slice(dir.join("missing.zsh").to_string_lossy().as_bytes()),
            start,
            end,
            expected_size: full.len() as u64,
        });
        assert_eq!(missing.try_get().unwrap().source, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
