//! Statement, `case`, loop, and `local`/`typeset`/`integer` analysis for Whole-Function JIT.

use osh_core::{SmallBytes, Symbol};
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, BlockScopeKind, CaseTerminator, FlowControl, GlobPart,
    ListOp, LoopStmt, ParamOp, ParamTarget, SimpleCmd, Stmt, StmtId, WordId, WordPart,
};
use osh_mir::CompiledPattern;
use osh_state::Value;

use crate::osr::analyze_helpers::{
    extract_constant_pattern, extract_pure_literal, has_no_param_mods, is_flow_count_one,
    is_glob_meta_byte, is_plain_named_param, parse_decimal_i64, unwrap_single_part,
};
use crate::osr::func_analyze::{
    FuncAnalyzer, collect_seq_stmts, flatten_func_seq, stmt_can_return,
};
use crate::osr::func_plan::{
    FuncBytesExpr, FuncCaseArm, FuncCasePattern, FuncIntExpr, FuncLoopKind, FuncStmt,
};

impl FuncAnalyzer<'_> {
    pub(super) fn analyze_stmt(&mut self, stmt_id: StmtId) -> Option<FuncStmt> {
        let stmt = &self.unit.stmt(stmt_id)?.0;
        match stmt {
            Stmt::Empty => Some(FuncStmt::Empty),
            Stmt::List { first, op, second } => match op {
                ListOp::Seq => {
                    let mut raw_stmts = Vec::new();
                    collect_seq_stmts(self.unit, stmt_id, &mut raw_stmts);
                    let mut out = Vec::with_capacity(raw_stmts.len());
                    let mut saw_return = false;
                    for sid in raw_stmts {
                        if let Some(analyzed) = self.analyze_stmt(sid) {
                            if stmt_can_return(&analyzed) {
                                saw_return = true;
                            }
                            flatten_func_seq(analyzed, &mut out);
                        } else if saw_return {
                            self.has_deopt_fallback = true;
                            out.push(FuncStmt::DeoptFallback);
                            break;
                        } else {
                            return None;
                        }
                    }
                    Some(match out.len() {
                        0 => FuncStmt::Empty,
                        1 => out.pop().expect("len 1"),
                        _ => FuncStmt::Seq(out),
                    })
                }
                ListOp::And => {
                    let a = self.analyze_stmt(*first)?;
                    self.cond_depth += 1;
                    let b = self.analyze_stmt(*second);
                    self.cond_depth -= 1;
                    let b = b?;
                    Some(FuncStmt::And {
                        first: Box::new(a),
                        second: Box::new(b),
                    })
                }
                ListOp::Or => {
                    let a = self.analyze_stmt(*first)?;
                    self.cond_depth += 1;
                    let b = self.analyze_stmt(*second);
                    self.cond_depth -= 1;
                    let b = b?;
                    Some(FuncStmt::Or {
                        first: Box::new(a),
                        second: Box::new(b),
                    })
                }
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
                timed: false,
                ..
            } if stages.len() == 1 => {
                let inner = self.analyze_stmt(stages[0])?;
                Some(if *negated {
                    FuncStmt::Not(Box::new(inner))
                } else {
                    inner
                })
            }
            Stmt::ArithCmd { expr, redirs } if redirs.is_empty() => {
                self.check_arith(*expr)?;
                Some(FuncStmt::Arith(*expr))
            }
            Stmt::CondCmd { expr, redirs } if redirs.is_empty() => {
                Some(FuncStmt::Cond(self.analyze_cond_expr(*expr)?))
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } if redirs.is_empty() => {
                let mut out_branches = Vec::with_capacity(branches.len());
                for &(cond_stmt, body_stmt) in branches {
                    let c = self.analyze_cond_stmt(cond_stmt)?;
                    self.cond_depth += 1;
                    let b_opt = self.analyze_stmt(body_stmt);
                    self.cond_depth -= 1;
                    let b = match b_opt {
                        Some(s) => s,
                        None => {
                            self.has_deopt_fallback = true;
                            FuncStmt::DeoptFallback
                        }
                    };
                    out_branches.push((c, b));
                }
                let else_s = match else_body {
                    Some(eb) => {
                        self.cond_depth += 1;
                        let e_opt = self.analyze_stmt(*eb);
                        self.cond_depth -= 1;
                        Some(Box::new(match e_opt {
                            Some(s) => s,
                            None => {
                                self.has_deopt_fallback = true;
                                FuncStmt::DeoptFallback
                            }
                        }))
                    }
                    None => None,
                };
                Some(FuncStmt::If {
                    branches: out_branches,
                    else_body: else_s,
                })
            }
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } if redirs.is_empty() => {
                let scrut = self.analyze_bytes_word(*scrutinee)?;
                let mut out_arms = Vec::with_capacity(arms.len());
                for arm in arms {
                    let mut pats = Vec::with_capacity(arm.patterns.len());
                    for &pw in &arm.patterns {
                        pats.push(self.analyze_case_pattern(pw)?);
                    }
                    self.cond_depth += 1;
                    let b_opt = self.analyze_stmt(arm.body);
                    self.cond_depth -= 1;
                    let body = match b_opt {
                        Some(s) => s,
                        None => {
                            if !matches!(arm.terminator, CaseTerminator::Break) {
                                return None;
                            }
                            self.has_deopt_fallback = true;
                            FuncStmt::DeoptFallback
                        }
                    };
                    out_arms.push(FuncCaseArm {
                        patterns: pats,
                        body,
                        terminator: arm.terminator,
                    });
                }
                Some(FuncStmt::Case {
                    scrutinee: scrut,
                    arms: out_arms,
                })
            }
            Stmt::Loop(lp) => self.analyze_loop_stmt(lp),
            Stmt::Flow(fc) => match fc {
                FlowControl::Return(opt) => {
                    let code = match opt {
                        None => None,
                        Some(w) => Some(self.analyze_int_word(*w)?),
                    };
                    Some(FuncStmt::Return(code))
                }
                FlowControl::Break(opt)
                    if self.loop_depth > 0 && is_flow_count_one(self.unit, *opt) =>
                {
                    Some(FuncStmt::Break)
                }
                FlowControl::Continue(opt)
                    if self.loop_depth > 0 && is_flow_count_one(self.unit, *opt) =>
                {
                    Some(FuncStmt::Continue)
                }
                _ => None,
            },
            Stmt::Simple(cmd) => self.analyze_simple_cmd(cmd),
            _ => None,
        }
    }

    fn analyze_loop_stmt(&mut self, lp: &LoopStmt) -> Option<FuncStmt> {
        let (kind, body_id) = match lp {
            LoopStmt::While { cond, body, redirs } if redirs.is_empty() => {
                let c = self.analyze_cond_stmt(*cond)?;
                (FuncLoopKind::While(c), *body)
            }
            LoopStmt::Until { cond, body, redirs } if redirs.is_empty() => {
                let c = self.analyze_cond_stmt(*cond)?;
                (FuncLoopKind::Until(c), *body)
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } if redirs.is_empty() => {
                if let Some(i) = init {
                    self.check_arith(*i)?;
                }
                if let Some(c) = cond {
                    self.check_arith(*c)?;
                }
                if let Some(s) = step {
                    self.check_arith(*s)?;
                }
                (
                    FuncLoopKind::CFor {
                        init: *init,
                        cond: *cond,
                        step: *step,
                    },
                    *body,
                )
            }
            _ => return None,
        };
        self.has_loops = true;
        self.loop_depth += 1;
        self.cond_depth += 1;
        let body = self.analyze_stmt(body_id);
        self.cond_depth -= 1;
        self.loop_depth -= 1;
        Some(FuncStmt::Loop {
            kind,
            body: Box::new(body?),
        })
    }

    fn analyze_case_pattern(&self, wid: WordId) -> Option<FuncCasePattern> {
        let word = &self.unit.word(wid)?.0;
        if word.parts.len() == 1 && matches!(word.parts[0], WordPart::Glob(GlobPart::Star)) {
            return Some(FuncCasePattern::Wildcard);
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
            && !self.state.policy.glob_nocase
            && let Some(lit) = extract_pure_literal(&word.parts)
        {
            return Some(FuncCasePattern::Literal(lit));
        }
        let pat = extract_constant_pattern(self.unit, wid)?;
        let raw = match &pat {
            CompiledPattern::Glob(b) => b.clone(),
            _ => return None,
        };
        if self.state.syntax.extended_glob
            && (raw.as_bytes().windows(4).any(|w| w == b"(#b)")
                || raw.as_bytes().windows(4).any(|w| w == b"(#m)"))
        {
            return None;
        }
        Some(FuncCasePattern::Glob { pattern: pat, raw })
    }

    fn analyze_simple_cmd(&mut self, cmd: &SimpleCmd) -> Option<FuncStmt> {
        if !cmd.redirs.is_empty() {
            return None;
        }
        if cmd.args.is_empty() {
            return self.analyze_bare_assigns(&cmd.assigns);
        }
        if !cmd.assigns.is_empty() {
            return None;
        }
        let first = extract_pure_literal(&self.unit.word(cmd.args[0])?.0.parts)?;
        match first.as_bytes() {
            b"return" if matches!(cmd.args.len(), 1 | 2) => {
                self.mark_builtin_checked(b"return");
                let code = match cmd.args.get(1) {
                    None => None,
                    Some(&w) => Some(self.analyze_int_word(w)?),
                };
                Some(FuncStmt::Return(code))
            }
            b":" if cmd.args.len() == 1 => {
                self.mark_builtin_checked(b":");
                Some(FuncStmt::SetStatus(0))
            }
            b"true" if cmd.args.len() == 1 => {
                self.mark_builtin_checked(b"true");
                Some(FuncStmt::SetStatus(0))
            }
            b"false" if cmd.args.len() == 1 => {
                self.mark_builtin_checked(b"false");
                Some(FuncStmt::SetStatus(1))
            }
            b"break" if self.loop_depth > 0 && matches!(cmd.args.len(), 1 | 2) => {
                if !is_flow_count_one(self.unit, cmd.args.get(1).copied()) {
                    return None;
                }
                self.mark_builtin_checked(b"break");
                Some(FuncStmt::Break)
            }
            b"continue" if self.loop_depth > 0 && matches!(cmd.args.len(), 1 | 2) => {
                if !is_flow_count_one(self.unit, cmd.args.get(1).copied()) {
                    return None;
                }
                self.mark_builtin_checked(b"continue");
                Some(FuncStmt::Continue)
            }
            b"local" => self.analyze_local_decl(b"local", &cmd.args[1..], false),
            b"typeset" => self.analyze_local_decl(b"typeset", &cmd.args[1..], false),
            b"integer" => self.analyze_local_decl(b"integer", &cmd.args[1..], true),
            _ => None,
        }
    }

    fn analyze_local_decl(
        &mut self,
        cmd_name: &'static [u8],
        args: &[WordId],
        mut is_int: bool,
    ) -> Option<FuncStmt> {
        if self.cond_depth > 0 || args.is_empty() {
            return None;
        }
        self.mark_builtin_checked(cmd_name);
        let mut idx = 0usize;
        while idx < args.len() {
            let word = &self.unit.word(args[idx])?.0;
            let Some(lit) = extract_pure_literal(&word.parts) else {
                break;
            };
            let b = lit.as_bytes();
            if b == b"--" {
                idx += 1;
                break;
            }
            if b == b"-i" {
                is_int = true;
                idx += 1;
                continue;
            }
            if b.starts_with(b"-") || b.starts_with(b"+") {
                return None;
            }
            break;
        }
        if idx >= args.len() {
            return None;
        }
        let mut seq = Vec::with_capacity(args.len() - idx);
        for &wid in &args[idx..] {
            seq.push(self.analyze_one_local_arg(wid, is_int)?);
        }
        Some(match seq.len() {
            0 => FuncStmt::SetStatus(0),
            1 => seq.pop().expect("len 1"),
            _ => FuncStmt::Seq(seq),
        })
    }

    fn analyze_one_local_arg(&mut self, wid: WordId, force_int: bool) -> Option<FuncStmt> {
        let word = &self.unit.word(wid)?.0;
        if let Some(lit) = extract_pure_literal(&word.parts) {
            let bytes = lit.as_bytes();
            if let Some(eq_pos) = bytes.iter().position(|&b| b == b'=') {
                if eq_pos == 0 || bytes[eq_pos - 1] == b'+' {
                    return None;
                }
                let name = &bytes[..eq_pos];
                let rhs = &bytes[eq_pos + 1..];
                let sym = self.lookup_valid_ident(name)?;
                let want_int = force_int || self.forced_int.contains(&sym);
                if want_int {
                    let n = if rhs.is_empty() {
                        0
                    } else {
                        parse_decimal_i64(rhs)?
                    };
                    let dst = self.declare_local_int(sym)?;
                    return Some(FuncStmt::IntAssign {
                        dst,
                        expr: FuncIntExpr::Const(n),
                    });
                }
                let dst = self.declare_local_bytes(sym)?;
                return Some(FuncStmt::BytesAssign {
                    dst,
                    expr: FuncBytesExpr::Literal(SmallBytes::from_slice(rhs)),
                });
            }
            let sym = self.lookup_valid_ident(bytes)?;
            let want_int = force_int || self.forced_int.contains(&sym);
            return if want_int {
                let dst = self.declare_local_int(sym)?;
                Some(FuncStmt::IntAssign {
                    dst,
                    expr: FuncIntExpr::Const(0),
                })
            } else {
                let dst = self.declare_local_bytes(sym)?;
                Some(FuncStmt::BytesAssign {
                    dst,
                    expr: FuncBytesExpr::Literal(SmallBytes::empty()),
                })
            };
        }

        // `local x=$1` is parsed as `DoubleQuoted([Literal(x), Literal(=), ...rhs])`.
        if word.parts.len() == 1
            && let WordPart::DoubleQuoted(inner) = &word.parts[0]
            && inner.len() >= 2
            && let WordPart::Literal { bytes: lhs, .. } = &inner[0]
            && let WordPart::Literal { bytes: eq, .. } = &inner[1]
            && eq.as_bytes() == b"="
        {
            let sym = self.lookup_valid_ident(lhs.as_bytes())?;
            let rhs_parts = &inner[2..];
            let want_int = force_int || self.forced_int.contains(&sym);
            if want_int {
                let expr = if rhs_parts.is_empty() {
                    FuncIntExpr::Const(0)
                } else {
                    self.analyze_int_parts(rhs_parts)?
                };
                let dst = self.declare_local_int(sym)?;
                return Some(FuncStmt::IntAssign { dst, expr });
            }
            let expr = self.analyze_bytes_parts(rhs_parts)?;
            let dst = self.declare_local_bytes(sym)?;
            return Some(FuncStmt::BytesAssign { dst, expr });
        }
        None
    }

    fn lookup_valid_ident(&self, bytes: &[u8]) -> Option<Symbol> {
        if bytes.is_empty()
            || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
            || !bytes
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return None;
        }
        self.state.interner.lookup(bytes)
    }

    fn analyze_bare_assigns(&mut self, assigns: &[osh_hir::Assignment]) -> Option<FuncStmt> {
        let mut seq = Vec::with_capacity(assigns.len());
        for assign in assigns {
            if assign.scope != AssignScope::Default || assign.append {
                return None;
            }
            let AssignRhs::Scalar(rhs_word) = assign.rhs else {
                return None;
            };
            match assign.target {
                AssignTarget::Var(dst_sym) => {
                    seq.push(self.analyze_var_assign(dst_sym, rhs_word)?);
                }
                AssignTarget::Subscript { var, index } => {
                    if self.is_local_sym(var)
                        || !matches!(self.runtime_value_kind(var), Some(Value::AssocArray(_)))
                    {
                        return None;
                    }
                    let key = self.analyze_assoc_key_word(index)?;
                    let val = self.analyze_bytes_word(rhs_word)?;
                    let assoc_slot = self.use_assoc_var(var, true)?;
                    self.has_assoc_set = true;
                    seq.push(FuncStmt::AssocSet {
                        assoc_slot,
                        var_sym: var,
                        key,
                        val,
                    });
                }
            }
        }
        Some(match seq.len() {
            0 => FuncStmt::Empty,
            1 => seq.pop().expect("len 1"),
            _ => FuncStmt::Seq(seq),
        })
    }

    fn analyze_var_assign(&mut self, dst_sym: Symbol, rhs_word: WordId) -> Option<FuncStmt> {
        let word = &self.unit.word(rhs_word)?.0;

        if let Some(part) = unwrap_single_part(&word.parts) {
            match part {
                WordPart::Arith(aid) => {
                    self.check_arith(*aid)?;
                    let dst = self.use_int_var(dst_sym, false, false, true)?;
                    return Some(FuncStmt::IntAssign {
                        dst,
                        expr: FuncIntExpr::Arith(*aid),
                    });
                }
                WordPart::Param(p)
                    if matches!(p.op, ParamOp::Length)
                        && p.subscript.is_none()
                        && has_no_param_mods(p) =>
                {
                    let b_expr = match p.target {
                        ParamTarget::Named(src_sym) => {
                            FuncBytesExpr::Var(self.use_bytes_var(src_sym, true, false)?)
                        }
                        ParamTarget::Positional(n) if n >= 1 => {
                            FuncBytesExpr::Var(self.use_pos_bytes(n)?)
                        }
                        _ => return None,
                    };
                    let dst = self.use_int_var(dst_sym, false, false, true)?;
                    self.has_bytes_len = true;
                    return Some(FuncStmt::IntAssign {
                        dst,
                        expr: FuncIntExpr::BytesLen(Box::new(b_expr)),
                    });
                }
                WordPart::Param(p) if is_plain_named_param(p) => {
                    let ParamTarget::Named(src_sym) = p.target else {
                        return None;
                    };
                    if self.forced_int.contains(&dst_sym) || self.forced_int.contains(&src_sym) {
                        let src = self.use_int_var(src_sym, true, false, false)?;
                        let dst = self.use_int_var(dst_sym, false, false, true)?;
                        return Some(FuncStmt::IntAssign {
                            dst,
                            expr: FuncIntExpr::Var(src),
                        });
                    }
                }
                _ => {}
            }
        }

        if self.forced_int.contains(&dst_sym)
            && let Some(lit) = extract_pure_literal(&word.parts)
            && let Some(n) = parse_decimal_i64(lit.as_bytes())
        {
            let dst = self.use_int_var(dst_sym, false, false, true)?;
            return Some(FuncStmt::IntAssign {
                dst,
                expr: FuncIntExpr::Const(n),
            });
        }

        let expr = self.analyze_bytes_word(rhs_word)?;
        let dst = self.use_bytes_var(dst_sym, false, true)?;
        Some(FuncStmt::BytesAssign { dst, expr })
    }
}
