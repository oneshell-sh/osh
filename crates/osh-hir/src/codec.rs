//! Archive remapping helpers and compact option packing for [`HirUnit`].
//!
//! [`HirUnit`] and all of its arena node types derive `rkyv::{Archive, Serialize, Deserialize}`
//! directly. This module supplies the small file-local [`Symbol`] remapper, `SourceId` rewriting,
//! zero-copy `unit.source` re-attachment, and 4-byte [`SyntaxOptions`] packing shared by `osh-vm`
//! and `osh`.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use osh_core::{AliasMode, DialectId, Interner, SmallBytes, SourceId, Symbol, SyntaxOptions};

use crate::param_flags::FlagTextSource;
use crate::stmt::{AssignTarget, HirUnit, LoopStmt, RedirFd, Stmt};
use crate::word::{ArithExpr, ParamExpand, ParamTarget, TildePrefix, WordPart};

/// Sentinel in [`SymbolRemapper::direct`] marking a global symbol ID not yet assigned a local ID.
const UNMAPPED_SYM: u32 = u32::MAX;

/// Maximum global [`Symbol`] ID stored in the direct lookup table before falling back to
/// [`SymbolRemapper::overflow`] (caps direct table memory at 256 KiB).
const DIRECT_SYM_CAP: usize = 65_536;

/// Failure modes returned when finalizing or unpacking archived HIR metadata.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum CodecError {
    InvalidTag,
    InvalidFd,
    InvalidSymbolId,
    InvalidSourceRange,
    InvalidArchive,
    NeedsInterner,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTag => f.write_str("invalid enum discriminant tag in HIR metadata"),
            Self::InvalidFd => f.write_str("invalid file descriptor in HIR payload"),
            Self::InvalidSymbolId => f.write_str("out-of-bounds local symbol ID in HIR payload"),
            Self::InvalidSourceRange => f.write_str("unit byte range exceeds source buffer bounds"),
            Self::InvalidArchive => f.write_str("corrupt or invalid archived HIR payload"),
            Self::NeedsInterner => {
                f.write_str("self-contained lazy HIR payload requires an interner")
            }
        }
    }
}

impl Error for CodecError {}

/// Deduplicating global-to-local [`Symbol`] table builder used when archiving bundles.
#[derive(Default, Debug)]
pub struct SymbolRemapper {
    direct: Vec<u32>,
    overflow: BTreeMap<Symbol, u32>,
    list: Vec<Symbol>,
}

impl SymbolRemapper {
    /// Creates an empty symbol remapper.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Maps a global `sym` to a dense local [`Symbol`] (`0..K`), allocating a new slot if unseen.
    #[inline]
    pub fn intern(&mut self, sym: Symbol) -> Symbol {
        let idx = sym.0 as usize;
        let local = if idx < DIRECT_SYM_CAP {
            if let Some(&id) = self.direct.get(idx) {
                if id != UNMAPPED_SYM {
                    id
                } else {
                    let id = push_local_sym(&mut self.list, sym);
                    self.direct[idx] = id;
                    id
                }
            } else {
                self.insert_direct(idx, sym)
            }
        } else {
            self.insert_overflow(sym)
        };
        Symbol(local)
    }

    #[cold]
    fn insert_direct(&mut self, idx: usize, sym: Symbol) -> u32 {
        self.direct.resize(idx + 1, UNMAPPED_SYM);
        let id = push_local_sym(&mut self.list, sym);
        self.direct[idx] = id;
        id
    }

    #[cold]
    fn insert_overflow(&mut self, sym: Symbol) -> u32 {
        if let Some(&id) = self.overflow.get(&sym) {
            id
        } else {
            let id = push_local_sym(&mut self.list, sym);
            self.overflow.insert(sym, id);
            id
        }
    }

    /// Materializes the deduplicated symbol byte table ordered by local symbol ID `0..K`.
    #[must_use]
    pub fn into_table(self, interner: &Interner) -> Vec<Vec<u8>> {
        self.list
            .into_iter()
            .map(|sym| interner.resolve_small(sym).as_bytes().to_vec())
            .collect()
    }
}

#[inline]
fn push_local_sym(list: &mut Vec<Symbol>, sym: Symbol) -> u32 {
    let id = u32::try_from(list.len()).expect("bundle exceeded u32::MAX distinct symbols");
    list.push(sym);
    id
}

/// Prepares a [`HirUnit`] for `rkyv` archiving by stripping `unit.source` and remapping all
/// [`Symbol`] handles into `remapper`'s dense file-local table.
///
/// Returns `(remapped_unit, had_source)`.
#[must_use]
pub fn remap_hir_unit_for_archive(
    unit: &HirUnit,
    remapper: &mut SymbolRemapper,
) -> (HirUnit, bool) {
    let has_source = unit.source.is_some();
    let mut cloned = HirUnit {
        dialect: unit.dialect,
        root: unit.root,
        stmts: unit.stmts.clone(),
        words: unit.words.clone(),
        redirs: unit.redirs.clone(),
        ariths: unit.ariths.clone(),
        conds: unit.conds.clone(),
        for_extra_vars: unit.for_extra_vars.clone(),
        arith_c_prec: unit.arith_c_prec.clone(),
        subscript_ariths: unit.subscript_ariths.clone(),
        expanded_ariths: unit.expanded_ariths.clone(),
        arith_texts: unit.arith_texts.clone(),
        arith_formats: unit.arith_formats.clone(),
        word_texts: unit.word_texts.clone(),
        reworded: unit.reworded.clone(),
        source_byte_base: unit.source_byte_base,
        source_line_base: unit.source_line_base,
        func_line_base: unit.func_line_base,
        source: None,
    };
    let res = remap_hir_symbols_mut(&mut cloned, &mut |sym| Ok(remapper.intern(sym)));
    debug_assert!(res.is_ok());
    (cloned, has_source)
}

