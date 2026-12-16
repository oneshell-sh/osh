//! HIR loop eligibility analysis for Tier-2 Forge OSR (`while (( ... ))` and `for (( ... ))`).

use osh_core::{Interner, SmallBytes, Span, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, AssignRhs, AssignScope,
    AssignTarget, BlockScopeKind, GlobPart, HirUnit, ListOp, LoopStmt, ParamOp, ParamTarget, Stmt,
    StmtId, TrimSide, WordId, WordPart,
};
use osh_mir::{CompiledPattern, LocalSlot};
use rustc_hash::FxHashMap;

/// Integer variable slot tracked across an OSR-compiled loop.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct OsrIntVar {
    pub(super) sym: Symbol,
    pub(super) slot: LocalSlot,
    pub(super) written: bool,
    pub(super) read_before_write: bool,
}

/// Scalar byte-string variable slot tracked across an OSR-compiled loop.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) struct OsrBytesVar {
    pub(super) sym: Symbol,
    pub(super) slot: LocalSlot,
    pub(super) init_bytes_idx: usize,
    pub(super) written: bool,
    pub(super) read_before_write: bool,
}

/// Flattened body statement eligible for Tier-2 Forge OSR lowering.
#[derive(Clone, Debug)]
pub(super) enum OsrStmt {
    Arith(ArithId),
    ArithAssign {
        dst: usize,
        expr: ArithId,
    },
    TrimAssign {
        dst: usize,
        src: usize,
        side: TrimSide,
        longest: bool,
        pattern: CompiledPattern,
    },
}

/// Analyzed OSR-eligible `while (( ... ))` or `for (( ... ))` loop ready for MIR lowering.
#[derive(Clone, Debug)]
pub(super) struct OsrLoopPlan {
    pub(super) cond_expr: ArithId,
    pub(super) step_expr: Option<ArithId>,
    pub(super) stmts: Vec<OsrStmt>,
    pub(super) int_vars: Vec<OsrIntVar>,
    pub(super) bytes_vars: Vec<OsrBytesVar>,
    pub(super) span: Span,
}

struct Analyzer<'a> {
    unit: &'a HirUnit,
    interner: &'a Interner,
    int_index: FxHashMap<Symbol, usize>,
    int_vars: Vec<OsrIntVar>,
    bytes_index: FxHashMap<Symbol, usize>,
    bytes_vars: Vec<OsrBytesVar>,
    stmts: Vec<OsrStmt>,
}

impl<'a> Analyzer<'a> {
    fn new(unit: &'a HirUnit, interner: &'a Interner) -> Self {
        Self {
            unit,
            interner,
            int_index: FxHashMap::default(),
            int_vars: Vec::new(),
            bytes_index: FxHashMap::default(),
            bytes_vars: Vec::new(),
            stmts: Vec::new(),
        }
    }

    fn is_forbidden_sym(&self, sym: Symbol) -> bool {
        self.interner.try_resolve(sym).is_some_and(|name| {
            matches!(name, b"SECONDS" | b"RANDOM" | b"ZSH_SUBSHELL" | b"_")
                || name.starts_with(b"$+")
        })
    }

    fn use_int_var(&mut self, sym: Symbol, is_read: bool, is_write: bool) -> Option<usize> {
        if self.is_forbidden_sym(sym) || self.bytes_index.contains_key(&sym) {
            return None;
        }
        if let Some(&idx) = self.int_index.get(&sym) {
            let entry = &mut self.int_vars[idx];
            if is_read && !entry.written {
                entry.read_before_write = true;
            }
            if is_write {
                entry.written = true;
            }
            return Some(idx);
        }
        let idx = self.int_vars.len();
        self.int_index.insert(sym, idx);
        self.int_vars.push(OsrIntVar {
            sym,
            slot: LocalSlot(0),
            written: is_write,
            read_before_write: is_read,
        });
        Some(idx)
    }

