//! Statement eligibility for native loops and functions.

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, Assignment, BlockScopeKind, CaseArm as HirCaseArm,
    CaseTerminator, FlowControl, GlobPart, ListOp, LoopStmt, ParamOp, SimpleCmd, SimpleForm, Stmt,
    StmtId, WordId, WordPart, is_glob_meta_byte, literal_text,
};

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::{is_flow_count_one, unwrap_single_part};
use crate::osr::inline_call::try_analyze_inline_call;
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::plan::{
    BytesExpr, CaseArm, CasePattern, InnerLoopKind, IntExpr, MAX_INLINE_DEPTH, NativeStmt,
};

/// Maximum nested loop depth accepted inside a single OSR/function region.
const MAX_OSR_LOOP_DEPTH: u32 = 4;

impl Analyzer<'_> {
    /// Analyzes a statement that may not run, so its assignments do not count afterwards.
    fn analyze_conditional(&mut self, stmt_id: StmtId) -> Option<NativeStmt> {
        let assigned = self.int_assigned.clone();
        self.cond_depth += 1;
        let stmt = self.analyze_stmt(stmt_id);
        self.cond_depth -= 1;
        self.int_assigned = assigned;
        stmt
    }

    /// Replaces a part that cannot run natively with a fallback to Tier-1. A loop cannot have
    /// one: it would give up in the middle of most iterations.
    fn or_fallback(&mut self, stmt: Option<NativeStmt>) -> Option<NativeStmt> {
        if stmt.is_none() && self.is_function() {
            self.has_deopt_fallback = true;
            return Some(NativeStmt::DeoptFallback);
        }
        stmt
    }

    pub(super) fn analyze_stmt(&mut self, stmt_id: StmtId) -> Option<NativeStmt> {
        let stmt = &self.unit.stmt(stmt_id)?.0;
        match stmt {
            Stmt::Empty => Some(NativeStmt::Empty),
            Stmt::List { first, op, second } => match op {
                ListOp::Seq => self.analyze_seq(stmt_id),
                ListOp::And => Some(NativeStmt::And {
                    first: Box::new(self.analyze_stmt(*first)?),
                    second: Box::new(self.analyze_conditional(*second)?),
                }),
                ListOp::Or => Some(NativeStmt::Or {
                    first: Box::new(self.analyze_stmt(*first)?),
                    second: Box::new(self.analyze_conditional(*second)?),
                }),
                ListOp::Async | ListOp::Disown => None,
            },
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            } if redirs.is_empty() => self.analyze_stmt(*body),
            Stmt::Pipeline {
                stages,
                negated,
                timed: None,
                ..
            } if stages.len() == 1 => {
                let inner = self.analyze_stmt(stages[0])?;
                Some(if *negated {
                    NativeStmt::Not(Box::new(inner))
                } else {
                    inner
                })
            }
            Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => {
                self.check_arith(*expr)?;
                self.mark_arith_stmt_assigned(*expr);
                Some(NativeStmt::Arith(*expr))
            }
            Stmt::CondCmd { expr, redirs } if redirs.is_empty() => {
                Some(NativeStmt::Cond(self.analyze_cond_expr(*expr)?))
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } if redirs.is_empty() => {
                let mut out = Vec::with_capacity(branches.len());
                for &(cond, body) in branches {
                    let cond = self.analyze_cond_stmt(cond)?;
                    let body = self.analyze_conditional(body);
                    out.push((cond, self.or_fallback(body)?));
                }
                let else_body = match else_body {
                    Some(body) => {
                        let body = self.analyze_conditional(*body);
                        Some(Box::new(self.or_fallback(body)?))
                    }
                    None => None,
                };
                Some(NativeStmt::If {
                    branches: out,
                    else_body,
                })
            }
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } if redirs.is_empty() => self.analyze_case(*scrutinee, arms),
            Stmt::Loop(lp) if self.loop_depth < MAX_OSR_LOOP_DEPTH => self.analyze_inner_loop(lp),
            Stmt::Flow(flow) => match flow {
                FlowControl::Return(code) => self.analyze_return(*code),
                FlowControl::Break(count) => self.analyze_jump(*count, NativeStmt::Break),
                FlowControl::Continue(count) => self.analyze_jump(*count, NativeStmt::Continue),
                _ => None,
            },
            Stmt::Simple(cmd) if cmd.redirs.is_empty() => self.analyze_simple_cmd(cmd),
            _ => None,
        }
    }

    fn analyze_seq(&mut self, stmt_id: StmtId) -> Option<NativeStmt> {
        let mut ids = Vec::new();
        self.collect_seq(stmt_id, &mut ids);
        let mut out = Vec::with_capacity(ids.len());
        let mut saw_return = false;
        for id in ids {
            match self.analyze_stmt(id) {
                Some(stmt) => {
                    saw_return |= stmt.can_return();
                    out.push(stmt);
                }
                // `if cached; then return; fi; slow path`
                None if saw_return => {
                    out.push(self.or_fallback(None)?);
                    break;
                }
                None => return None,
            }
        }
        Some(NativeStmt::sequence(out))
    }

    fn collect_seq(&self, stmt_id: StmtId, out: &mut Vec<StmtId>) {
        match self.unit.stmt(stmt_id).map(|(s, _)| s) {
            Some(Stmt::List {
                first,
                op: ListOp::Seq,
                second,
            }) => {
                self.collect_seq(*first, out);
                self.collect_seq(*second, out);
            }
            Some(Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            }) if redirs.is_empty() => self.collect_seq(*body, out),
            _ => out.push(stmt_id),
        }
    }

    fn analyze_return(&mut self, code: Option<WordId>) -> Option<NativeStmt> {
        if !self.is_function()
            || (code.is_some() && self.state.core.options.emulation == osh_state::EmulationMode::Sh)
        {
            return None;
        }
        Some(NativeStmt::Return(match code {
            Some(word) => Some(self.analyze_int_word(word)?),
            None => None,
        }))
    }

    fn analyze_jump(&self, count: Option<WordId>, jump: NativeStmt) -> Option<NativeStmt> {
        (self.loop_depth > 0 && is_flow_count_one(self.unit, count)).then_some(jump)
    }

    fn analyze_inner_loop(&mut self, lp: &LoopStmt) -> Option<NativeStmt> {
        let (kind, body_id) = match lp {
            LoopStmt::While { cond, body, redirs } if redirs.is_empty() => {
                (InnerLoopKind::While(self.analyze_cond_stmt(*cond)?), *body)
            }
            LoopStmt::Until { cond, body, redirs } if redirs.is_empty() => {
                (InnerLoopKind::Until(self.analyze_cond_stmt(*cond)?), *body)
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } if redirs.is_empty() => {
                for id in [init, cond, step].into_iter().flatten() {
                    self.check_arith(*id)?;
                }
                let (init, cond, step) = (*init, *cond, *step);
                (InnerLoopKind::CFor { init, cond, step }, *body)
            }
            _ => return None,
        };
        self.has_loops = true;
        self.loop_depth += 1;
        let body = self.analyze_conditional(body_id);
        self.loop_depth -= 1;
        Some(NativeStmt::Loop {
            kind,
            body: Box::new(body?),
        })
    }

    fn analyze_case(&mut self, scrutinee: WordId, arms: &[HirCaseArm]) -> Option<NativeStmt> {
        let scrutinee = self.analyze_bytes_word(scrutinee)?;
        let mut out = Vec::with_capacity(arms.len());
        for arm in arms {
            let mut patterns = Vec::with_capacity(arm.patterns.len());
            for &word in &arm.patterns {
                patterns.push(self.analyze_case_pattern(word)?);
            }
            let mut body = self.analyze_conditional(arm.body);
            if matches!(arm.terminator, CaseTerminator::Break) {
                body = self.or_fallback(body);
            }
            out.push(CaseArm {
                patterns,
                body: body?,
                terminator: arm.terminator,
            });
        }
        Some(NativeStmt::Case {
            scrutinee,
            arms: out,
        })
    }

    fn analyze_case_pattern(&self, wid: WordId) -> Option<CasePattern> {
        let word = &self.unit.word(wid)?.0;
        if matches!(word.parts.as_slice(), [WordPart::Glob(GlobPart::Star)]) {
            return Some(CasePattern::Wildcard);
        }
        let is_pure_lit = word.parts.iter().all(|p| match p {
            WordPart::Literal { bytes, quoted } => {
                *quoted || !bytes.as_bytes().iter().copied().any(is_glob_meta_byte)
            }
            WordPart::DoubleQuoted(inner) => inner
                .iter()
                .all(|sub| matches!(sub, WordPart::Literal { .. })),
            _ => false,
        });
        if is_pure_lit
            && !self.match_nocase()
            && let Some(lit) = literal_text(&word.parts)
        {
            return Some(CasePattern::Literal(lit));
        }
        let (pattern, raw) = self.analyze_pattern(wid)?;
        Some(CasePattern::Glob { pattern, raw })
    }

    fn analyze_simple_cmd(&mut self, cmd: &SimpleCmd) -> Option<NativeStmt> {
        match cmd.form(self.unit) {
            SimpleForm::NoCommand => self.analyze_bare_assigns(&cmd.assigns),
            _ if !cmd.assigns.is_empty() => None,
            SimpleForm::Return(code) => {
                self.mark_builtin_checked(b"return");
                self.analyze_return(code)
            }
            SimpleForm::Const { builtin, success } => {
                self.mark_builtin_checked(builtin);
                Some(NativeStmt::SetStatus(i64::from(!success)))
            }
            form @ SimpleForm::Test { .. } => {
                Some(NativeStmt::Cond(self.analyze_simple_cond(&form)?))
            }
            SimpleForm::Break(count) => {
                self.mark_builtin_checked(b"break");
                self.analyze_jump(count, NativeStmt::Break)
            }
            SimpleForm::Continue(count) => {
                self.mark_builtin_checked(b"continue");
                self.analyze_jump(count, NativeStmt::Continue)
            }
            SimpleForm::Declare {
                builtin,
                integer,
                operands,
            } if self.is_function() => self.analyze_local_decl(builtin, operands, integer),
            SimpleForm::Call { name, args }
                if !self.feedback.no_inlining && self.inline_depth < MAX_INLINE_DEPTH =>
            {
                try_analyze_inline_call(self, name.as_bytes(), args)
            }
            _ => None,
        }
    }

    fn analyze_local_decl(
        &mut self,
        builtin: &'static [u8],
        operands: &[WordId],
        is_int: bool,
    ) -> Option<NativeStmt> {
        if self.cond_depth > 0 {
            return None;
        }
        self.mark_builtin_checked(builtin);
        if operands.is_empty() {
            return Some(NativeStmt::SetStatus(0));
        }
        let mut seq = Vec::with_capacity(operands.len());
        for &wid in operands {
            seq.push(self.analyze_local_operand(wid, is_int)?);
        }
        Some(NativeStmt::sequence(seq))
    }

    fn analyze_local_operand(&mut self, wid: WordId, force_int: bool) -> Option<NativeStmt> {
        // A local integer shows the base of the first number stored in it.
        if force_int && !self.unit.arith_formats.is_empty() {
            return None;
        }
        let word = &self.unit.word(wid)?.0;
        if let Some(lit) = literal_text(&word.parts) {
            let bytes = lit.as_bytes();
            let Some(eq_pos) = bytes.iter().position(|&b| b == b'=') else {
                return self.analyze_valueless_local(bytes, force_int);
            };
            if eq_pos == 0 || bytes[eq_pos - 1] == b'+' {
                return None;
            }
            let sym = self.lookup_valid_ident(&bytes[..eq_pos])?;
            let rhs = &bytes[eq_pos + 1..];
            if force_int || self.hints.ints.contains(&sym) {
                let n = if rhs.is_empty() {
                    0
                } else {
                    parse_canonical_decimal(rhs)?
                };
                let dst = self.declare_local_int(sym)?;
                if force_int || !rhs.is_empty() {
                    self.int_assigned.insert(dst);
                }
                return Some(NativeStmt::IntAssign {
                    dst,
                    expr: IntExpr::Const(n),
                });
            }
            let dst = self.declare_local_bytes(sym)?;
            return Some(NativeStmt::BytesAssign {
                dst,
                expr: BytesExpr::Literal(SmallBytes::from_slice(rhs)),
            });
        }

        // `local x=$1` is parsed as `DoubleQuoted([Literal(x), Literal(=), ...rhs])`.
        let [WordPart::DoubleQuoted(inner)] = word.parts.as_slice() else {
            return None;
        };
        let [
            WordPart::Literal { bytes: lhs, .. },
            WordPart::Literal { bytes: eq, .. },
            rhs_parts @ ..,
        ] = inner.as_slice()
        else {
            return None;
        };
        if eq.as_bytes() != b"=" {
            return None;
        }
        let sym = self.lookup_valid_ident(lhs.as_bytes())?;
        let is_arith = matches!(unwrap_single_part(rhs_parts), Some(WordPart::Arith(_)));
        if force_int
            || self.hints.ints.contains(&sym)
            || (is_arith && !self.hints.bytes.contains(&sym))
        {
            let expr = if rhs_parts.is_empty() {
                IntExpr::Const(0)
            } else {
                self.analyze_int_parts(rhs_parts)?
            };
            let dst = self.declare_local_int(sym)?;
            match expr {
                IntExpr::Var(src) if !force_int => self.note_int_copy(dst, src)?,
                IntExpr::Const(_) if !force_int => {}
                _ => {
                    self.int_assigned.insert(dst);
                }
            }
            return Some(NativeStmt::IntAssign { dst, expr });
        }
        let expr = self.analyze_bytes_parts(rhs_parts)?;
        let dst = self.declare_local_bytes(sym)?;
        Some(NativeStmt::BytesAssign { dst, expr })
    }

    fn analyze_valueless_local(&mut self, name: &[u8], force_int: bool) -> Option<NativeStmt> {
        let sym = self.lookup_valid_ident(name)?;
        // Redeclaring an existing local keeps its value (and lists it in Zsh).
        if self.is_local_sym(sym) {
            return None;
        }
        if force_int || self.hints.ints.contains(&sym) {
            let dst = self.declare_local_int(sym)?;
            // A valueless `local -i x` reads as `0` in Zsh but as unset text in Bash.
            if force_int && self.state.core.options.dialect == DialectId::Zsh {
                self.int_assigned.insert(dst);
            }
            return Some(NativeStmt::IntAssign {
                dst,
                expr: IntExpr::Const(0),
            });
        }
        let dst = self.declare_local_bytes(sym)?;
        Some(NativeStmt::BytesAssign {
            dst,
            expr: BytesExpr::Literal(SmallBytes::empty()),
        })
    }

    fn lookup_valid_ident(&self, bytes: &[u8]) -> Option<Symbol> {
        if bytes.first()?.is_ascii_digit()
            || !bytes
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return None;
        }
        self.state.core.interner.lookup(bytes)
    }

    fn analyze_bare_assigns(&mut self, assigns: &[Assignment]) -> Option<NativeStmt> {
        let mut seq = Vec::with_capacity(assigns.len());
        for assign in assigns {
            if assign.scope != AssignScope::Default || assign.append {
                return None;
            }
            let AssignRhs::Scalar(rhs) = assign.rhs else {
                return None;
            };
            seq.push(match assign.target {
                AssignTarget::Var(dst) => self.analyze_var_assign(dst, rhs)?,
                AssignTarget::Subscript { var, index } => {
                    self.analyze_subscript_assign(var, index, rhs)?
                }
            });
        }
        Some(NativeStmt::sequence(seq))
    }

    fn analyze_var_assign(&mut self, dst_sym: Symbol, rhs: WordId) -> Option<NativeStmt> {
        if let Some(expr) = self.analyze_int_rhs(dst_sym, rhs)? {
            let dst = self.use_int_var(dst_sym, false, false, true)?;
            if let IntExpr::Var(src) = expr {
                self.note_int_copy(dst, src)?;
            }
            self.int_assigned.insert(dst);
            return Some(NativeStmt::IntAssign { dst, expr });
        }
        let expr = self.analyze_assign_bytes_word(rhs)?;
        let dst = self.use_bytes_var(dst_sym, false, true)?;
        Some(NativeStmt::BytesAssign { dst, expr })
    }

    /// Returns the integer that `dst=rhs` stores, or `Some(None)` when `dst` holds text.
    fn analyze_int_rhs(&mut self, dst: Symbol, rhs: WordId) -> Option<Option<IntExpr>> {
        if self.is_bytes_sym(dst) {
            return Some(None);
        }
        let dst_is_int = self.hints.ints.contains(&dst);
        let parts = &self.unit.word(rhs)?.0.parts;
        if let Some(lit) = literal_text(parts) {
            let n = parse_canonical_decimal(lit.as_bytes()).filter(|_| dst_is_int);
            return Some(n.map(IntExpr::Const));
        }
        let is_int = match unwrap_single_part(parts) {
            Some(WordPart::Arith(_)) => true,
            Some(WordPart::Param(p)) if p.subscript.is_some() => false,
            Some(WordPart::Param(p)) => match p.op {
                ParamOp::Length => true,
                ParamOp::None => dst_is_int || self.is_int_param(p),
                _ => false,
            },
            _ => false,
        };
        if !is_int {
            return Some(None);
        }
        self.analyze_int_parts(parts).map(Some)
    }
}
