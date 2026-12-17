//! Binary encoder for [`HirUnit`] arenas with file-local symbol remapping.

use std::collections::HashMap;

use osh_core::{DialectId, Interner, SmallBytes, Span, Symbol};

use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::stmt::HirUnit;

/// Streaming binary encoder collecting a deduplicated local symbol table alongside encoded bytes.
#[derive(Default, Debug)]
pub struct Encoder {
    buf: Vec<u8>,
    sym_map: HashMap<Symbol, u32>,
    sym_list: Vec<Symbol>,
}

impl Encoder {
    /// Creates an empty binary IR encoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
            sym_map: HashMap::new(),
            sym_list: Vec::new(),
        }
    }

    /// Appends the deduplicated symbol table followed by the encoded body into `out`.
    pub fn write_symbol_table_and_body(&self, out: &mut Vec<u8>, interner: &Interner) {
        out.reserve(self.sym_list.len() * 12 + self.buf.len() + 8);
        write_var_usize_to(out, self.sym_list.len());
        for &sym in &self.sym_list {
            let bytes = interner.resolve_small(sym).as_bytes();
            write_var_usize_to(out, bytes.len());
            out.extend_from_slice(bytes);
        }
        out.extend_from_slice(&self.buf);
    }

    /// Appends raw bytes directly to the encoded stream.
    #[inline]
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[inline]
    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    #[inline]
    pub fn write_u64_le(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_i64_le(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_var_u32(&mut self, mut v: u32) {
        while v >= 0x80 {
            self.buf.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    #[inline]
    pub fn write_var_u64(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    #[inline]
    pub fn write_var_usize(&mut self, v: usize) {
        write_var_usize_to(&mut self.buf, v);
    }

    #[inline]
    pub fn write_zigzag_i32(&mut self, v: i32) {
        let zz = ((v << 1) ^ (v >> 31)) as u32;
        self.write_var_u32(zz);
    }

    #[inline]
    pub fn write_zigzag_i64(&mut self, v: i64) {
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
    pub fn write_sym(&mut self, sym: Symbol) {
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

    /// Encodes a complete [`HirUnit`] arena into the stream.
    pub fn write_hir_unit(&mut self, unit: &HirUnit) {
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
