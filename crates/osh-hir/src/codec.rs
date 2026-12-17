//! Pure-Rust binary IR arena encoder and decoder primitives for [`crate::HirUnit`].
//!
//! Provides [`HirEncoder`] and [`HirDecoder`] with file-local symbol table remapping so
//! higher-layer bytecode bundles (`osh-vm`) can embed verified [`crate::HirUnit`] arenas inside a
//! single binary container sharing one symbol table.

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

use osh_core::{AliasMode, DialectId, SyntaxOptions};

pub use decode::Decoder as HirDecoder;
pub use encode::Encoder as HirEncoder;

/// Failure modes returned when decoding binary HIR arena payloads.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum CodecError {
    Truncated,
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
            Self::Truncated => f.write_str("unexpected end of HIR payload buffer"),
            Self::InvalidVarint => f.write_str("malformed LEB128 varint in HIR payload"),
            Self::InvalidTag => f.write_str("invalid enum discriminant tag in HIR payload"),
            Self::InvalidChar => f.write_str("invalid Unicode scalar value in HIR payload"),
            Self::InvalidFd => f.write_str("invalid file descriptor in HIR payload"),
            Self::InvalidSymbolId => f.write_str("out-of-bounds local symbol ID in HIR payload"),
            Self::InvalidSourceRange => f.write_str("unit byte range exceeds source buffer bounds"),
            Self::RecursionLimit => f.write_str("nested expression exceeded decode depth limit"),
        }
    }
}

impl Error for CodecError {}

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
