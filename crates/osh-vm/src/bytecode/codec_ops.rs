//! Opcode serialization and decoded-chunk bounds verification for `OSHB` bytecode bundles.

use osh_core::ExitStatus;
use osh_hir::{ArithId, CondId, HirDecoder, HirEncoder, StmtId, WordId};

use crate::bytecode::codec::BytecodeCodecError;
use crate::bytecode::{BytecodeChunk, Op, UnwindKind};

pub(super) fn validate_decoded_chunk(chunk: &BytecodeChunk) -> Result<(), BytecodeCodecError> {
    let op_len = chunk.ops.len();
    if op_len == 0 {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    if !chunk.pc_lines.is_empty() && chunk.pc_lines.len() != op_len {
        return Err(BytecodeCodecError::InvalidChunkIndex);
    }
    let stmts = chunk.unit.stmts.len();
    let words = chunk.unit.words.len();
    let redirs = chunk.unit.redirs.len();
    let ariths = chunk.unit.ariths.len();
    let conds = chunk.unit.conds.len();
    let rlists = chunk.redir_lists.len();

    let check_pc = |pc: u32| -> Result<(), BytecodeCodecError> {
        if (pc as usize) <= op_len {
            Ok(())
        } else {
            Err(BytecodeCodecError::InvalidChunkIndex)
        }
    };
    let check_stmt = |id: StmtId| -> Result<(), BytecodeCodecError> {
        if (id.0 as usize) < stmts {
            Ok(())
        } else {
            Err(BytecodeCodecError::InvalidChunkIndex)
        }
    };

    for &op in &chunk.ops {
        match op {
            Op::Nop
            | Op::SetStatus(_)
            | Op::PopRedirs
            | Op::PushLexicalScope
            | Op::PopLexicalScope
            | Op::RecordSinglePipeStatus
            | Op::NegateStatus
            | Op::SuppressErrEnter
            | Op::SuppressErrLeave
            | Op::LoopMarkBody
            | Op::LoopExit
            | Op::CaseEnd
            | Op::TryAlwaysEnd
            | Op::Safepoint
            | Op::ReturnFrame => {}
            Op::PushRedirs(idx) => {
                if (idx as usize) >= rlists {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
            Op::ExecSimple(id)
            | Op::ExecPipeline(id)
            | Op::ExecSubshell(id)
            | Op::ExecAsync { stmt: id, .. }
            | Op::ExecCoproc(id)
            | Op::DefFunc(id)
            | Op::CallAnonFunc(id)
            | Op::Flow(id)
            | Op::ForInInit { stmt: id, .. } => check_stmt(id)?,
            Op::ExecArithCmd(id) | Op::ExecArithEval(id) => {
                if (id.0 as usize) >= ariths {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
            Op::ExecCondCmd(id) => {
                if (id.0 as usize) >= conds {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
            Op::Jump(pc)
            | Op::JumpIfZero(pc)
            | Op::JumpIfNonZero(pc)
            | Op::ForInNext { exit_pc: pc, .. }
            | Op::SelectNext { exit_pc: pc, .. }
            | Op::RepeatNext { exit_pc: pc } => check_pc(pc)?,
            Op::LoopEnter {
                loop_id,
                break_pc,
                continue_pc,
            } => {
                if loop_id >= chunk.loop_count {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
                check_pc(break_pc)?;
                check_pc(continue_pc)?;
            }
            Op::LoopBackedge { loop_id, target_pc } => {
                if loop_id >= chunk.loop_count {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
                check_pc(target_pc)?;
            }
            Op::RepeatInit { count_word } | Op::CaseInit(count_word) => {
                if (count_word.0 as usize) >= words {
                    return Err(BytecodeCodecError::InvalidChunkIndex);
                }
            }
            Op::CaseTestArm {
                stmt, next_test_pc, ..
            } => {
                check_stmt(stmt)?;
                check_pc(next_test_pc)?;
            }
            Op::EnterAlwaysNormal {
                always_pc,
                after_pc,
            } => {
                check_pc(always_pc)?;
                check_pc(after_pc)?;
            }
        }
    }

    for list in &chunk.redir_lists {
        for &r in list {
            if (r.0 as usize) >= redirs {
                return Err(BytecodeCodecError::InvalidChunkIndex);
            }
        }
    }
    for &u in &chunk.unwind {
        check_pc(u.start_pc)?;
        check_pc(u.end_pc)?;
        if let UnwindKind::RunAlways {
            always_pc,
            after_pc,
        } = u.kind
        {
            check_pc(always_pc)?;
            check_pc(after_pc)?;
        }
    }
    for &h in &chunk.debug_hooks {
        check_stmt(h.stmt)?;
        check_pc(h.start_pc)?;
        check_pc(h.end_pc)?;
    }
    for &lm in &chunk.loop_meta {
        check_stmt(lm.stmt_id)?;
        check_pc(lm.cond_pc)?;
        check_pc(lm.exit_pc)?;
    }
    Ok(())
}

pub(super) fn encode_op(enc: &mut HirEncoder, op: Op) {
    match op {
        Op::Nop => enc.write_u8(0),
        Op::SetStatus(st) => {
            enc.write_u8(1);
            enc.write_zigzag_i32(st.code());
        }
        Op::PushRedirs(idx) => {
            enc.write_u8(2);
            enc.write_var_u32(idx);
        }
        Op::PopRedirs => enc.write_u8(3),
        Op::PushLexicalScope => enc.write_u8(4),
        Op::PopLexicalScope => enc.write_u8(5),
        Op::ExecSimple(id) => {
            enc.write_u8(6);
            enc.write_var_u32(id.0);
        }
        Op::ExecPipeline(id) => {
            enc.write_u8(7);
            enc.write_var_u32(id.0);
        }
        Op::RecordSinglePipeStatus => enc.write_u8(8),
        Op::ExecSubshell(id) => {
            enc.write_u8(9);
            enc.write_var_u32(id.0);
        }
        Op::ExecAsync { stmt, disown } => {
            enc.write_u8(10);
            enc.write_var_u32(stmt.0);
            enc.write_bool(disown);
        }
        Op::ExecCoproc(id) => {
            enc.write_u8(11);
            enc.write_var_u32(id.0);
        }
        Op::ExecArithCmd(id) => {
            enc.write_u8(12);
            enc.write_var_u32(id.0);
        }
        Op::ExecArithEval(id) => {
            enc.write_u8(13);
            enc.write_var_u32(id.0);
        }
        Op::ExecCondCmd(id) => {
            enc.write_u8(14);
            enc.write_var_u32(id.0);
        }
        Op::DefFunc(id) => {
            enc.write_u8(15);
            enc.write_var_u32(id.0);
        }
        Op::CallAnonFunc(id) => {
            enc.write_u8(16);
            enc.write_var_u32(id.0);
        }
        Op::Jump(pc) => {
            enc.write_u8(17);
            enc.write_var_u32(pc);
        }
        Op::JumpIfZero(pc) => {
            enc.write_u8(18);
            enc.write_var_u32(pc);
        }
        Op::JumpIfNonZero(pc) => {
            enc.write_u8(19);
            enc.write_var_u32(pc);
        }
        Op::NegateStatus => enc.write_u8(20),
        Op::SuppressErrEnter => enc.write_u8(21),
        Op::SuppressErrLeave => enc.write_u8(22),
        Op::LoopEnter {
            loop_id,
            break_pc,
            continue_pc,
        } => {
            enc.write_u8(23);
            enc.write_var_u32(loop_id);
            enc.write_var_u32(break_pc);
            enc.write_var_u32(continue_pc);
        }
        Op::LoopMarkBody => enc.write_u8(24),
        Op::LoopBackedge { loop_id, target_pc } => {
            enc.write_u8(25);
            enc.write_var_u32(loop_id);
            enc.write_var_u32(target_pc);
        }
        Op::LoopExit => enc.write_u8(26),
        Op::ForInInit { var, stmt } => {
            enc.write_u8(27);
            enc.write_sym(var);
            enc.write_var_u32(stmt.0);
        }
        Op::ForInNext { var, exit_pc } => {
            enc.write_u8(28);
            enc.write_sym(var);
            enc.write_var_u32(exit_pc);
        }
        Op::SelectNext { var, exit_pc } => {
            enc.write_u8(29);
            enc.write_sym(var);
            enc.write_var_u32(exit_pc);
        }
        Op::RepeatInit { count_word } => {
            enc.write_u8(30);
            enc.write_var_u32(count_word.0);
        }
        Op::RepeatNext { exit_pc } => {
            enc.write_u8(31);
            enc.write_var_u32(exit_pc);
        }
        Op::CaseInit(word) => {
            enc.write_u8(32);
            enc.write_var_u32(word.0);
        }
        Op::CaseTestArm {
            stmt,
            arm_idx,
            next_test_pc,
        } => {
            enc.write_u8(33);
            enc.write_var_u32(stmt.0);
            enc.write_var_u32(arm_idx);
            enc.write_var_u32(next_test_pc);
        }
        Op::CaseEnd => enc.write_u8(34),
        Op::EnterAlwaysNormal {
            always_pc,
            after_pc,
        } => {
            enc.write_u8(35);
            enc.write_var_u32(always_pc);
            enc.write_var_u32(after_pc);
        }
        Op::TryAlwaysEnd => enc.write_u8(36),
        Op::Flow(id) => {
            enc.write_u8(37);
            enc.write_var_u32(id.0);
        }
        Op::Safepoint => enc.write_u8(38),
        Op::ReturnFrame => enc.write_u8(39),
    }
}

pub(super) fn decode_op(dec: &mut HirDecoder<'_>) -> Result<Op, BytecodeCodecError> {
    let op = match dec.read_u8()? {
        0 => Op::Nop,
        1 => Op::SetStatus(ExitStatus(dec.read_zigzag_i32()?)),
        2 => Op::PushRedirs(dec.read_var_u32()?),
        3 => Op::PopRedirs,
        4 => Op::PushLexicalScope,
        5 => Op::PopLexicalScope,
        6 => Op::ExecSimple(StmtId(dec.read_var_u32()?)),
        7 => Op::ExecPipeline(StmtId(dec.read_var_u32()?)),
        8 => Op::RecordSinglePipeStatus,
        9 => Op::ExecSubshell(StmtId(dec.read_var_u32()?)),
        10 => Op::ExecAsync {
            stmt: StmtId(dec.read_var_u32()?),
            disown: dec.read_bool()?,
        },
        11 => Op::ExecCoproc(StmtId(dec.read_var_u32()?)),
        12 => Op::ExecArithCmd(ArithId(dec.read_var_u32()?)),
        13 => Op::ExecArithEval(ArithId(dec.read_var_u32()?)),
        14 => Op::ExecCondCmd(CondId(dec.read_var_u32()?)),
        15 => Op::DefFunc(StmtId(dec.read_var_u32()?)),
        16 => Op::CallAnonFunc(StmtId(dec.read_var_u32()?)),
        17 => Op::Jump(dec.read_var_u32()?),
        18 => Op::JumpIfZero(dec.read_var_u32()?),
        19 => Op::JumpIfNonZero(dec.read_var_u32()?),
        20 => Op::NegateStatus,
        21 => Op::SuppressErrEnter,
        22 => Op::SuppressErrLeave,
        23 => Op::LoopEnter {
            loop_id: dec.read_var_u32()?,
            break_pc: dec.read_var_u32()?,
            continue_pc: dec.read_var_u32()?,
        },
        24 => Op::LoopMarkBody,
        25 => Op::LoopBackedge {
            loop_id: dec.read_var_u32()?,
            target_pc: dec.read_var_u32()?,
        },
        26 => Op::LoopExit,
        27 => Op::ForInInit {
            var: dec.read_sym()?,
            stmt: StmtId(dec.read_var_u32()?),
        },
        28 => Op::ForInNext {
            var: dec.read_sym()?,
            exit_pc: dec.read_var_u32()?,
        },
        29 => Op::SelectNext {
            var: dec.read_sym()?,
            exit_pc: dec.read_var_u32()?,
        },
        30 => Op::RepeatInit {
            count_word: WordId(dec.read_var_u32()?),
        },
        31 => Op::RepeatNext {
            exit_pc: dec.read_var_u32()?,
        },
        32 => Op::CaseInit(WordId(dec.read_var_u32()?)),
        33 => Op::CaseTestArm {
            stmt: StmtId(dec.read_var_u32()?),
            arm_idx: dec.read_var_u32()?,
            next_test_pc: dec.read_var_u32()?,
        },
        34 => Op::CaseEnd,
        35 => Op::EnterAlwaysNormal {
            always_pc: dec.read_var_u32()?,
            after_pc: dec.read_var_u32()?,
        },
        36 => Op::TryAlwaysEnd,
        37 => Op::Flow(StmtId(dec.read_var_u32()?)),
        38 => Op::Safepoint,
        39 => Op::ReturnFrame,
        _ => return Err(BytecodeCodecError::InvalidOpTag),
    };
    Ok(op)
}
