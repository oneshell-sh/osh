//! Binary decoder for `OSHC` cached [`HirUnit`] batches (header, primitives, units).

use std::sync::Arc;

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span, Symbol};
use smallvec::SmallVec;

use crate::codec::{
    CachedUnit, CodecError, HIR_CACHE_MAGIC, HIR_CACHE_VERSION, fnv1a_64, unpack_syntax_options,
};
use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::stmt::HirUnit;
const MAX_RECURSION_DEPTH: u16 = 256;
const MAX_PREALLOC: usize = 4096;

pub(super) fn decode_units(
    bytes: &[u8],
    source: &[u8],
    source_id: SourceId,
    interner: &mut Interner,
) -> Result<Vec<CachedUnit>, CodecError> {
    if bytes.len() < 16 {
        return Err(CodecError::Truncated);
    }
    if bytes[0..4] != HIR_CACHE_MAGIC {
        return Err(CodecError::InvalidMagic);
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != HIR_CACHE_VERSION {
        return Err(CodecError::VersionMismatch {
            found: version,
            expected: HIR_CACHE_VERSION,
        });
    }
    let expected_csum = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    let payload = &bytes[16..];
    if fnv1a_64(payload) != expected_csum {
        return Err(CodecError::ChecksumMismatch);
    }

    let mut dec = Decoder {
        bytes: payload,
        pos: 0,
        source_id,
        syms: Vec::new(),
        depth: 0,
    };

    let sym_count = dec.read_var_usize()?;
    if sym_count > dec.remaining() {
        return Err(CodecError::Truncated);
    }
    let mut syms = Vec::with_capacity(sym_count.min(MAX_PREALLOC));
    for _ in 0..sym_count {
        let len = dec.read_var_usize()?;
        let slice = dec.read_slice(len)?;
        syms.push(interner.intern(slice));
    }
    dec.syms = syms;

    let unit_count = dec.read_var_usize()?;
    if unit_count > dec.remaining() {
        return Err(CodecError::Truncated);
    }
    let mut units = Vec::with_capacity(unit_count.min(MAX_PREALLOC));
    for _ in 0..unit_count {
        units.push(dec.read_cached_unit(source)?);
    }

    if dec.remaining() != 0 {
        return Err(CodecError::TrailingBytes);
    }
    Ok(units)
}

pub(super) struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
    source_id: SourceId,
    syms: Vec<Symbol>,
    depth: u16,
}

impl<'a> Decoder<'a> {
    #[inline]
    pub(super) fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    #[inline]
    pub(super) fn enter_depth(&mut self) -> Result<(), CodecError> {
        if self.depth >= MAX_RECURSION_DEPTH {
            return Err(CodecError::RecursionLimit);
        }
        self.depth += 1;
        Ok(())
    }

    #[inline]
    pub(super) fn exit_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    #[inline]
    pub(super) fn read_u8(&mut self) -> Result<u8, CodecError> {
        let b = *self.bytes.get(self.pos).ok_or(CodecError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    pub(super) fn read_bool(&mut self) -> Result<bool, CodecError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(CodecError::InvalidTag),
        }
    }

