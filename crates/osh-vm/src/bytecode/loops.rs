//! Loop and `case` statement bytecode lowering helpers.

use osh_hir::{ArithId, CaseArm, CaseTerminator, LoopStmt, RedirId, StmtId, WordId};
use smallvec::SmallVec;

use crate::bytecode::{Compiler, Op, UnwindEntry, UnwindKind};
use crate::error::VmError;

impl Compiler<'_> {
    pub(super) fn compile_case(
        &mut self,
        id: StmtId,
        scrutinee: WordId,
        arms: &[CaseArm],
        redirs: &SmallVec<[RedirId; 2]>,
    ) -> Result<(), VmError> {
        self.with_redirs(redirs, |c| {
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
                self.with_redirs(redirs, |c| {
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
                self.with_redirs(redirs, |c| {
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
                    c.compile_sublist(body)?;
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
                self.with_redirs(redirs, |c| {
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
                self.with_redirs(redirs, |c| {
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
