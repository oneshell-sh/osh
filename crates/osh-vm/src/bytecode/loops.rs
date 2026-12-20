//! Loop and `case` statement bytecode lowering helpers.

use osh_hir::{ArithId, CaseArm, CaseTerminator, HirUnit, LoopStmt, RedirId, Stmt, StmtId, WordId};
use smallvec::SmallVec;

use crate::bytecode::{Compiler, Op, UnwindEntry, UnwindKind};
use crate::error::VmError;

impl Compiler<'_> {
    #[inline]
    pub(super) fn stmt_lineno(&mut self, offset: u32) -> Option<u32> {
        self.funsub_for_line
            .or_else(|| self.lineno_at_offset(offset))
    }

    pub(super) fn init_bash_line_context(
        &mut self,
        root: StmtId,
        has_lines: bool,
        func_id: Option<u64>,
    ) {
        if !has_lines || func_id.is_some() || self.unit.dialect != osh_core::DialectId::Bash {
            return;
        }
        let end_off = find_enclosing_subshell_close(self.unit, root);
        self.subshell_end_line = end_off.and_then(|end| self.lineno_at_offset(end));
        if self.subshell_end_line.is_none()
            && let Some((open_off, body_start)) = find_dollar_paren_bounds(self.unit, root)
            && let (Some(open_ln), Some(body_ln)) = (
                self.lineno_at_offset(open_off),
                self.lineno_at_offset(body_start),
            )
        {
            self.line_shift = body_ln.saturating_sub(open_ln);
        }
        if self.subshell_end_line.is_none() && self.line_shift == 0 {
            self.in_bash_funsub = has_funsub_open(self.unit, root);
        }
    }

    pub(super) fn with_bash_compound_redirs(
        &mut self,
        redirs: &SmallVec<[RedirId; 2]>,
        body: impl FnOnce(&mut Self) -> Result<(), VmError>,
    ) -> Result<(), VmError> {
        let Some(end_ln) = self.subshell_end_line.filter(|_| !redirs.is_empty()) else {
            return self.with_redirs(redirs, body);
        };
        let inner_ln = self.current_line;
        self.current_line = end_ln;
        self.with_redirs(redirs, |c| {
            c.current_line = inner_ln;
            body(c)
        })
    }

    pub(super) fn compile_case(
        &mut self,
        id: StmtId,
        scrutinee: WordId,
        arms: &[CaseArm],
        redirs: &SmallVec<[RedirId; 2]>,
    ) -> Result<(), VmError> {
        self.with_bash_compound_redirs(redirs, |c| {
            c.emit(Op::CaseInit(scrutinee));
            let case_start = c.pc();
            let mut end_jumps = Vec::new();
            let mut fallthrough_jumps: Vec<(usize, usize)> = Vec::new();
            let mut body_pcs: Vec<u32> = Vec::with_capacity(arms.len());

            for (idx, arm) in arms.iter().enumerate() {
                let test_idx = c.emit(Op::CaseTestArm {
                    stmt: id,
                    arm_idx: idx as u32,
                    next_test_pc: 0,
                });
                body_pcs.push(c.pc());
                c.compile_sublist(arm.body)?;
                match arm.terminator {
                    CaseTerminator::Break => {
                        end_jumps.push(c.emit(Op::Jump(0)));
                    }
                    CaseTerminator::Fallthrough => {
                        let j = c.emit(Op::Jump(0));
                        fallthrough_jumps.push((idx + 1, j));
                    }
                    CaseTerminator::ContinueTest => {}
                }
                let after_arm = c.pc();
                c.ops[test_idx] = Op::CaseTestArm {
                    stmt: id,
                    arm_idx: idx as u32,
                    next_test_pc: after_arm,
                };
            }

            let case_end_pc = c.pc();
            for j in end_jumps {
                c.ops[j] = Op::Jump(case_end_pc);
            }
            for (target_arm, j) in fallthrough_jumps {
                let target_pc = body_pcs.get(target_arm).copied().unwrap_or(case_end_pc);
                c.ops[j] = Op::Jump(target_pc);
            }
            c.unwind.push(UnwindEntry {
                start_pc: case_start,
                end_pc: case_end_pc,
                kind: UnwindKind::PopCase,
            });
            c.emit(Op::CaseEnd);
            Ok(())
        })
    }

    pub(super) fn compile_loop(
        &mut self,
        stmt_id: StmtId,
        loop_stmt: &LoopStmt,
    ) -> Result<(), VmError> {
        match loop_stmt {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                let is_while = matches!(loop_stmt, LoopStmt::While { .. });
                let cond = *cond;
                let body = *body;
                self.with_bash_compound_redirs(redirs, |c| {
                    let loop_id = c.alloc_loop_id(stmt_id);
                    let enter_idx = c.emit(Op::LoopEnter {
                        loop_id,
                        break_pc: 0,
                        continue_pc: 0,
                    });
                    let cond_pc = c.pc();
                    c.with_suppressed_err(|c2| c2.compile_sublist(cond))?;
                    let j_exit = if is_while {
                        c.emit(Op::JumpIfNonZero(0))
                    } else {
                        c.emit(Op::JumpIfZero(0))
                    };
                    c.emit(Op::LoopMarkBody);
                    c.compile_sublist(body)?;
                    c.emit(Op::LoopBackedge {
                        loop_id,
                        target_pc: cond_pc,
                    });
                    let exit_pc = c.pc();
                    c.ops[j_exit] = if is_while {
                        Op::JumpIfNonZero(exit_pc)
                    } else {
                        Op::JumpIfZero(exit_pc)
                    };
                    c.ops[enter_idx] = Op::LoopEnter {
                        loop_id,
                        break_pc: exit_pc,
                        continue_pc: cond_pc,
                    };
                    c.set_loop_meta(loop_id, cond_pc, exit_pc);
                    c.emit(Op::LoopExit);
                    Ok(())
                })
            }
            LoopStmt::ForIn {
                var, body, redirs, ..
            }
            | LoopStmt::Select {
                var, body, redirs, ..
            } => {
                let is_select = matches!(loop_stmt, LoopStmt::Select { .. });
                let var = *var;
                let body = *body;
                self.with_bash_compound_redirs(redirs, |c| {
                    let loop_id = c.alloc_loop_id(stmt_id);
                    let enter_idx = c.emit(Op::LoopEnter {
                        loop_id,
                        break_pc: 0,
                        continue_pc: 0,
                    });
                    c.emit(Op::ForInInit { var, stmt: stmt_id });
                    let next_pc = c.pc();
                    let next_idx = if is_select {
                        c.emit(Op::SelectNext { var, exit_pc: 0 })
                    } else {
                        c.emit(Op::ForInNext { var, exit_pc: 0 })
                    };
                    c.emit(Op::LoopMarkBody);
                    let prev_for_line =
                        if c.in_bash_funsub && !is_select && c.current_line != u32::MAX {
                            c.funsub_for_line.replace(c.current_line.saturating_add(1))
                        } else {
                            c.funsub_for_line
                        };
                    let body_res = c.compile_sublist(body);
                    c.funsub_for_line = prev_for_line;
                    body_res?;
                    c.emit(Op::LoopBackedge {
                        loop_id,
                        target_pc: next_pc,
                    });
                    let exit_pc = c.pc();
                    c.ops[next_idx] = if is_select {
                        Op::SelectNext { var, exit_pc }
                    } else {
                        Op::ForInNext { var, exit_pc }
                    };
                    c.ops[enter_idx] = Op::LoopEnter {
                        loop_id,
                        break_pc: exit_pc,
                        continue_pc: next_pc,
                    };
                    c.set_loop_meta(loop_id, next_pc, exit_pc);
                    c.emit(Op::LoopExit);
                    Ok(())
                })
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                let init = *init;
                let cond = *cond;
                let step = *step;
                let body = *body;
                self.with_bash_compound_redirs(redirs, |c| {
                    let loop_id = c.alloc_loop_id(stmt_id);
                    let enter_idx = c.emit(Op::LoopEnter {
                        loop_id,
                        break_pc: 0,
                        continue_pc: 0,
                    });
                    let mut clauses: SmallVec<[usize; 3]> = SmallVec::new();
                    let mut emit_clause = |c: &mut Self, clause: Option<ArithId>, is_cond| {
                        if let Some(expr) = clause {
                            clauses.push(c.emit(Op::ForArith {
                                expr,
                                is_cond,
                                exit_pc: 0,
                            }));
                        }
                    };
                    emit_clause(c, init, false);
                    let cond_pc = c.pc();
                    emit_clause(c, cond, true);
                    c.emit(Op::LoopMarkBody);
                    c.compile_sublist(body)?;
                    let step_pc = c.pc();
                    emit_clause(c, step, false);
                    c.emit(Op::LoopBackedge {
                        loop_id,
                        target_pc: cond_pc,
                    });
                    let exit_pc = c.pc();
                    for idx in clauses {
                        if let Op::ForArith { exit_pc: pc, .. } = &mut c.ops[idx] {
                            *pc = exit_pc;
                        }
                    }
                    c.ops[enter_idx] = Op::LoopEnter {
                        loop_id,
                        break_pc: exit_pc,
                        continue_pc: step_pc,
                    };
                    c.set_loop_meta(loop_id, cond_pc, exit_pc);
                    c.emit(Op::LoopExit);
                    Ok(())
                })
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                let count = *count;
                let body = *body;
                self.with_bash_compound_redirs(redirs, |c| {
                    let loop_id = c.alloc_loop_id(stmt_id);
                    let enter_idx = c.emit(Op::LoopEnter {
                        loop_id,
                        break_pc: 0,
                        continue_pc: 0,
                    });
                    c.emit(Op::RepeatInit { count_word: count });
                    let next_pc = c.pc();
                    let next_idx = c.emit(Op::RepeatNext { exit_pc: 0 });
                    c.emit(Op::LoopMarkBody);
                    c.compile_sublist(body)?;
                    c.emit(Op::LoopBackedge {
                        loop_id,
                        target_pc: next_pc,
                    });
                    let exit_pc = c.pc();
                    c.ops[next_idx] = Op::RepeatNext { exit_pc };
                    c.ops[enter_idx] = Op::LoopEnter {
                        loop_id,
                        break_pc: exit_pc,
                        continue_pc: next_pc,
                    };
                    c.set_loop_meta(loop_id, next_pc, exit_pc);
                    c.emit(Op::LoopExit);
                    Ok(())
                })
            }
        }
    }
}

