use std::fmt::Write as _;

use osh_core::{Interner, Symbol};

use crate::ids::{ArithId, RedirId, StmtId, WordId};
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignTarget, Assignment, CaseTerminator, FlowControl, HereDocBody,
    HirUnit, LoopStmt, RedirFd, RedirKind, Stmt,
};

mod expr;

/// Formats `unit` into a deterministic S-expression for snapshot tests and debugging.
///
/// Handles out-of-bounds or cyclic arena references safely without panicking so
/// malformed units can still be inspected.
#[must_use]
pub fn format_hir(unit: &HirUnit, interner: &Interner) -> String {
    let mut p = Printer {
        unit,
        interner,
        out: String::new(),
        active_stmts: vec![false; unit.stmts.len()],
        active_words: vec![false; unit.words.len()],
        active_ariths: vec![false; unit.ariths.len()],
        active_conds: vec![false; unit.conds.len()],
    };
    let _ = write!(p.out, "(hir {:?} ", unit.dialect);
    p.stmt(unit.root);
    p.out.push(')');
    p.out
}

pub(super) struct Printer<'a> {
    pub(super) unit: &'a HirUnit,
    pub(super) interner: &'a Interner,
    pub(super) out: String,
    pub(super) active_stmts: Vec<bool>,
    pub(super) active_words: Vec<bool>,
    pub(super) active_ariths: Vec<bool>,
    pub(super) active_conds: Vec<bool>,
}

