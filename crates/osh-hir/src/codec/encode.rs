//! Binary encoder for [`CachedUnitRef`] batches with file-local symbol remapping.

use std::collections::HashMap;

use osh_core::{DialectId, Interner, SmallBytes, Span, Symbol};

use crate::codec::{
    CachedUnitRef, HIR_CACHE_MAGIC, HIR_CACHE_VERSION, fnv1a_64, pack_syntax_options,
};
use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::stmt::HirUnit;
pub(super) fn encode_units(units: &[CachedUnitRef<'_>], interner: &Interner) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.write_var_usize(units.len());
    for cu in units {
        enc.write_cached_unit(*cu);
    }

    let mut out = Vec::with_capacity(16 + enc.sym_list.len() * 12 + enc.buf.len());
    out.extend_from_slice(&HIR_CACHE_MAGIC);
    out.extend_from_slice(&HIR_CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());

    write_var_usize_to(&mut out, enc.sym_list.len());
    for sym in enc.sym_list {
        let bytes = interner.resolve_small(sym).as_bytes();
        write_var_usize_to(&mut out, bytes.len());
        out.extend_from_slice(bytes);
    }
    out.extend_from_slice(&enc.buf);

    let checksum = fnv1a_64(&out[16..]);
    out[8..16].copy_from_slice(&checksum.to_le_bytes());
    out
}

pub(super) struct Encoder {
    buf: Vec<u8>,
    sym_map: HashMap<Symbol, u32>,
    sym_list: Vec<Symbol>,
}

impl Encoder {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
            sym_map: HashMap::new(),
            sym_list: Vec::new(),
        }
    }

    #[inline]
    pub(super) fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[inline]
    pub(super) fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    #[inline]
    pub(super) fn write_u64_le(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub(super) fn write_var_u32(&mut self, mut v: u32) {
        while v >= 0x80 {
            self.buf.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    #[inline]
    pub(super) fn write_var_u64(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    #[inline]
    pub(super) fn write_var_usize(&mut self, v: usize) {
        write_var_usize_to(&mut self.buf, v);
    }

    #[inline]
    pub(super) fn write_zigzag_i32(&mut self, v: i32) {
        let zz = ((v << 1) ^ (v >> 31)) as u32;
        self.write_var_u32(zz);
    }

    #[inline]
    pub(super) fn write_zigzag_i64(&mut self, v: i64) {
        let zz = ((v << 1) ^ (v >> 63)) as u64;
        self.write_var_u64(zz);
    }

    #[inline]
    pub(super) fn write_small_bytes(&mut self, b: &SmallBytes) {
        let slice = b.as_bytes();
        self.write_var_usize(slice.len());
        self.buf.extend_from_slice(slice);
    }

    #[inline]
    pub(super) fn write_opt_bool(&mut self, v: Option<bool>) {
        self.write_u8(match v {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        });
    }

    #[inline]
    pub(super) fn write_sym(&mut self, sym: Symbol) {
        let local = match self.sym_map.get(&sym) {
            Some(&id) => id,
            None => {
                let id = u32::try_from(self.sym_list.len())
                    .expect("local symbol table exceeded u32::MAX");
                self.sym_list.push(sym);
                self.sym_map.insert(sym, id);
                id
            }
        };
        self.write_var_u32(local);
    }

    #[inline]
    pub(super) fn write_span(&mut self, span: Span) {
        self.write_var_u32(span.start);
        self.write_var_u32(span.end);
    }

    #[inline]
    pub(super) fn write_dialect(&mut self, d: DialectId) {
        self.write_u8(match d {
            DialectId::Zsh => 0,
            DialectId::Posix => 1,
            DialectId::Bash => 2,
            DialectId::Fish => 3,
        });
    }

    #[inline]
    pub(super) fn write_stmt_id(&mut self, id: StmtId) {
        self.write_var_u32(id.0);
    }

    #[inline]
    pub(super) fn write_word_id(&mut self, id: WordId) {
        self.write_var_u32(id.0);
    }

    #[inline]
    pub(super) fn write_redir_id(&mut self, id: RedirId) {
        self.write_var_u32(id.0);
    }

    #[inline]
    pub(super) fn write_arith_id(&mut self, id: ArithId) {
        self.write_var_u32(id.0);
    }

    #[inline]
    pub(super) fn write_cond_id(&mut self, id: CondId) {
        self.write_var_u32(id.0);
    }

    pub(super) fn write_redirs(&mut self, redirs: &[RedirId]) {
        self.write_var_usize(redirs.len());
        for &r in redirs {
            self.write_redir_id(r);
        }
    }

    pub(super) fn write_words(&mut self, words: &[WordId]) {
        self.write_var_usize(words.len());
        for &w in words {
            self.write_word_id(w);
        }
    }

    fn write_cached_unit(&mut self, cu: CachedUnitRef<'_>) {
        self.write_var_u32(cu.start_byte);
        self.write_var_u32(cu.end_byte);
        self.buf
            .extend_from_slice(&pack_syntax_options(cu.syntax_opts));
        self.write_u64_le(cu.alias_fingerprint);
        self.write_u64_le(cu.disabled_reswords_fp);
        self.write_hir_unit(cu.unit);
    }

    fn write_hir_unit(&mut self, unit: &HirUnit) {
        let HirUnit {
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
            source,
        } = unit;

        self.write_dialect(*dialect);
        self.write_stmt_id(*root);
        self.write_var_u32(*source_byte_base);
        self.write_var_u32(*source_line_base);
        match *func_line_base {
            None => self.write_u8(0),
            Some(line) => {
                self.write_u8(1);
                self.write_var_u32(line);
            }
        }
        self.write_bool(source.is_some());

        self.write_var_usize(arith_c_prec.len());
        for &(zsh_id, c_id) in arith_c_prec {
            self.write_arith_id(zsh_id);
            self.write_arith_id(c_id);
        }

        self.write_var_usize(for_extra_vars.len());
        for (stmt_id, syms) in for_extra_vars {
            self.write_stmt_id(*stmt_id);
            self.write_var_usize(syms.len());
            for &s in syms {
                self.write_sym(s);
            }
        }

        self.write_var_usize(stmts.len());
        for (stmt, span) in stmts {
            self.write_stmt(stmt);
            self.write_span(*span);
        }

        self.write_var_usize(words.len());
        for (word, span) in words {
            self.write_word_expr(word);
            self.write_span(*span);
        }

        self.write_var_usize(redirs.len());
        for (redir, span) in redirs {
            self.write_redir(redir);
            self.write_span(*span);
        }

        self.write_var_usize(ariths.len());
        for (arith, span) in ariths {
            self.write_arith_expr(arith);
            self.write_span(*span);
        }

        self.write_var_usize(conds.len());
        for (cond, span) in conds {
            self.write_cond_expr(cond);
            self.write_span(*span);
        }
    }

    pub(super) fn write_opt_stmt_id(&mut self, id: Option<StmtId>) {
        match id {
            None => self.write_u8(0),
            Some(s) => {
                self.write_u8(1);
                self.write_stmt_id(s);
            }
        }
    }

    pub(super) fn write_opt_word_id(&mut self, id: Option<WordId>) {
        match id {
            None => self.write_u8(0),
            Some(w) => {
                self.write_u8(1);
                self.write_word_id(w);
            }
        }
    }

    pub(super) fn write_opt_arith_id(&mut self, id: Option<ArithId>) {
        match id {
            None => self.write_u8(0),
            Some(a) => {
                self.write_u8(1);
                self.write_arith_id(a);
            }
        }
    }
}

#[inline]
fn write_var_usize_to(buf: &mut Vec<u8>, mut v: usize) {
    while v >= 0x80 {
        buf.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}
