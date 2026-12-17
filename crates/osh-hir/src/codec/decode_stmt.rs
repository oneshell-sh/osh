//! Binary decoder for `OSHC` statements, loops, assignments, and redirections.

use osh_core::Fd;
use smallvec::SmallVec;

use crate::codec::CodecError;
use crate::codec::decode::Decoder;
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, BlockScopeKind, CaseArm,
    CaseTerminator, FlowControl, FuncDefAttrs, HereDocBody, ListOp, LoopStmt, OpenMode, Redir,
    RedirFd, RedirKind, SimpleCmd, Stmt,
};

impl Decoder<'_> {
    pub(super) fn read_stmt(&mut self) -> Result<Stmt, CodecError> {
        match self.read_u8()? {
            0 => Ok(Stmt::Empty),
            1 => {
                let a_len = self.read_var_usize()?;
                let mut assigns = SmallVec::with_capacity(self.checked_count(a_len)?);
                for _ in 0..a_len {
                    assigns.push(self.read_assignment()?);
                }
                let args = self.read_words()?;
                let redirs = self.read_redirs()?;
                Ok(Stmt::Simple(SimpleCmd {
                    assigns,
                    args,
                    redirs,
                }))
            }
            2 => {
                let s_len = self.read_var_usize()?;
                let mut stages = SmallVec::with_capacity(self.checked_count(s_len)?);
                for _ in 0..s_len {
                    stages.push(self.read_stmt_id()?);
                }
                let p_len = self.read_var_usize()?;
                let mut pipe_stderr = SmallVec::with_capacity(self.checked_count(p_len)?);
                for _ in 0..p_len {
                    pipe_stderr.push(self.read_bool()?);
                }
                let negated = self.read_bool()?;
                let timed = self.read_bool()?;
                Ok(Stmt::Pipeline {
                    stages,
                    pipe_stderr,
                    negated,
                    timed,
                })
            }
            3 => {
                let first = self.read_stmt_id()?;
                let op = match self.read_u8()? {
                    0 => ListOp::Seq,
                    1 => ListOp::And,
                    2 => ListOp::Or,
                    3 => ListOp::Async,
                    4 => ListOp::Disown,
                    _ => return Err(CodecError::InvalidTag),
                };
                let second = self.read_stmt_id()?;
                Ok(Stmt::List { first, op, second })
            }
            4 => Ok(Stmt::Subshell {
                body: self.read_stmt_id()?,
                redirs: self.read_redirs()?,
            }),
            5 => {
                let body = self.read_stmt_id()?;
                let scope = match self.read_u8()? {
                    0 => BlockScopeKind::Shared,
                    1 => BlockScopeKind::Lexical,
                    _ => return Err(CodecError::InvalidTag),
                };
                let redirs = self.read_redirs()?;
                Ok(Stmt::Block {
                    body,
                    scope,
                    redirs,
                })
            }
            6 => {
                let b_len = self.read_var_usize()?;
                let mut branches = SmallVec::with_capacity(self.checked_count(b_len)?);
                for _ in 0..b_len {
                    branches.push((self.read_stmt_id()?, self.read_stmt_id()?));
                }
                let else_body = self.read_opt_stmt_id()?;
                let redirs = self.read_redirs()?;
                Ok(Stmt::If {
                    branches,
                    else_body,
                    redirs,
                })
            }
            7 => Ok(Stmt::Loop(self.read_loop_stmt()?)),
            8 => {
                let scrutinee = self.read_word_id()?;
                let a_len = self.read_var_usize()?;
                let mut arms = SmallVec::with_capacity(self.checked_count(a_len)?);
                for _ in 0..a_len {
                    let patterns = self.read_words()?;
                    let body = self.read_stmt_id()?;
                    let terminator = match self.read_u8()? {
                        0 => CaseTerminator::Break,
                        1 => CaseTerminator::Fallthrough,
                        2 => CaseTerminator::ContinueTest,
                        _ => return Err(CodecError::InvalidTag),
                    };
                    arms.push(CaseArm {
                        patterns,
                        body,
                        terminator,
                    });
                }
                let redirs = self.read_redirs()?;
                Ok(Stmt::Case {
                    scrutinee,
                    arms,
                    redirs,
                })
            }
            9 => {
                let names = self.read_words()?;
                let body = self.read_stmt_id()?;
                let sticky_emulation = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_dialect()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                let has_trailing_redirs = self.read_bool()?;
                let traced = self.read_bool()?;
                let source_text = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_small_bytes()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(Stmt::FuncDef {
                    names,
                    body,
                    attrs: FuncDefAttrs {
                        sticky_emulation,
                        has_trailing_redirs,
                        traced,
                        source_text,
                    },
                })
            }
            10 => Ok(Stmt::AnonFunc {
                body: self.read_stmt_id()?,
                args: self.read_words()?,
                redirs: self.read_redirs()?,
                traced: self.read_bool()?,
            }),
            11 => Ok(Stmt::ArithCmd {
                expr: self.read_arith_id()?,
                redirs: self.read_redirs()?,
            }),
            12 => Ok(Stmt::CondCmd {
                expr: self.read_cond_id()?,
                redirs: self.read_redirs()?,
            }),
            13 => Ok(Stmt::TryAlways {
                try_body: self.read_stmt_id()?,
                always_body: self.read_stmt_id()?,
            }),
            14 => {
                let name = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_sym()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                let body = self.read_stmt_id()?;
                Ok(Stmt::Coproc { name, body })
            }
            15 => {
                let flow = match self.read_u8()? {
                    0 => FlowControl::Return(self.read_opt_word_id()?),
                    1 => FlowControl::Break(self.read_opt_word_id()?),
                    2 => FlowControl::Continue(self.read_opt_word_id()?),
                    3 => FlowControl::Exit(self.read_opt_word_id()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(Stmt::Flow(flow))
            }
            _ => Err(CodecError::InvalidTag),
        }
    }

    fn read_loop_stmt(&mut self) -> Result<LoopStmt, CodecError> {
        match self.read_u8()? {
            0 => Ok(LoopStmt::While {
                cond: self.read_stmt_id()?,
                body: self.read_stmt_id()?,
                redirs: self.read_redirs()?,
            }),
            1 => Ok(LoopStmt::Until {
                cond: self.read_stmt_id()?,
                body: self.read_stmt_id()?,
                redirs: self.read_redirs()?,
            }),
            2 => {
                let var = self.read_sym()?;
                let items = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_words()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(LoopStmt::ForIn {
                    var,
                    items,
                    body: self.read_stmt_id()?,
                    redirs: self.read_redirs()?,
                })
            }
            3 => Ok(LoopStmt::CFor {
                init: self.read_opt_arith_id()?,
                cond: self.read_opt_arith_id()?,
                step: self.read_opt_arith_id()?,
                body: self.read_stmt_id()?,
                redirs: self.read_redirs()?,
            }),
            4 => Ok(LoopStmt::Repeat {
                count: self.read_word_id()?,
                body: self.read_stmt_id()?,
                redirs: self.read_redirs()?,
            }),
            5 => {
                let var = self.read_sym()?;
                let items = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_words()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(LoopStmt::Select {
                    var,
                    items,
                    body: self.read_stmt_id()?,
                    redirs: self.read_redirs()?,
                })
            }
            _ => Err(CodecError::InvalidTag),
        }
    }

    fn read_assignment(&mut self) -> Result<Assignment, CodecError> {
        let scope = match self.read_u8()? {
            0 => AssignScope::Default,
            1 => AssignScope::EnvPrefix,
            2 => AssignScope::Local,
            3 => AssignScope::Global,
            4 => AssignScope::Export,
            5 => AssignScope::Readonly,
            6 => AssignScope::Integer,
            7 => AssignScope::Float,
            8 => AssignScope::Array,
            9 => AssignScope::Assoc,
            _ => return Err(CodecError::InvalidTag),
        };
        let target = match self.read_u8()? {
            0 => AssignTarget::Var(self.read_sym()?),
            1 => AssignTarget::Subscript {
                var: self.read_sym()?,
                index: self.read_word_id()?,
            },
            _ => return Err(CodecError::InvalidTag),
        };
        let append = self.read_bool()?;
        let rhs = match self.read_u8()? {
            0 => AssignRhs::Scalar(self.read_word_id()?),
            1 => {
                let len = self.read_var_usize()?;
                let mut items = SmallVec::with_capacity(self.checked_count(len)?);
                for _ in 0..len {
                    items.push(match self.read_u8()? {
                        0 => ArrayInitItem::Value(self.read_word_id()?),
                        1 => ArrayInitItem::Keyed {
                            key: self.read_word_id()?,
                            value: self.read_word_id()?,
                            append: self.read_bool()?,
                        },
                        _ => return Err(CodecError::InvalidTag),
                    });
                }
                AssignRhs::Array(items)
            }
            _ => return Err(CodecError::InvalidTag),
        };
        Ok(Assignment {
            scope,
            target,
            append,
            rhs,
        })
    }

    pub(super) fn read_redir(&mut self) -> Result<Redir, CodecError> {
        let fd = match self.read_u8()? {
            0 => RedirFd::Default,
            1 => {
                let raw = self.read_var_u32()?;
                let raw_i32 = i32::try_from(raw).map_err(|_| CodecError::InvalidFd)?;
                let f = Fd::new(raw_i32).map_err(|_| CodecError::InvalidFd)?;
                RedirFd::Explicit(f)
            }
            2 => RedirFd::VarAlloc(self.read_sym()?),
            _ => return Err(CodecError::InvalidTag),
        };
        let kind = match self.read_u8()? {
            0 => {
                let mode = match self.read_u8()? {
                    0 => OpenMode::Read,
                    1 => OpenMode::Write,
                    2 => OpenMode::WriteClobber,
                    3 => OpenMode::Append,
                    4 => OpenMode::AppendClobber,
                    5 => OpenMode::ReadWrite,
                    _ => return Err(CodecError::InvalidTag),
                };
                RedirKind::File {
                    mode,
                    target: self.read_word_id()?,
                }
            }
            1 => RedirKind::Dup {
                target: self.read_word_id()?,
                move_fd: self.read_bool()?,
            },
            2 => RedirKind::Close,
            3 => RedirKind::BothOut {
                append: self.read_bool()?,
                clobber: self.read_bool()?,
                target: self.read_word_id()?,
            },
            4 => {
                let strip_tabs = self.read_bool()?;
                let delimiter = self.read_small_bytes()?;
                let body = match self.read_u8()? {
                    0 => HereDocBody::Literal(self.read_small_bytes()?),
                    1 => HereDocBody::Expanded(self.read_word_id()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                RedirKind::HereDoc {
                    strip_tabs,
                    delimiter,
                    body,
                }
            }
            5 => RedirKind::HereString(self.read_word_id()?),
            _ => return Err(CodecError::InvalidTag),
        };
        Ok(Redir { fd, kind })
    }
}