pub(super) fn has_funsub_open(unit: &HirUnit, mut id: StmtId) -> bool {
    let Some(body_start) = (|| -> Option<u32> {
        loop {
            let (stmt, sp) = unit.stmt(id)?;
            match stmt {
                Stmt::List { first, .. } => id = *first,
                Stmt::Pipeline { stages, .. } if !stages.is_empty() => id = stages[0],
                _ => return Some(sp.start),
            }
        }
    })() else {
        return false;
    };
    let Some(src) = unit.source.as_ref().map(osh_core::SmallBytes::as_bytes) else {
        return false;
    };
    let mut pos = (body_start.saturating_sub(unit.source_byte_base) as usize).min(src.len());
    while pos > 0 && matches!(src[pos - 1], b' ' | b'\t' | b'\n' | b'\r' | b'|') {
        pos -= 1;
    }
    pos >= 2 && &src[pos - 2..pos] == b"${"
}

pub(super) fn find_dollar_paren_bounds(unit: &HirUnit, mut id: StmtId) -> Option<(u32, u32)> {
    let body_start = loop {
        let (stmt, sp) = unit.stmt(id)?;
        match stmt {
            Stmt::List { first, .. } => id = *first,
            Stmt::Pipeline { stages, .. } if !stages.is_empty() => id = stages[0],
            _ => break sp.start,
        }
    };
    let src = unit.source.as_ref()?.as_bytes();
    let mut pos = (body_start.saturating_sub(unit.source_byte_base) as usize).min(src.len());
    while pos > 0 && matches!(src[pos - 1], b' ' | b'\t' | b'\n' | b'\r') {
        pos -= 1;
    }
    if pos >= 2 && &src[pos - 2..pos] == b"$(" {
        return Some((unit.source_byte_base + (pos - 2) as u32, body_start));
    }
    None
}

