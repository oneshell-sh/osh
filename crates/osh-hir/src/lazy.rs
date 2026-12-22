//! Lazy 16-byte-aligned `rkyv` archive handle for deferred [`HirUnit`] deserialization.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use osh_core::policy::ArchivedDialectId;
use osh_core::{DialectId, Interner, SmallBytes, SourceId, Symbol};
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

/// Self-contained lazy function archive carrying its own local symbol table inside `body_blob`.
#[derive(Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
#[rkyv(derive(Debug))]
pub struct LazyHirBody {
    pub symbols: Vec<Vec<u8>>,
    pub unit: HirUnit,
}

/// Lazily deserialized [`HirUnit`] backed by a 16-byte-aligned slice inside a shared bundle buffer.
///
/// Uncalled functions keep only this lightweight handle and pay zero heap [`HirUnit`] arena
/// allocation until first accessed via [`Self::try_get`] or [`Self::try_get_with_interner`].
#[derive(Debug)]
pub struct LazyHirArchive {
    ctx: Arc<LazyArchiveContext>,
    offset: usize,
    len: usize,
    expected_roots: SmallVec<[StmtId; 1]>,
    source: LazySourceRef,
    body_checksum: Option<u64>,
    self_contained_symbols: bool,
    decoded: OnceLock<Result<Arc<HirUnit>, CodecError>>,
}