    #[inline]
    pub(super) fn read_opt_bool(&mut self) -> Result<Option<bool>, CodecError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(false)),
            2 => Ok(Some(true)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    #[inline]
    pub(super) fn read_slice(&mut self, len: usize) -> Result<&'a [u8], CodecError> {
        let end = self.pos.checked_add(len).ok_or(CodecError::Truncated)?;
        if end > self.bytes.len() {
            return Err(CodecError::Truncated);
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    pub(super) fn read_u64_le(&mut self) -> Result<u64, CodecError> {
        let s = self.read_slice(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    #[inline]
    pub(super) fn read_var_u32(&mut self) -> Result<u32, CodecError> {
        let mut result = 0u32;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            let low = u32::from(b & 0x7f);
            if shift == 28 && low > 0x0f {
                return Err(CodecError::InvalidVarint);
            }
            result |= low << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 35 {
                return Err(CodecError::InvalidVarint);
            }
        }
    }

    #[inline]
    pub(super) fn read_var_u64(&mut self) -> Result<u64, CodecError> {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            let low = u64::from(b & 0x7f);
            if shift == 63 && low > 1 {
                return Err(CodecError::InvalidVarint);
            }
            result |= low << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 70 {
                return Err(CodecError::InvalidVarint);
            }
        }
    }

    #[inline]
    pub(super) fn read_var_usize(&mut self) -> Result<usize, CodecError> {
        let v = self.read_var_u64()?;
        usize::try_from(v).map_err(|_| CodecError::InvalidVarint)
    }

    #[inline]
    pub(super) fn read_zigzag_i32(&mut self) -> Result<i32, CodecError> {
        let zz = self.read_var_u32()?;
        Ok(((zz >> 1) as i32) ^ -((zz & 1) as i32))
    }

    #[inline]
    pub(super) fn read_zigzag_i64(&mut self) -> Result<i64, CodecError> {
        let zz = self.read_var_u64()?;
        Ok(((zz >> 1) as i64) ^ -((zz & 1) as i64))
    }

    #[inline]
    pub(super) fn read_small_bytes(&mut self) -> Result<SmallBytes, CodecError> {
        let len = self.read_var_usize()?;
        let slice = self.read_slice(len)?;
        Ok(SmallBytes::from_slice(slice))
    }

    #[inline]
    pub(super) fn read_sym(&mut self) -> Result<Symbol, CodecError> {
        let local = self.read_var_usize()?;
        self.syms
            .get(local)
            .copied()
            .ok_or(CodecError::InvalidSymbolId)
    }

    #[inline]
    pub(super) fn read_span(&mut self) -> Result<Span, CodecError> {
        let start = self.read_var_u32()?;
        let end = self.read_var_u32()?;
        Ok(Span::new(self.source_id, start, end))
    }

    #[inline]
    pub(super) fn read_dialect(&mut self) -> Result<DialectId, CodecError> {
        match self.read_u8()? {
            0 => Ok(DialectId::Zsh),
            1 => Ok(DialectId::Posix),
            2 => Ok(DialectId::Bash),
            3 => Ok(DialectId::Fish),
            _ => Err(CodecError::InvalidTag),
        }
    }

    #[inline]
    pub(super) fn read_stmt_id(&mut self) -> Result<StmtId, CodecError> {
        Ok(StmtId(self.read_var_u32()?))
    }

    #[inline]
    pub(super) fn read_word_id(&mut self) -> Result<WordId, CodecError> {
        Ok(WordId(self.read_var_u32()?))
    }

    #[inline]
    pub(super) fn read_redir_id(&mut self) -> Result<RedirId, CodecError> {
        Ok(RedirId(self.read_var_u32()?))
    }

    #[inline]
    pub(super) fn read_arith_id(&mut self) -> Result<ArithId, CodecError> {
        Ok(ArithId(self.read_var_u32()?))
    }

    #[inline]
    pub(super) fn read_cond_id(&mut self) -> Result<CondId, CodecError> {
        Ok(CondId(self.read_var_u32()?))
    }

    pub(super) fn read_opt_stmt_id(&mut self) -> Result<Option<StmtId>, CodecError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_stmt_id()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    pub(super) fn read_opt_word_id(&mut self) -> Result<Option<WordId>, CodecError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_word_id()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    pub(super) fn read_opt_arith_id(&mut self) -> Result<Option<ArithId>, CodecError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_arith_id()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    pub(super) fn read_opt_i64(&mut self) -> Result<Option<i64>, CodecError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_zigzag_i64()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    pub(super) fn checked_count(&self, count: usize) -> Result<usize, CodecError> {
        if count > self.remaining() {
            return Err(CodecError::Truncated);
        }
        Ok(count.min(MAX_PREALLOC))
    }

    pub(super) fn read_redirs(&mut self) -> Result<SmallVec<[RedirId; 2]>, CodecError> {
        let len = self.read_var_usize()?;
        let cap = self.checked_count(len)?;
        let mut out = SmallVec::with_capacity(cap);
        for _ in 0..len {
            out.push(self.read_redir_id()?);
        }
        Ok(out)
    }

    pub(super) fn read_words<A: smallvec::Array<Item = WordId>>(
        &mut self,
    ) -> Result<SmallVec<A>, CodecError> {
        let len = self.read_var_usize()?;
        let cap = self.checked_count(len)?;
        let mut out = SmallVec::with_capacity(cap);
        for _ in 0..len {
            out.push(self.read_word_id()?);
        }
        Ok(out)
    }

    fn read_cached_unit(&mut self, source: &[u8]) -> Result<CachedUnit, CodecError> {
        let start_byte = self.read_var_u32()?;
        let end_byte = self.read_var_u32()?;
        let raw_opts = self.read_slice(4)?;
        let syntax_opts =
            unpack_syntax_options([raw_opts[0], raw_opts[1], raw_opts[2], raw_opts[3]])?;
        let alias_fingerprint = self.read_u64_le()?;
        let disabled_reswords_fp = self.read_u64_le()?;
        let unit = self.read_hir_unit(source, start_byte, end_byte)?;
        Ok(CachedUnit {
            start_byte,
            end_byte,
            syntax_opts,
            alias_fingerprint,
            disabled_reswords_fp,
            unit,
        })
    }

    fn read_hir_unit(
        &mut self,
        source: &[u8],
        start_byte: u32,
        end_byte: u32,
    ) -> Result<HirUnit, CodecError> {
        let dialect = self.read_dialect()?;
        let root = self.read_stmt_id()?;
        let source_byte_base = self.read_var_u32()?;
        let source_line_base = self.read_var_u32()?;
        let func_line_base = match self.read_u8()? {
            0 => None,
            1 => Some(self.read_var_u32()?),
            _ => return Err(CodecError::InvalidTag),
        };
        let has_source = self.read_bool()?;
        let unit_source = if has_source {
            let start = start_byte as usize;
            let end = end_byte as usize;
            if start > end || end > source.len() {
                return Err(CodecError::InvalidSourceRange);
            }
            Some(Arc::from(&source[start..end]))
        } else {
            None
        };

        let c_prec_len = self.read_var_usize()?;
        let mut arith_c_prec = Vec::with_capacity(self.checked_count(c_prec_len)?);
        for _ in 0..c_prec_len {
            let z = self.read_arith_id()?;
            let c = self.read_arith_id()?;
            arith_c_prec.push((z, c));
        }

        let extra_len = self.read_var_usize()?;
        let mut for_extra_vars = Vec::with_capacity(self.checked_count(extra_len)?);
        for _ in 0..extra_len {
            let stmt_id = self.read_stmt_id()?;
            let sym_len = self.read_var_usize()?;
            let mut syms = SmallVec::with_capacity(self.checked_count(sym_len)?);
            for _ in 0..sym_len {
                syms.push(self.read_sym()?);
            }
            for_extra_vars.push((stmt_id, syms));
        }

        let stmts_len = self.read_var_usize()?;
        let mut stmts = Vec::with_capacity(self.checked_count(stmts_len)?);
        for _ in 0..stmts_len {
            let s = self.read_stmt()?;
            let sp = self.read_span()?;
            stmts.push((s, sp));
        }

        let words_len = self.read_var_usize()?;
        let mut words = Vec::with_capacity(self.checked_count(words_len)?);
        for _ in 0..words_len {
            let w = self.read_word_expr()?;
            let sp = self.read_span()?;
            words.push((w, sp));
        }

        let redirs_len = self.read_var_usize()?;
        let mut redirs = Vec::with_capacity(self.checked_count(redirs_len)?);
        for _ in 0..redirs_len {
            let r = self.read_redir()?;
            let sp = self.read_span()?;
            redirs.push((r, sp));
        }

        let ariths_len = self.read_var_usize()?;
        let mut ariths = Vec::with_capacity(self.checked_count(ariths_len)?);
        for _ in 0..ariths_len {
            let a = self.read_arith_expr()?;
            let sp = self.read_span()?;
            ariths.push((a, sp));
        }

        let conds_len = self.read_var_usize()?;
        let mut conds = Vec::with_capacity(self.checked_count(conds_len)?);
        for _ in 0..conds_len {
            let c = self.read_cond_expr()?;
            let sp = self.read_span()?;
            conds.push((c, sp));
        }

        Ok(HirUnit {
            dialect,
            root,
            stmts,
            words,
            redirs,
            ariths,
            conds,
            for_extra_vars,
            arith_c_prec,
            source_byte_base,
            source_line_base,
            func_line_base,
            source: unit_source,
        })
    }
}