/// Finalizes a deserialized [`HirUnit`] in-place by re-attaching `unit.source` as a zero-copy
/// slice of `shared_source`, rewriting every `Span.source` to `source_id`, validating file
/// descriptors, and remapping local [`Symbol`] IDs through `local_syms`.
///
/// # Errors
///
/// Returns [`CodecError::InvalidSourceRange`] if `start_byte..end_byte` is inverted or exceeds
/// `shared_source`, [`CodecError::InvalidFd`] if an explicit redirection FD exceeds `i32::MAX`,
/// or [`CodecError::InvalidSymbolId`] if any local symbol ID is out of bounds.
pub fn finalize_decoded_hir_unit(
    unit: &mut HirUnit,
    local_syms: &[Symbol],
    source_id: SourceId,
    shared_source: &SmallBytes,
    has_source: bool,
    start_byte: u32,
    end_byte: u32,
) -> Result<(), CodecError> {
    let source = if has_source {
        let start = start_byte as usize;
        let end = end_byte as usize;
        let slice = shared_source
            .try_slice(start..end)
            .ok_or(CodecError::InvalidSourceRange)?;
        Some(slice)
    } else {
        None
    };
    finalize_decoded_hir_unit_with_source(unit, local_syms, source_id, source)
}

/// Finalizes a deserialized [`HirUnit`] in-place with an already-validated optional `source`
/// slice, rewriting every `Span.source` to `source_id`, validating file descriptors, and
/// remapping local [`Symbol`] IDs through `local_syms`.
///
/// # Errors
///
/// Returns [`CodecError::InvalidFd`] if an explicit redirection FD exceeds `i32::MAX`, or
/// [`CodecError::InvalidSymbolId`] if any local symbol ID is out of bounds.
pub fn finalize_decoded_hir_unit_with_source(
    unit: &mut HirUnit,
    local_syms: &[Symbol],
    source_id: SourceId,
    source: Option<SmallBytes>,
) -> Result<(), CodecError> {
    unit.source = source;

    for (_, span) in &mut unit.stmts {
        span.source = source_id;
    }
    for (_, span) in &mut unit.words {
        span.source = source_id;
    }
    for (redir, span) in &mut unit.redirs {
        span.source = source_id;
        if let RedirFd::Explicit(fd) = redir.fd
            && fd.as_u32() > i32::MAX as u32
        {
            return Err(CodecError::InvalidFd);
        }
    }
    for (_, span) in &mut unit.ariths {
        span.source = source_id;
    }
    for (_, span) in &mut unit.conds {
        span.source = source_id;
    }

    remap_hir_symbols_mut(unit, &mut |sym| {
        local_syms
            .get(sym.0 as usize)
            .copied()
            .ok_or(CodecError::InvalidSymbolId)
    })
}

