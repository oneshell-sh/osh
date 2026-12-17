//! Pure-Rust binary encoder and decoder for cached [`HirUnit`] batches.
//!
//! Serializes parsed [`HirUnit`] sequences along with their parse-time guard metadata
//! (`SyntaxOptions`, alias fingerprint, disabled-reswords fingerprint) and a compact
//! file-local interner table so cached units can be reloaded into any fresh [`Interner`]
//! and [`SourceId`] in O(N) time without re-lexing or re-parsing.

mod decode;
mod decode_expr;
mod decode_stmt;
mod encode;
mod encode_arith;
mod encode_stmt;
mod encode_word;
#[cfg(test)]
mod tests;

use std::error::Error;
use std::fmt;

use osh_core::{AliasMode, DialectId, Interner, SourceId, SyntaxOptions};

use crate::stmt::HirUnit;

/// Four-byte file header magic identifying an `osh` HIR cache artifact.
pub const HIR_CACHE_MAGIC: [u8; 4] = *b"OSHC";

/// Binary schema version embedded in both the file header and cache key.
///
/// Bump whenever any [`HirUnit`] type, tag assignment, or encoding layout changes.
pub const HIR_CACHE_VERSION: u32 = 1;

/// Owned HIR unit paired with the byte span and parse-time guards under which it was parsed.
#[derive(Clone, PartialEq, Debug)]
pub struct CachedUnit {
    pub start_byte: u32,
    pub end_byte: u32,
    pub syntax_opts: SyntaxOptions,
    pub alias_fingerprint: u64,
    pub disabled_reswords_fp: u64,
    pub unit: HirUnit,
}

impl CachedUnit {
    /// Borrows this owned cached unit as a [`CachedUnitRef`] for zero-clone encoding.
    #[inline]
    #[must_use]
    pub const fn as_ref(&self) -> CachedUnitRef<'_> {
        CachedUnitRef {
            start_byte: self.start_byte,
            end_byte: self.end_byte,
            syntax_opts: self.syntax_opts,
            alias_fingerprint: self.alias_fingerprint,
            disabled_reswords_fp: self.disabled_reswords_fp,
            unit: &self.unit,
        }
    }
}

/// Borrowed view of a [`CachedUnit`] used to encode `Arc<HirUnit>` batches without cloning.
#[derive(Copy, Clone, Debug)]
pub struct CachedUnitRef<'a> {
    pub start_byte: u32,
    pub end_byte: u32,
    pub syntax_opts: SyntaxOptions,
    pub alias_fingerprint: u64,
    pub disabled_reswords_fp: u64,
    pub unit: &'a HirUnit,
}

/// Failure modes returned when decoding a binary HIR cache artifact.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum CodecError {
    Truncated,
    InvalidMagic,
    VersionMismatch { found: u32, expected: u32 },
    ChecksumMismatch,
    TrailingBytes,
    InvalidVarint,
    InvalidTag,
    InvalidChar,
    InvalidFd,
    InvalidSymbolId,
    InvalidSourceRange,
    RecursionLimit,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("unexpected end of HIR cache buffer"),
            Self::InvalidMagic => f.write_str("invalid HIR cache magic header"),
            Self::VersionMismatch { found, expected } => {
                write!(
                    f,
                    "HIR cache version mismatch: found {found}, expected {expected}"
                )
            }
            Self::ChecksumMismatch => f.write_str("HIR cache payload checksum mismatch"),
            Self::TrailingBytes => f.write_str("unexpected trailing bytes in HIR cache payload"),
            Self::InvalidVarint => f.write_str("malformed LEB128 varint in HIR cache"),
            Self::InvalidTag => f.write_str("invalid enum discriminant tag in HIR cache"),
            Self::InvalidChar => f.write_str("invalid Unicode scalar value in HIR cache"),
            Self::InvalidFd => f.write_str("invalid file descriptor in HIR cache"),
            Self::InvalidSymbolId => f.write_str("out-of-bounds local symbol ID in HIR cache"),
            Self::InvalidSourceRange => {
                f.write_str("cached unit byte range exceeds source buffer bounds")
            }
            Self::RecursionLimit => f.write_str("nested expression exceeded decode depth limit"),
        }
    }
}

impl Error for CodecError {}