impl Printer<'_> {
    pub(super) fn sym(&mut self, sym: Symbol) {
        if let Some(bytes) = self.interner.try_resolve(sym) {
            self.bytes(bytes);
        } else {
            let _ = write!(self.out, "sym#{}", sym.as_u32());
        }
    }

    pub(super) fn bytes(&mut self, bytes: &[u8]) {
        self.out.push('"');
        for &b in bytes {
            match b {
                b'\\' => self.out.push_str("\\\\"),
                b'"' => self.out.push_str("\\\""),
                b'\n' => self.out.push_str("\\n"),
                b'\r' => self.out.push_str("\\r"),
                b'\t' => self.out.push_str("\\t"),
                0x20..=0x7e => self.out.push(char::from(b)),
                _ => {
                    let _ = write!(self.out, "\\x{b:02x}");
                }
            }
        }
        self.out.push('"');
    }

    pub(super) fn word_group(&mut self, words: &[WordId]) {
        self.out.push('(');
        for (i, &w) in words.iter().enumerate() {
            if i > 0 {
                self.out.push(' ');
            }
            self.word(w);
        }
        self.out.push(')');
    }

    pub(super) fn opt_arith(&mut self, id: Option<ArithId>) {
        match id {
            Some(a) => self.arith(a),
            None => self.out.push('_'),
        }
    }

    pub(super) fn stmt(&mut self, id: StmtId) {
        let idx = id.index();
        let Some((stmt, _)) = self.unit.stmts.get(idx) else {
            let _ = write!(self.out, "<invalid-{id}>");
            return;
        };
        if self.active_stmts[idx] {
            let _ = write!(self.out, "<cycle-{id}>");
            return;
        }
        self.active_stmts[idx] = true;

        match stmt {
            Stmt::Empty => self.out.push_str("(empty)"),
            Stmt::Simple(cmd) => {
                self.out.push_str("(simple");
                if !cmd.assigns.is_empty() {
                    self.out.push_str(" (assigns");
                    for a in &cmd.assigns {
                        self.out.push(' ');
                        self.assign(a);
                    }
                    self.out.push(')');
                }
                if !cmd.args.is_empty() {
                    self.out.push_str(" (args");
                    for &w in &cmd.args {
                        self.out.push(' ');
                        self.word(w);
                    }
                    self.out.push(')');
                }
                self.redirs(&cmd.redirs);
                self.out.push(')');
            }
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                negated,
                timed,
            } => {
                self.out.push_str("(pipeline");
                if *negated {
                    self.out.push_str(" :negated");
                }
                if *timed {
                    self.out.push_str(" :timed");
                }
                if pipe_stderr.iter().any(|&v| v) {
                    let _ = write!(self.out, " :pipe_stderr {pipe_stderr:?}");
                }
                for &s in stages {
                    self.out.push(' ');
                    self.stmt(s);
                }
                self.out.push(')');
            }
            Stmt::List { first, op, second } => {
                let _ = write!(self.out, "(list {op:?} ");
                self.stmt(*first);
                self.out.push(' ');
                self.stmt(*second);
                self.out.push(')');
            }
            Stmt::Subshell { body, redirs } => {
                self.out.push_str("(subshell ");
                self.stmt(*body);
                self.redirs(redirs);
                self.out.push(')');
            }
            Stmt::Block {
                body,
                scope,
                redirs,
            } => {
                let _ = write!(self.out, "(block {scope:?} ");
                self.stmt(*body);
                self.redirs(redirs);
                self.out.push(')');
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                self.out.push_str("(if");
                for &(cond, body) in branches {
                    self.out.push_str(" (branch ");
                    self.stmt(cond);
                    self.out.push(' ');
                    self.stmt(body);
                    self.out.push(')');
                }
                if let Some(el) = else_body {
                    self.out.push_str(" (else ");
                    self.stmt(*el);
                    self.out.push(')');
                }
                self.redirs(redirs);
                self.out.push(')');
            }
            Stmt::Loop(lp) => self.loop_stmt(lp),
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => {
                self.out.push_str("(case ");
                self.word(*scrutinee);
                for arm in arms {
                    self.out.push_str(" (arm ");
                    self.word_group(&arm.patterns);
                    self.out.push(' ');
                    self.stmt(arm.body);
                    if arm.terminator != CaseTerminator::Break {
                        let _ = write!(self.out, " {:?}", arm.terminator);
                    }
                    self.out.push(')');
                }
                self.redirs(redirs);
                self.out.push(')');
            }
            Stmt::FuncDef { names, body, attrs } => {
                self.out.push_str("(funcdef ");
                self.word_group(names);
                self.out.push(' ');
                if let Some(d) = attrs.sticky_emulation {
                    let _ = write!(self.out, ":emulate {d:?} ");
                }
                self.stmt(*body);
                self.out.push(')');
            }
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => {
                self.out.push_str("(anonfunc ");
                self.stmt(*body);
                for &arg in args {
                    self.out.push(' ');
                    self.word(arg);
                }
                self.redirs(redirs);
                self.out.push(')');
            }
            Stmt::ArithCmd { expr, redirs } => {
                self.out.push_str("(arith-cmd ");
                self.arith(*expr);
                self.redirs(redirs);
                self.out.push(')');
            }
            Stmt::CondCmd { expr, redirs } => {
                self.out.push_str("(cond-cmd ");
                self.cond(*expr);
                self.redirs(redirs);
                self.out.push(')');
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                self.out.push_str("(try-always ");
                self.stmt(*try_body);
                self.out.push(' ');
                self.stmt(*always_body);
                self.out.push(')');
            }
            Stmt::Coproc { name, body } => {
                self.out.push_str("(coproc ");
                if let Some(sym) = name {
                    self.sym(*sym);
                    self.out.push(' ');
                }
                self.stmt(*body);
                self.out.push(')');
            }
            Stmt::Flow(flow) => {
                let (tag, arg) = match flow {
                    FlowControl::Return(w) => ("return", *w),
                    FlowControl::Break(w) => ("break", *w),
                    FlowControl::Continue(w) => ("continue", *w),
                    FlowControl::Exit(w) => ("exit", *w),
                };
                let _ = write!(self.out, "(flow {tag}");
                if let Some(w) = arg {
                    self.out.push(' ');
                    self.word(w);
                }
                self.out.push(')');
            }
        }

        self.active_stmts[idx] = false;
    }

    fn loop_stmt(&mut self, lp: &LoopStmt) {
        match lp {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                let tag = if matches!(lp, LoopStmt::While { .. }) {
                    "while"
                } else {
                    "until"
                };
                let _ = write!(self.out, "({tag} ");
                self.stmt(*cond);
                self.out.push(' ');
                self.stmt(*body);
                self.redirs(redirs);
                self.out.push(')');
            }
            LoopStmt::ForIn {
                var,
                items,
                body,
                redirs,
            }
            | LoopStmt::Select {
                var,
                items,
                body,
                redirs,
            } => {
                let tag = if matches!(lp, LoopStmt::ForIn { .. }) {
                    "for-in"
                } else {
                    "select"
                };
                let _ = write!(self.out, "({tag} ");
                self.sym(*var);
                self.out.push(' ');
                match items {
                    Some(words) => self.word_group(words),
                    None => self.out.push_str(":positional"),
                }
                self.out.push(' ');
                self.stmt(*body);
                self.redirs(redirs);
                self.out.push(')');
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                self.out.push_str("(c-for ");
                self.opt_arith(*init);
                self.out.push(' ');
                self.opt_arith(*cond);
                self.out.push(' ');
                self.opt_arith(*step);
                self.out.push(' ');
                self.stmt(*body);
                self.redirs(redirs);
                self.out.push(')');
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                self.out.push_str("(repeat ");
                self.word(*count);
                self.out.push(' ');
                self.stmt(*body);
                self.redirs(redirs);
                self.out.push(')');
            }
        }
    }

    fn assign(&mut self, assign: &Assignment) {
        let _ = write!(self.out, "(assign {:?} ", assign.scope);
        match &assign.target {
            AssignTarget::Var(sym) => self.sym(*sym),
            AssignTarget::Subscript { var, index } => {
                self.out.push_str("(sub ");
                self.sym(*var);
                self.out.push(' ');
                self.word(*index);
                self.out.push(')');
            }
        }
        self.out
            .push_str(if assign.append { " += " } else { " = " });
        match &assign.rhs {
            AssignRhs::Scalar(w) => self.word(*w),
            AssignRhs::Array(items) => {
                self.out.push_str("(array");
                for item in items {
                    self.out.push(' ');
                    match item {
                        ArrayInitItem::Value(w) => self.word(*w),
                        ArrayInitItem::Keyed { key, value, append } => {
                            if *append {
                                self.out.push_str("(kv+ ");
                            } else {
                                self.out.push_str("(kv ");
                            }
                            self.word(*key);
                            self.out.push(' ');
                            self.word(*value);
                            self.out.push(')');
                        }
                    }
                }
                self.out.push(')');
            }
        }
        self.out.push(')');
    }

    fn redirs(&mut self, redirs: &[RedirId]) {
        if redirs.is_empty() {
            return;
        }
        self.out.push_str(" (redirs");
        for &r in redirs {
            self.out.push(' ');
            self.redir(r);
        }
        self.out.push(')');
    }

    fn redir(&mut self, id: RedirId) {
        let Some((redir, _)) = self.unit.redirs.get(id.index()) else {
            let _ = write!(self.out, "<invalid-{id}>");
            return;
        };
        self.out.push_str("(redir ");
        match redir.fd {
            RedirFd::Default => self.out.push_str("default"),
            RedirFd::Explicit(fd) => {
                let _ = write!(self.out, "fd:{fd}");
            }
            RedirFd::VarAlloc(sym) => {
                self.out.push_str("var:");
                self.sym(sym);
            }
        }
        self.out.push(' ');
        match &redir.kind {
            RedirKind::File { mode, target } => {
                let _ = write!(self.out, "{mode:?} ");
                self.word(*target);
            }
            RedirKind::Dup { target, move_fd } => {
                let _ = write!(self.out, "dup(move={move_fd}) ");
                self.word(*target);
            }
            RedirKind::Close => self.out.push_str("close"),
            RedirKind::BothOut {
                append,
                clobber,
                target,
            } => {
                let _ = write!(self.out, "both(append={append},clobber={clobber}) ");
                self.word(*target);
            }
            RedirKind::HereDoc {
                strip_tabs, body, ..
            } => {
                let _ = write!(self.out, "heredoc(strip={strip_tabs}) ");
                match body {
                    HereDocBody::Literal(b) => self.bytes(b.as_bytes()),
                    HereDocBody::Expanded(w) => self.word(*w),
                }
            }
            RedirKind::HereString(w) => {
                self.out.push_str("herestring ");
                self.word(*w);
            }
        }
        self.out.push(')');
    }
}
