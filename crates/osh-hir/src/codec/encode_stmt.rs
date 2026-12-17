//! Binary encoder for statements, loops, assignments, and redirections.

use crate::codec::encode::Encoder;
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, BlockScopeKind, CaseArm,
    CaseTerminator, FlowControl, FuncDefAttrs, HereDocBody, ListOp, LoopStmt, OpenMode, Redir,
    RedirFd, RedirKind, SimpleCmd, Stmt,
};

impl Encoder {
    pub(super) fn write_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Empty => self.write_u8(0),
            Stmt::Simple(cmd) => {
                self.write_u8(1);
                let SimpleCmd {
                    assigns,
                    args,
                    redirs,
                } = cmd;
                self.write_var_usize(assigns.len());
                for a in assigns {
                    self.write_assignment(a);
                }
                self.write_words(args);
                self.write_redirs(redirs);
            }
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                negated,
                timed,
            } => {
                self.write_u8(2);
                self.write_var_usize(stages.len());
                for &s in stages {
                    self.write_stmt_id(s);
                }
                self.write_var_usize(pipe_stderr.len());
                for &b in pipe_stderr {
                    self.write_bool(b);
                }
                self.write_bool(*negated);
                self.write_bool(*timed);
            }
            Stmt::List { first, op, second } => {
                self.write_u8(3);
                self.write_stmt_id(*first);
                self.write_u8(match op {
                    ListOp::Seq => 0,
                    ListOp::And => 1,
                    ListOp::Or => 2,
                    ListOp::Async => 3,
                    ListOp::Disown => 4,
                });
                self.write_stmt_id(*second);
            }
            Stmt::Subshell { body, redirs } => {
                self.write_u8(4);
                self.write_stmt_id(*body);
                self.write_redirs(redirs);
            }
            Stmt::Block {
                body,
                scope,
                redirs,
            } => {
                self.write_u8(5);
                self.write_stmt_id(*body);
                self.write_u8(match scope {
                    BlockScopeKind::Shared => 0,
                    BlockScopeKind::Lexical => 1,
                });
                self.write_redirs(redirs);
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                self.write_u8(6);
                self.write_var_usize(branches.len());
                for &(cond, body) in branches {
                    self.write_stmt_id(cond);
                    self.write_stmt_id(body);
                }
                self.write_opt_stmt_id(*else_body);
                self.write_redirs(redirs);
            }
            Stmt::Loop(lp) => {
                self.write_u8(7);
                self.write_loop_stmt(lp);
            }
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => {
                self.write_u8(8);
                self.write_word_id(*scrutinee);
                self.write_var_usize(arms.len());
                for CaseArm {
                    patterns,
                    body,
                    terminator,
                } in arms
                {
                    self.write_words(patterns);
                    self.write_stmt_id(*body);
                    self.write_u8(match terminator {
                        CaseTerminator::Break => 0,
                        CaseTerminator::Fallthrough => 1,
                        CaseTerminator::ContinueTest => 2,
                    });
                }
                self.write_redirs(redirs);
            }
            Stmt::FuncDef { names, body, attrs } => {
                self.write_u8(9);
                self.write_words(names);
                self.write_stmt_id(*body);
                let FuncDefAttrs {
                    sticky_emulation,
                    has_trailing_redirs,
                    traced,
                    source_text,
                } = attrs;
                match sticky_emulation {
                    None => self.write_u8(0),
                    Some(d) => {
                        self.write_u8(1);
                        self.write_dialect(*d);
                    }
                }
                self.write_bool(*has_trailing_redirs);
                self.write_bool(*traced);
                match source_text {
                    None => self.write_u8(0),
                    Some(text) => {
                        self.write_u8(1);
                        self.write_small_bytes(text);
                    }
                }
            }
            Stmt::AnonFunc {
                body,
                args,
                redirs,
                traced,
            } => {
                self.write_u8(10);
                self.write_stmt_id(*body);
                self.write_words(args);
                self.write_redirs(redirs);
                self.write_bool(*traced);
            }
            Stmt::ArithCmd { expr, redirs } => {
                self.write_u8(11);
                self.write_arith_id(*expr);
                self.write_redirs(redirs);
            }
            Stmt::CondCmd { expr, redirs } => {
                self.write_u8(12);
                self.write_cond_id(*expr);
                self.write_redirs(redirs);
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                self.write_u8(13);
                self.write_stmt_id(*try_body);
                self.write_stmt_id(*always_body);
            }
            Stmt::Coproc { name, body } => {
                self.write_u8(14);
                match name {
                    None => self.write_u8(0),
                    Some(sym) => {
                        self.write_u8(1);
                        self.write_sym(*sym);
                    }
                }
                self.write_stmt_id(*body);
            }
            Stmt::Flow(flow) => {
                self.write_u8(15);
                match flow {
                    FlowControl::Return(w) => {
                        self.write_u8(0);
                        self.write_opt_word_id(*w);
                    }
                    FlowControl::Break(w) => {
                        self.write_u8(1);
                        self.write_opt_word_id(*w);
                    }
                    FlowControl::Continue(w) => {
                        self.write_u8(2);
                        self.write_opt_word_id(*w);
                    }
                    FlowControl::Exit(w) => {
                        self.write_u8(3);
                        self.write_opt_word_id(*w);
                    }
                }
            }
        }
    }

    fn write_loop_stmt(&mut self, lp: &LoopStmt) {
        match lp {
            LoopStmt::While { cond, body, redirs } => {
                self.write_u8(0);
                self.write_stmt_id(*cond);
                self.write_stmt_id(*body);
                self.write_redirs(redirs);
            }
            LoopStmt::Until { cond, body, redirs } => {
                self.write_u8(1);
                self.write_stmt_id(*cond);
                self.write_stmt_id(*body);
                self.write_redirs(redirs);
            }
            LoopStmt::ForIn {
                var,
                items,
                body,
                redirs,
            } => {
                self.write_u8(2);
                self.write_sym(*var);
                match items {
                    None => self.write_u8(0),
                    Some(ws) => {
                        self.write_u8(1);
                        self.write_words(ws);
                    }
                }
                self.write_stmt_id(*body);
                self.write_redirs(redirs);
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                self.write_u8(3);
                self.write_opt_arith_id(*init);
                self.write_opt_arith_id(*cond);
                self.write_opt_arith_id(*step);
                self.write_stmt_id(*body);
                self.write_redirs(redirs);
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                self.write_u8(4);
                self.write_word_id(*count);
                self.write_stmt_id(*body);
                self.write_redirs(redirs);
            }
            LoopStmt::Select {
                var,
                items,
                body,
                redirs,
            } => {
                self.write_u8(5);
                self.write_sym(*var);
                match items {
                    None => self.write_u8(0),
                    Some(ws) => {
                        self.write_u8(1);
                        self.write_words(ws);
                    }
                }
                self.write_stmt_id(*body);
                self.write_redirs(redirs);
            }
        }
    }

    fn write_assignment(&mut self, a: &Assignment) {
        let Assignment {
            scope,
            target,
            append,
            rhs,
        } = a;
        self.write_u8(match scope {
            AssignScope::Default => 0,
            AssignScope::EnvPrefix => 1,
            AssignScope::Local => 2,
            AssignScope::Global => 3,
            AssignScope::Export => 4,
            AssignScope::Readonly => 5,
            AssignScope::Integer => 6,
            AssignScope::Float => 7,
            AssignScope::Array => 8,
            AssignScope::Assoc => 9,
        });
        match target {
            AssignTarget::Var(sym) => {
                self.write_u8(0);
                self.write_sym(*sym);
            }
            AssignTarget::Subscript { var, index } => {
                self.write_u8(1);
                self.write_sym(*var);
                self.write_word_id(*index);
            }
        }
        self.write_bool(*append);
        match rhs {
            AssignRhs::Scalar(w) => {
                self.write_u8(0);
                self.write_word_id(*w);
            }
            AssignRhs::Array(items) => {
                self.write_u8(1);
                self.write_var_usize(items.len());
                for item in items {
                    match item {
                        ArrayInitItem::Value(w) => {
                            self.write_u8(0);
                            self.write_word_id(*w);
                        }
                        ArrayInitItem::Keyed { key, value, append } => {
                            self.write_u8(1);
                            self.write_word_id(*key);
                            self.write_word_id(*value);
                            self.write_bool(*append);
                        }
                    }
                }
            }
        }
    }

    pub(super) fn write_redir(&mut self, redir: &Redir) {
        let Redir { fd, kind } = redir;
        match fd {
            RedirFd::Default => self.write_u8(0),
            RedirFd::Explicit(f) => {
                self.write_u8(1);
                self.write_var_u32(f.as_u32());
            }
            RedirFd::VarAlloc(sym) => {
                self.write_u8(2);
                self.write_sym(*sym);
            }
        }
        match kind {
            RedirKind::File { mode, target } => {
                self.write_u8(0);
                self.write_u8(match mode {
                    OpenMode::Read => 0,
                    OpenMode::Write => 1,
                    OpenMode::WriteClobber => 2,
                    OpenMode::Append => 3,
                    OpenMode::AppendClobber => 4,
                    OpenMode::ReadWrite => 5,
                });
                self.write_word_id(*target);
            }
            RedirKind::Dup { target, move_fd } => {
                self.write_u8(1);
                self.write_word_id(*target);
                self.write_bool(*move_fd);
            }
            RedirKind::Close => self.write_u8(2),
            RedirKind::BothOut {
                append,
                clobber,
                target,
            } => {
                self.write_u8(3);
                self.write_bool(*append);
                self.write_bool(*clobber);
                self.write_word_id(*target);
            }
            RedirKind::HereDoc {
                strip_tabs,
                delimiter,
                body,
            } => {
                self.write_u8(4);
                self.write_bool(*strip_tabs);
                self.write_small_bytes(delimiter);
                match body {
                    HereDocBody::Literal(b) => {
                        self.write_u8(0);
                        self.write_small_bytes(b);
                    }
                    HereDocBody::Expanded(w) => {
                        self.write_u8(1);
                        self.write_word_id(*w);
                    }
                }
            }
            RedirKind::HereString(w) => {
                self.write_u8(5);
                self.write_word_id(*w);
            }
        }
    }
}