fn remap_hir_symbols_mut(
    unit: &mut HirUnit,
    map: &mut impl FnMut(Symbol) -> Result<Symbol, CodecError>,
) -> Result<(), CodecError> {
    for (_, vars) in &mut unit.for_extra_vars {
        for sym in vars {
            *sym = map(*sym)?;
        }
    }
    for (stmt, _) in &mut unit.stmts {
        match stmt {
            Stmt::Simple(sc) => {
                for assign in &mut sc.assigns {
                    match &mut assign.target {
                        AssignTarget::Var(sym) | AssignTarget::Subscript { var: sym, .. } => {
                            *sym = map(*sym)?;
                        }
                    }
                }
            }
            Stmt::DeclCmd(dc) => {
                for assign in &mut dc.assigns {
                    match &mut assign.target {
                        AssignTarget::Var(sym) | AssignTarget::Subscript { var: sym, .. } => {
                            *sym = map(*sym)?;
                        }
                    }
                }
                for op in &mut dc.operands {
                    if let crate::stmt::DeclOperand::Array(assign) = op {
                        match &mut assign.target {
                            AssignTarget::Var(sym) | AssignTarget::Subscript { var: sym, .. } => {
                                *sym = map(*sym)?;
                            }
                        }
                    }
                }
            }
            Stmt::Loop(loop_stmt) => match loop_stmt {
                LoopStmt::ForIn { var, .. } | LoopStmt::Select { var, .. } => {
                    *var = map(*var)?;
                }
                LoopStmt::While { .. }
                | LoopStmt::Until { .. }
                | LoopStmt::CFor { .. }
                | LoopStmt::Repeat { .. } => {}
            },
            Stmt::Coproc {
                name: Some(sym), ..
            } => {
                *sym = map(*sym)?;
            }
            Stmt::Empty
            | Stmt::Pipeline { .. }
            | Stmt::List { .. }
            | Stmt::Subshell { .. }
            | Stmt::Block { .. }
            | Stmt::If { .. }
            | Stmt::Case { .. }
            | Stmt::FuncDef { .. }
            | Stmt::AnonFunc { .. }
            | Stmt::ArithCmd { .. }
            | Stmt::CondCmd { .. }
            | Stmt::TryAlways { .. }
            | Stmt::Coproc { name: None, .. }
            | Stmt::Flow(_) => {}
        }
    }
    for (word, _) in &mut unit.words {
        for part in &mut word.parts {
            remap_word_part_symbols(part, map)?;
        }
    }
    for (redir, _) in &mut unit.redirs {
        match &mut redir.fd {
            RedirFd::VarAlloc(sym) => *sym = map(*sym)?,
            RedirFd::Default | RedirFd::Explicit(_) => {}
        }
    }
    for (arith, _) in &mut unit.ariths {
        match arith {
            ArithExpr::Var(sym)
            | ArithExpr::Subscript { var: sym, .. }
            | ArithExpr::Assign { target: sym, .. }
            | ArithExpr::PreInc { var: sym, .. }
            | ArithExpr::PreDec { var: sym, .. }
            | ArithExpr::PostInc { var: sym, .. }
            | ArithExpr::PostDec { var: sym, .. }
            | ArithExpr::Call { name: sym, .. }
            | ArithExpr::CharCode(sym) => {
                *sym = map(*sym)?;
            }
            ArithExpr::Int(_)
            | ArithExpr::Float(_)
            | ArithExpr::Word(_)
            | ArithExpr::Unary { .. }
            | ArithExpr::Binary { .. }
            | ArithExpr::Ternary { .. }
            | ArithExpr::Comma { .. }
            | ArithExpr::CharLiteral { .. }
            | ArithExpr::LeadingZeroInt(_)
            | ArithExpr::Format { .. }
            | ArithExpr::Error(_)
            | ArithExpr::Dynamic(_) => {}
        }
    }
    Ok(())
}

fn remap_word_part_symbols(
    part: &mut WordPart,
    map: &mut impl FnMut(Symbol) -> Result<Symbol, CodecError>,
) -> Result<(), CodecError> {
    match part {
        WordPart::DoubleQuoted(inner) => {
            for p in inner {
                remap_word_part_symbols(p, map)?;
            }
        }
        WordPart::Tilde(TildePrefix::NamedDir(sym)) => {
            *sym = map(*sym)?;
        }
        WordPart::Param(param) => remap_param_symbols(param, map)?,
        WordPart::Literal { .. }
        | WordPart::Tilde(
            TildePrefix::Home
            | TildePrefix::User(_)
            | TildePrefix::Pwd
            | TildePrefix::OldPwd
            | TildePrefix::DirStack { .. },
        )
        | WordPart::Brace(_)
        | WordPart::UnicodeEscape(_)
        | WordPart::CmdSubst { .. }
        | WordPart::Arith(_)
        | WordPart::ProcSubst { .. }
        | WordPart::Glob(_) => {}
    }
    Ok(())
}

fn remap_param_symbols(
    param: &mut ParamExpand,
    map: &mut impl FnMut(Symbol) -> Result<Symbol, CodecError>,
) -> Result<(), CodecError> {
    match &mut param.target {
        ParamTarget::Named(sym) => *sym = map(*sym)?,
        ParamTarget::Nested(inner) | ParamTarget::Indirect(inner) => {
            remap_param_symbols(inner, map)?;
        }
        ParamTarget::Positional(_) | ParamTarget::Special(_) => {}
    }
    if let Some(flags) = &mut param.zsh_flags {
        for text in flags.texts_mut() {
            if let FlagTextSource::Param(sym) = &mut text.source {
                *sym = map(*sym)?;
            }
        }
    }
    Ok(())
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
        posix_identifiers,
    } = opts;
    let dialect_byte = match dialect {
        DialectId::Zsh => 0u8,
        DialectId::Posix => 1u8,
        DialectId::Bash => 2u8,
    };
    let alias_byte = match alias_mode {
        AliasMode::Disabled => 0u8,
        AliasMode::CommandPosition => 1u8,
        AliasMode::GlobalAndSuffix => 2u8,
    } | ((posix_identifiers as u8) << 2);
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
        _ => return Err(CodecError::InvalidTag),
    };
    if (raw[1] & !0x07) != 0 {
        return Err(CodecError::InvalidTag);
    }
    let alias_mode = match raw[1] & 0x03 {
        0 => AliasMode::Disabled,
        1 => AliasMode::CommandPosition,
        2 => AliasMode::GlobalAndSuffix,
        _ => return Err(CodecError::InvalidTag),
    };
    let posix_identifiers = (raw[1] & (1 << 2)) != 0;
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
        posix_identifiers,
    })
}
