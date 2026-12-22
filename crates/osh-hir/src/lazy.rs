//! Lazy 16-byte-aligned `rkyv` archive handle for deferred [`HirUnit`] deserialization.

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

/// Lazily deserialized [`HirUnit`] backed by a 16-byte-aligned slice inside a shared bundle buffer.
///
/// Uncalled functions keep only this lightweight handle and pay zero heap [`HirUnit`] arena
/// allocation until first accessed via [`Self::try_get`].
#[derive(Debug)]
pub struct LazyHirArchive {
    buf: Arc<dyn AlignedBytes>,
    offset: usize,
    len: usize,
    source_id: SourceId,
    expected_dialect: DialectId,
    expected_roots: SmallVec<[StmtId; 1]>,
    sym_map: Arc<[Symbol]>,
    source: Option<SmallBytes>,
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
        let bytes = buf.as_bytes();
        if !(bytes.as_ptr() as usize).is_multiple_of(16)
            || !offset.is_multiple_of(16)
            || len == 0
            || offset.checked_add(len).is_none_or(|end| end > bytes.len())
        {
            return Err(CodecError::InvalidSourceRange);
        }
        Ok(Self {
            buf,
            offset,
            len,
            source_id,
            expected_dialect,
            expected_roots: expected_roots.into_iter().collect(),
            sym_map,
            source,
            body_checksum: None,
            decoded: OnceLock::new(),
        })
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
        let slice = &self.buf.as_bytes()[self.offset..self.offset + self.len];
        if let Some(expected) = self.body_checksum
            && osh_core::fast_hash64(slice) != expected
        {
            return Err(CodecError::InvalidArchive);
        }
        let archived = rkyv::access::<ArchivedHirUnit, RkyvError>(slice)
            .map_err(|_| CodecError::InvalidArchive)?;
        if !archived_dialect_matches(archived.dialect, self.expected_dialect) {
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
        let slice = &self.buf.as_bytes()[self.offset..self.offset + self.len];
        if let Some(expected) = self.body_checksum
            && osh_core::fast_hash64(slice) != expected
        {
            return Err(CodecError::InvalidArchive);
        }
        let archived = rkyv::access::<ArchivedHirUnit, RkyvError>(slice)
            .map_err(|_| CodecError::InvalidArchive)?;
        if !archived_dialect_matches(archived.dialect, self.expected_dialect) {
            return Err(CodecError::InvalidArchive);
        }
        let mut unit: HirUnit = rkyv::deserialize::<HirUnit, RkyvError>(archived)
            .map_err(|_| CodecError::InvalidArchive)?;
        if unit.dialect != self.expected_dialect {
            return Err(CodecError::InvalidArchive);
        }
        for &root in &self.expected_roots {
            if unit.stmt(root).is_none() {
                return Err(CodecError::InvalidArchive);
            }
        }
        finalize_decoded_hir_unit_with_source(
            &mut unit,
            &self.sym_map,
            self.source_id,
            self.source.clone(),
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
}