pub(super) fn find_enclosing_subshell_close(unit: &HirUnit, root: StmtId) -> Option<u32> {
    let sub_start = unit.stmts.iter().find_map(|(s, sp)| {
        matches!(s, Stmt::Subshell { body, .. } if *body == root).then_some(sp.end)
    })?;
    let src = unit.source.as_ref()?.as_bytes();
    let max_end = trailing_stmt_end(unit, root).max(sub_start);
    let mut pos = (max_end.saturating_sub(unit.source_byte_base) as usize).min(src.len());
    while pos < src.len() {
        match src[pos] {
            b' ' | b'\t' | b'\r' | b'\n' => pos += 1,
            b'#' => {
                while pos < src.len() && src[pos] != b'\n' {
                    pos += 1;
                }
            }
            b')' => return Some(unit.source_byte_base + pos as u32),
            _ => break,
        }
    }
    Some(sub_start)
}

fn trailing_stmt_end(unit: &HirUnit, mut id: StmtId) -> u32 {
    let mut max_end = 0u32;
    for _ in 0..64 {
        let Some((stmt, span)) = unit.stmt(id) else {
            break;
        };
        max_end = max_end.max(span.end);
        match stmt {
            Stmt::List { second, .. } => id = *second,
            Stmt::Pipeline { stages, .. } if !stages.is_empty() => {
                id = stages[stages.len() - 1];
            }
            Stmt::Block { body, redirs, .. } => {
                for &r in redirs {
                    if let Some((_, rsp)) = unit.redir(r) {
                        max_end = max_end.max(rsp.end);
                    }
                }
                id = *body;
            }
            Stmt::Simple(sc) => {
                if let Some(&w) = sc.args.last()
                    && let Some((_, wsp)) = unit.word(w)
                {
                    max_end = max_end.max(wsp.end);
                }
                for &r in &sc.redirs {
                    if let Some((_, rsp)) = unit.redir(r) {
                        max_end = max_end.max(rsp.end);
                    }
                }
                break;
            }
            _ => break,
        }
    }
    max_end
}