impl Clone for LazyHirArchive {
    fn clone(&self) -> Self {
        let decoded = match self.decoded.get() {
            Some(res) => OnceLock::from(res.clone()),
            None => OnceLock::new(),
        };
        Self {
            ctx: Arc::clone(&self.ctx),
            offset: self.offset,
            len: self.len,
            expected_roots: self.expected_roots.clone(),
            source: self.source.clone(),
            body_checksum: self.body_checksum,
            self_contained_symbols: self.self_contained_symbols,
            decoded,
        }
    }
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
            self_contained_symbols: false,
            decoded: OnceLock::new(),
        })
    }

    /// Marks this archive as storing a [`LazyHirBody`] with its own local symbol table.
    #[inline]
    #[must_use]
    pub const fn with_self_contained_symbols(mut self) -> Self {
        self.self_contained_symbols = true;
        self
    }

    /// Returns `true` if decoding this archive interns symbols into the caller's [`Interner`].
    #[inline]
    #[must_use]
    pub const fn has_self_contained_symbols(&self) -> bool {
        self.self_contained_symbols
    }

    /// Returns `true` if this archive carries self-contained symbols and has not been decoded yet.
    #[inline]
    #[must_use]
    pub fn is_unloaded_self_contained(&self) -> bool {
        self.self_contained_symbols && self.decoded.get().is_none()
    }

    /// Returns a fresh unloaded handle sharing the same zero-copy [`LazyArchiveContext`].
    #[must_use]
    pub fn clone_unloaded(&self) -> Self {
        Self {
            ctx: Arc::clone(&self.ctx),
            offset: self.offset,
            len: self.len,
            expected_roots: self.expected_roots.clone(),
            source: self.source.clone(),
            body_checksum: self.body_checksum,
            self_contained_symbols: self.self_contained_symbols,
            decoded: OnceLock::new(),
        }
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
        let (dialect, root, stmt_count) = if self.self_contained_symbols {
            let archived = rkyv::access::<ArchivedLazyHirBody, RkyvError>(slice)
                .map_err(|_| CodecError::InvalidArchive)?;
            (
                archived.unit.dialect,
                archived.unit.root.0.to_native() as usize,
                archived.unit.stmts.len(),
            )
        } else {
            let archived = rkyv::access::<ArchivedHirUnit, RkyvError>(slice)
                .map_err(|_| CodecError::InvalidArchive)?;
            (
                archived.dialect,
                archived.root.0.to_native() as usize,
                archived.stmts.len(),
            )
        };
        if !archived_dialect_matches(dialect, self.ctx.expected_dialect) || root >= stmt_count {
            return Err(CodecError::InvalidArchive);
        }
        for &r in &self.expected_roots {
            if (r.0 as usize) >= stmt_count {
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

    /// Returns the archived [`HirUnit`] if already decoded `Ok`, without triggering decoding.
    #[inline]
    #[must_use]
    pub fn try_loaded(&self) -> Option<&Arc<HirUnit>> {
        self.decoded.get()?.as_ref().ok()
    }

    /// Returns the materialized [`HirUnit`], hitting `OnceLock` if already decoded.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::NeedsInterner`] if `self_contained_symbols` requires an interner, or
    /// another [`CodecError`] if validation, deserialization, symbol finalization, dialect/root
    /// checks, or HIR verification fail.
    #[inline]
    pub fn try_get(&self) -> Result<&Arc<HirUnit>, CodecError> {
        if let Some(res) = self.decoded.get() {
            return res.as_ref().map_err(|&e| e);
        }
        self.try_get_slow(None)
    }

    /// Returns the materialized [`HirUnit`], interning self-contained lazy symbols on first decode.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] if validation, deserialization, symbol finalization, dialect/root
    /// checks, or HIR verification fail.
    #[inline]
    pub fn try_get_with_interner(
        &self,
        interner: &mut Interner,
    ) -> Result<&Arc<HirUnit>, CodecError> {
        if let Some(res) = self.decoded.get() {
            return res.as_ref().map_err(|&e| e);
        }
        self.try_get_slow(Some(interner))
    }

    #[cold]
    fn try_get_slow(&self, interner: Option<&mut Interner>) -> Result<&Arc<HirUnit>, CodecError> {
        if self.self_contained_symbols && interner.is_none() {
            return Err(CodecError::NeedsInterner);
        }
        self.decoded
            .get_or_init(|| self.decode_now_with_interner(interner))
            .as_ref()
            .map_err(|&e| e)
    }

    /// Decodes, finalizes, and structurally verifies the archived [`HirUnit`].
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::NeedsInterner`] if `self_contained_symbols` requires an interner, or
    /// another [`CodecError`] if `rkyv` validation/deserialization, dialect/root checks,
    /// symbol/FD finalization, or HIR verification fails.
    pub fn decode_now(&self) -> Result<Arc<HirUnit>, CodecError> {
        self.decode_now_with_interner(None)
    }

    /// Decodes, finalizes (interning local symbols when `self_contained_symbols`), and verifies
    /// the archived [`HirUnit`].
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::NeedsInterner`] when `self_contained_symbols` and `interner` is
    /// `None`, or another [`CodecError`] on archive, checksum, dialect, root, symbol, or
    /// verification failure.
    pub fn decode_now_with_interner(
        &self,
        interner: Option<&mut Interner>,
    ) -> Result<Arc<HirUnit>, CodecError> {
        let slice = &self.ctx.buf.as_bytes()[self.offset..self.offset + self.len];
        if let Some(expected) = self.body_checksum
            && osh_core::fast_hash64(slice) != expected
        {
            return Err(CodecError::InvalidArchive);
        }
        let (mut unit, local_syms_owned) = if self.self_contained_symbols {
            let archived = rkyv::access::<ArchivedLazyHirBody, RkyvError>(slice)
                .map_err(|_| CodecError::InvalidArchive)?;
            if !archived_dialect_matches(archived.unit.dialect, self.ctx.expected_dialect) {
                return Err(CodecError::InvalidArchive);
            }
            let Some(interner) = interner else {
                return Err(CodecError::NeedsInterner);
            };
            let sym_count = archived.symbols.len();
            let additional = sym_count.saturating_sub(interner.len());
            if additional > 0 {
                interner.reserve(additional);
            }
            let mut local_syms = Vec::with_capacity(sym_count);
            for sym_bytes in archived.symbols.iter() {
                local_syms.push(interner.intern(sym_bytes.as_slice()));
            }
            let unit: HirUnit = rkyv::deserialize::<HirUnit, RkyvError>(&archived.unit)
                .map_err(|_| CodecError::InvalidArchive)?;
            (unit, Some(local_syms))
        } else {
            let archived = rkyv::access::<ArchivedHirUnit, RkyvError>(slice)
                .map_err(|_| CodecError::InvalidArchive)?;
            if !archived_dialect_matches(archived.dialect, self.ctx.expected_dialect) {
                return Err(CodecError::InvalidArchive);
            }
            let unit: HirUnit = rkyv::deserialize::<HirUnit, RkyvError>(archived)
                .map_err(|_| CodecError::InvalidArchive)?;
            (unit, None)
        };
        if unit.dialect != self.ctx.expected_dialect {
            return Err(CodecError::InvalidArchive);
        }
        for &root in &self.expected_roots {
            if unit.stmt(root).is_none() {
                return Err(CodecError::InvalidArchive);
            }
        }
        let sym_map: &[Symbol] = local_syms_owned.as_deref().unwrap_or(&self.ctx.sym_map);
        finalize_decoded_hir_unit_with_source(
            &mut unit,
            sym_map,
            self.ctx.source_id,
            self.source.materialize(&self.ctx),
        )?;
        verify_hir(&unit).map_err(|_| CodecError::InvalidArchive)?;
        Ok(Arc::new(unit))
    }
}

/// Remaps symbols into a standalone local table, strips `unit.source`, and serializes a
/// [`LazyHirBody`] into a 16-byte-aligned `rkyv` buffer.
///
/// Returns `(aligned_bytes, had_source)`.
#[must_use]
pub fn encode_lazy_hir_body_aligned(unit: &HirUnit, interner: &Interner) -> (AlignedVec<16>, bool) {
    let mut remapper = SymbolRemapper::new();
    let (remapped, has_source) = remap_hir_unit_for_archive(unit, &mut remapper);
    let body = LazyHirBody {
        symbols: remapper.into_table(interner),
        unit: remapped,
    };
    let bytes = rkyv::to_bytes::<RkyvError>(&body)
        .expect("in-memory rkyv serialization of LazyHirBody cannot fail");
    (bytes, has_source)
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
#[path = "lazy_tests.rs"]
mod tests;