/// Encodes a slice of [`CachedUnitRef`] entries into the binary `OSHC` format.
#[must_use]
pub fn encode_cached_units(units: &[CachedUnitRef<'_>], interner: &Interner) -> Vec<u8> {
    encode::encode_units(units, interner)
}

/// Decodes a binary `OSHC` artifact into owned [`CachedUnit`] values.
///
/// Interns the file-local symbol table into `interner`, rewrites every [`osh_core::Span`]
/// to `source_id`, and reconstructs `unit.source` slices directly from `source`.
///
/// # Errors
///
/// Returns [`CodecError`] on magic/version/checksum mismatch, truncation, malformed tags,
/// or out-of-range source offsets.
pub fn decode_cached_units(
    bytes: &[u8],
    source: &[u8],
    source_id: SourceId,
    interner: &mut Interner,
) -> Result<Vec<CachedUnit>, CodecError> {
    decode::decode_units(bytes, source, source_id, interner)
}

/// Packs a [`SyntaxOptions`] struct into 4 compact deterministic bytes.
#[must_use]
pub const fn pack_syntax_options(opts: SyntaxOptions) -> [u8; 4] {
    let SyntaxOptions {
        dialect,
        alias_mode,
        extended_glob,
        ksh_glob,
        rc_quotes,
        short_loops,
        interactive_comments,
        ignore_braces,
        process_subst,
        sh_glob,
        posix_aliases,
        posix_strings,
        alias_func_def,
        ignore_close_braces,
        csh_junkie_loops,
        csh_junkie_quotes,
        short_repeat,
        ksh_typeset,
    } = opts;
    let dialect_byte = match dialect {
        DialectId::Zsh => 0u8,
        DialectId::Posix => 1u8,
        DialectId::Bash => 2u8,
        DialectId::Fish => 3u8,
    };
    let alias_byte = match alias_mode {
        AliasMode::Disabled => 0u8,
        AliasMode::CommandPosition => 1u8,
        AliasMode::GlobalAndSuffix => 2u8,
    };
    let flags: u16 = (extended_glob as u16)
        | ((ksh_glob as u16) << 1)
        | ((rc_quotes as u16) << 2)
        | ((short_loops as u16) << 3)
        | ((interactive_comments as u16) << 4)
        | ((ignore_braces as u16) << 5)
        | ((process_subst as u16) << 6)
        | ((sh_glob as u16) << 7)
        | ((posix_aliases as u16) << 8)
        | ((posix_strings as u16) << 9)
        | ((alias_func_def as u16) << 10)
        | ((ignore_close_braces as u16) << 11)
        | ((csh_junkie_loops as u16) << 12)
        | ((csh_junkie_quotes as u16) << 13)
        | ((short_repeat as u16) << 14)
        | ((ksh_typeset as u16) << 15);
    let [fl, fh] = flags.to_le_bytes();
    [dialect_byte, alias_byte, fl, fh]
}

/// Unpacks 4 bytes produced by [`pack_syntax_options`] back into [`SyntaxOptions`].
///
/// # Errors
///
/// Returns [`CodecError::InvalidTag`] if the dialect or alias mode byte is unknown.
pub const fn unpack_syntax_options(raw: [u8; 4]) -> Result<SyntaxOptions, CodecError> {
    let dialect = match raw[0] {
        0 => DialectId::Zsh,
        1 => DialectId::Posix,
        2 => DialectId::Bash,
        3 => DialectId::Fish,
        _ => return Err(CodecError::InvalidTag),
    };
    let alias_mode = match raw[1] {
        0 => AliasMode::Disabled,
        1 => AliasMode::CommandPosition,
        2 => AliasMode::GlobalAndSuffix,
        _ => return Err(CodecError::InvalidTag),
    };
    let flags = u16::from_le_bytes([raw[2], raw[3]]);
    Ok(SyntaxOptions {
        dialect,
        alias_mode,
        extended_glob: (flags & (1 << 0)) != 0,
        ksh_glob: (flags & (1 << 1)) != 0,
        rc_quotes: (flags & (1 << 2)) != 0,
        short_loops: (flags & (1 << 3)) != 0,
        interactive_comments: (flags & (1 << 4)) != 0,
        ignore_braces: (flags & (1 << 5)) != 0,
        process_subst: (flags & (1 << 6)) != 0,
        sh_glob: (flags & (1 << 7)) != 0,
        posix_aliases: (flags & (1 << 8)) != 0,
        posix_strings: (flags & (1 << 9)) != 0,
        alias_func_def: (flags & (1 << 10)) != 0,
        ignore_close_braces: (flags & (1 << 11)) != 0,
        csh_junkie_loops: (flags & (1 << 12)) != 0,
        csh_junkie_quotes: (flags & (1 << 13)) != 0,
        short_repeat: (flags & (1 << 14)) != 0,
        ksh_typeset: (flags & (1 << 15)) != 0,
    })
}

/// Computes a 64-bit FNV-1a checksum over `bytes`.
#[inline]
pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3_u64);
    }
    hash
}