    fn use_bytes_var(&mut self, sym: Symbol, is_read: bool, is_write: bool) -> Option<usize> {
        if self.is_forbidden_sym(sym) || self.int_index.contains_key(&sym) {
            return None;
        }
        if let Some(&idx) = self.bytes_index.get(&sym) {
            let entry = &mut self.bytes_vars[idx];
            if is_read && !entry.written {
                entry.read_before_write = true;
            }
            if is_write {
                entry.written = true;
            }
            return Some(idx);
        }
        let idx = self.bytes_vars.len();
        self.bytes_index.insert(sym, idx);
        self.bytes_vars.push(OsrBytesVar {
            sym,
            slot: LocalSlot(0),
            init_bytes_idx: idx,
            written: is_write,
            read_before_write: is_read,
        });
        Some(idx)
    }

    fn check_arith(&mut self, id: ArithId) -> Option<()> {
        let expr = &self.unit.arith(id)?.0;
        match expr {
            ArithExpr::Int(_) => Some(()),
            ArithExpr::Var(sym) => {
                self.use_int_var(*sym, true, false)?;
                Some(())
            }
            ArithExpr::Unary { op, expr } => {
                match op {
                    ArithUnaryOp::Plus
                    | ArithUnaryOp::Neg
                    | ArithUnaryOp::BitNot
                    | ArithUnaryOp::LogNot => {}
                }
                self.check_arith(*expr)
            }
            ArithExpr::Binary { op, lhs, rhs } => {
                if !matches!(
                    op,
                    ArithBinOp::Add
                        | ArithBinOp::Sub
                        | ArithBinOp::Mul
                        | ArithBinOp::Div
                        | ArithBinOp::Rem
                        | ArithBinOp::Eq
                        | ArithBinOp::Ne
                        | ArithBinOp::Lt
                        | ArithBinOp::Le
                        | ArithBinOp::Gt
                        | ArithBinOp::Ge
                ) {
                    return None;
                }
                self.check_arith(*lhs)?;
                self.check_arith(*rhs)
            }
            ArithExpr::Assign {
                op,
                target,
                index: None,
                value,
            } => {
                if !matches!(
                    op,
                    ArithAssignOp::Assign
                        | ArithAssignOp::AddAssign
                        | ArithAssignOp::SubAssign
                        | ArithAssignOp::MulAssign
                        | ArithAssignOp::DivAssign
                        | ArithAssignOp::RemAssign
                ) {
                    return None;
                }
                self.check_arith(*value)?;
                let reads_target = !matches!(op, ArithAssignOp::Assign);
                self.use_int_var(*target, reads_target, true)?;
                Some(())
            }
            ArithExpr::PreInc { var, index: None }
            | ArithExpr::PreDec { var, index: None }
            | ArithExpr::PostInc { var, index: None }
            | ArithExpr::PostDec { var, index: None } => {
                self.use_int_var(*var, true, true)?;
                Some(())
            }
            ArithExpr::Comma { lhs, rhs } => {
                self.check_arith(*lhs)?;
                self.check_arith(*rhs)
            }
            _ => None,
        }
    }

    fn collect_body(&mut self, stmt_id: StmtId) -> Option<()> {
        let stmt = &self.unit.stmt(stmt_id)?.0;
        match stmt {
            Stmt::Empty => Some(()),
            Stmt::List {
                first,
                op: ListOp::Seq,
                second,
            } => {
                self.collect_body(*first)?;
                self.collect_body(*second)
            }
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            } if redirs.is_empty() => self.collect_body(*body),
            Stmt::Pipeline {
                stages,
                negated: false,
                timed: false,
                ..
            } if stages.len() == 1 => self.collect_body(stages[0]),
            Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => {
                self.check_arith(*expr)?;
                self.stmts.push(OsrStmt::Arith(*expr));
                Some(())
            }
            Stmt::Simple(cmd) if cmd.args.is_empty() && cmd.redirs.is_empty() => {
                for assign in &cmd.assigns {
                    if assign.scope != AssignScope::Default || assign.append {
                        return None;
                    }
                    let AssignTarget::Var(dst_sym) = assign.target else {
                        return None;
                    };
                    let AssignRhs::Scalar(word_id) = assign.rhs else {
                        return None;
                    };
                    let word = &self.unit.word(word_id)?.0;
                    if word.parts.len() != 1 {
                        return None;
                    }
                    match &word.parts[0] {
                        WordPart::Arith(arith_id) => {
                            self.check_arith(*arith_id)?;
                            let dst = self.use_int_var(dst_sym, false, true)?;
                            self.stmts.push(OsrStmt::ArithAssign {
                                dst,
                                expr: *arith_id,
                            });
                        }
                        WordPart::Param(param) => {
                            if param.subscript.is_some()
                                || !param.zsh_flags.is_empty()
                                || !param.modifiers.is_empty()
                                || param.exists_test
                            {
                                return None;
                            }
                            let ParamTarget::Named(src_sym) = param.target else {
                                return None;
                            };
                            let ParamOp::Trim {
                                side,
                                longest,
                                pattern,
                            } = param.op
                            else {
                                return None;
                            };
                            let pat = extract_constant_pattern(self.unit, pattern)?;
                            let src = self.use_bytes_var(src_sym, true, false)?;
                            let dst = self.use_bytes_var(dst_sym, false, true)?;
                            self.stmts.push(OsrStmt::TrimAssign {
                                dst,
                                src,
                                side,
                                longest,
                                pattern: pat,
                            });
                        }
                        _ => return None,
                    }
                }
                Some(())
            }
            _ => None,
        }
    }
}

fn unwrap_arith_cond(unit: &HirUnit, stmt_id: StmtId) -> Option<ArithId> {
    let stmt = &unit.stmt(stmt_id)?.0;
    match stmt {
        Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => Some(*expr),
        Stmt::Pipeline {
            stages,
            negated: false,
            timed: false,
            ..
        } if stages.len() == 1 => unwrap_arith_cond(unit, stages[0]),
        _ => None,
    }
}

fn extract_constant_pattern(unit: &HirUnit, word_id: WordId) -> Option<CompiledPattern> {
    let word = &unit.word(word_id)?.0;
    let mut raw = Vec::new();
    for part in &word.parts {
        match part {
            WordPart::Literal { bytes, quoted } => {
                if *quoted {
                    escape_glob_meta(bytes.as_bytes(), &mut raw);
                } else {
                    raw.extend_from_slice(bytes.as_bytes());
                }
            }
            WordPart::DoubleQuoted(inner) => {
                for sub in inner {
                    let WordPart::Literal { bytes, .. } = sub else {
                        return None;
                    };
                    escape_glob_meta(bytes.as_bytes(), &mut raw);
                }
            }
            WordPart::Glob(GlobPart::Star) => raw.push(b'*'),
            WordPart::Glob(GlobPart::Question) => raw.push(b'?'),
            _ => return None,
        }
    }
    Some(CompiledPattern::Glob(SmallBytes::from(raw)))
}

fn escape_glob_meta(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if matches!(
            b,
            b'*' | b'?'
                | b'['
                | b']'
                | b'\\'
                | b'('
                | b')'
                | b'|'
                | b'^'
                | b'~'
                | b'#'
                | b'<'
                | b'>'
        ) {
            out.push(b'\\');
        }
        out.push(b);
    }
}

/// Analyzes `stmt_id` for OSR eligibility (Case A pure integer loop or Case B integer + trim loop).
pub(super) fn analyze_osr_loop(
    unit: &HirUnit,
    stmt_id: StmtId,
    interner: &Interner,
) -> Option<OsrLoopPlan> {
    let (stmt, span) = unit.stmt(stmt_id)?;
    let (cond_expr, step_expr, body) = match stmt {
        Stmt::Loop(LoopStmt::While { cond, body, redirs }) if redirs.is_empty() => {
            (unwrap_arith_cond(unit, *cond)?, None, *body)
        }
        Stmt::Loop(LoopStmt::CFor {
            cond: Some(cond_expr),
            step,
            body,
            redirs,
            ..
        }) if redirs.is_empty() => (*cond_expr, *step, *body),
        _ => return None,
    };

    let mut analyzer = Analyzer::new(unit, interner);
    analyzer.check_arith(cond_expr)?;
    analyzer.collect_body(body)?;
    if let Some(step) = step_expr {
        analyzer.check_arith(step)?;
    }

    if analyzer.stmts.is_empty() && step_expr.is_none() {
        return None;
    }

    Some(OsrLoopPlan {
        cond_expr,
        step_expr,
        stmts: analyzer.stmts,
        int_vars: analyzer.int_vars,
        bytes_vars: analyzer.bytes_vars,
        span: *span,
    })
}
