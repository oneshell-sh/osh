//! Recursive HIR walker for [`super::inspect_source`].

use std::collections::BTreeSet;

use osh_core::{Fd, Interner};
use osh_hir::{
    ArithExpr, AssignRhs, AssignTarget, Assignment, BraceExpr, CondExpr, DeclOperand, GlobPart,
    HereDocBody, HirUnit, ListOp, LoopStmt, OpenMode, ParamExpand, ParamOp, RedirFd, RedirId,
    RedirKind, Stmt, StmtId, Subscript, WordId, WordPart,
};
use osh_state::ExecPolicy;

use super::{InspectCommand, InspectFeatures, InspectRedir, is_write_redir_op};

#[derive(Default)]
pub(super) struct Inspector {
    pub(super) commands: Vec<InspectCommand>,
    pub(super) redirs: Vec<InspectRedir>,
    pub(super) mapfile_writes: Vec<Option<String>>,
    pub(super) features: InspectFeatures,
    pub(super) defined_funcs: BTreeSet<String>,
}

impl Inspector {
    pub(super) fn walk_stmt(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        id: StmtId,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        let Some((stmt, _)) = unit.stmt(id) else {
            return;
        };
        match stmt {
            Stmt::Empty => {}
            Stmt::Simple(cmd) => {
                let mut assigns = Vec::with_capacity(cmd.assigns.len());
                for a in &cmd.assigns {
                    assigns.push(assign_var_name(interner, a));
                }
                let mut argv = Vec::with_capacity(cmd.args.len());
                for &wid in &cmd.args {
                    argv.push(static_word(unit, wid));
                }
                if !argv.is_empty() || !assigns.is_empty() {
                    if argv.first().and_then(Option::as_deref) == Some("unset") {
                        for (&wid, static_arg) in cmd.args.iter().skip(1).zip(argv.iter().skip(1)) {
                            if let Some(arg) = static_arg.as_deref() {
                                if let Some(rest) = arg.strip_prefix("mapfile[") {
                                    let target = rest.strip_suffix(']').unwrap_or(rest);
                                    self.features.has_write_redir = true;
                                    self.mapfile_writes.push(Some(target.to_owned()));
                                }
                            } else if word_starts_with_literal(unit, wid, b"mapfile[") {
                                self.features.has_write_redir = true;
                                self.mapfile_writes.push(None);
                            }
                        }
                    }
                    self.record_command(argv, assigns, in_subshell, in_cmd_subst);
                }
                for a in &cmd.assigns {
                    self.walk_assignment_words(unit, interner, a, in_subshell, in_cmd_subst);
                }
                for &wid in &cmd.args {
                    self.walk_word(unit, interner, wid, in_subshell, in_cmd_subst);
                }
                self.walk_redirs(unit, interner, &cmd.redirs, in_subshell, in_cmd_subst);
            }
            Stmt::DeclCmd(decl) => {
                let mut assigns = Vec::with_capacity(decl.assigns.len());
                for a in &decl.assigns {
                    assigns.push(assign_var_name(interner, a));
                }
                let mut argv = Vec::with_capacity(decl.header.len() + decl.operands.len());
                for &wid in &decl.header {
                    argv.push(static_word(unit, wid));
                }
                for op in &decl.operands {
                    match op {
                        DeclOperand::Word(wid) => argv.push(static_word(unit, *wid)),
                        DeclOperand::Array(a) => assigns.push(assign_var_name(interner, a)),
                    }
                }
                if !argv.is_empty() || !assigns.is_empty() {
                    self.record_command(argv, assigns, in_subshell, in_cmd_subst);
                }
                for a in &decl.assigns {
                    self.walk_assignment_words(unit, interner, a, in_subshell, in_cmd_subst);
                }
                for &wid in &decl.header {
                    self.walk_word(unit, interner, wid, in_subshell, in_cmd_subst);
                }
                for op in &decl.operands {
                    match op {
                        DeclOperand::Word(wid) => {
                            self.walk_word(unit, interner, *wid, in_subshell, in_cmd_subst);
                        }
                        DeclOperand::Array(a) => {
                            self.walk_assignment_words(
                                unit,
                                interner,
                                a,
                                in_subshell,
                                in_cmd_subst,
                            );
                        }
                    }
                }
                self.walk_redirs(unit, interner, &decl.redirs, in_subshell, in_cmd_subst);
            }
            Stmt::Pipeline { stages, .. } => {
                if stages.len() >= 2 {
                    self.features.has_pipeline = true;
                }
                for &stage in stages {
                    self.walk_stmt(unit, interner, stage, in_subshell, in_cmd_subst);
                }
            }
            Stmt::List { first, op, second } => {
                if matches!(op, ListOp::Async | ListOp::Disown) {
                    self.features.has_background = true;
                }
                self.walk_stmt(unit, interner, *first, in_subshell, in_cmd_subst);
                self.walk_stmt(unit, interner, *second, in_subshell, in_cmd_subst);
            }
            Stmt::Subshell { body, redirs } => {
                self.features.has_subshell = true;
                self.walk_stmt(unit, interner, *body, true, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            Stmt::Block { body, redirs, .. } => {
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                for &(cond, body) in branches {
                    self.walk_stmt(unit, interner, cond, in_subshell, in_cmd_subst);
                    self.walk_stmt(unit, interner, body, in_subshell, in_cmd_subst);
                }
                if let Some(body) = else_body {
                    self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
                }
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            Stmt::Loop(lp) => self.walk_loop(unit, interner, lp, in_subshell, in_cmd_subst),
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => {
                self.walk_word(unit, interner, *scrutinee, in_subshell, in_cmd_subst);
                for arm in arms {
                    for &pat in &arm.patterns {
                        self.walk_word(unit, interner, pat, in_subshell, in_cmd_subst);
                    }
                    self.walk_stmt(unit, interner, arm.body, in_subshell, in_cmd_subst);
                }
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            Stmt::FuncDef { names, body, .. } => {
                for &wid in names {
                    if let Some(name) = static_word(unit, wid) {
                        self.defined_funcs.insert(name);
                    }
                    self.walk_word(unit, interner, wid, in_subshell, in_cmd_subst);
                }
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
            }
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => {
                for &wid in args {
                    self.walk_word(unit, interner, wid, in_subshell, in_cmd_subst);
                }
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            Stmt::ArithCmd { expr, redirs } => {
                self.walk_arith(unit, interner, *expr, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            Stmt::CondCmd { expr, redirs } => {
                self.walk_cond(unit, interner, *expr, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                self.walk_stmt(unit, interner, *try_body, in_subshell, in_cmd_subst);
                self.walk_stmt(unit, interner, *always_body, in_subshell, in_cmd_subst);
            }
            Stmt::Coproc { body, .. } => {
                self.features.has_background = true;
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
            }
            Stmt::Flow(flow) => {
                let word = match flow {
                    osh_hir::FlowControl::Return(w)
                    | osh_hir::FlowControl::Break(w)
                    | osh_hir::FlowControl::Continue(w)
                    | osh_hir::FlowControl::Exit(w) => *w,
                };
                if let Some(wid) = word {
                    self.walk_word(unit, interner, wid, in_subshell, in_cmd_subst);
                }
            }
        }
    }

    fn walk_loop(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        lp: &LoopStmt,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        match lp {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                self.walk_stmt(unit, interner, *cond, in_subshell, in_cmd_subst);
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            LoopStmt::ForIn {
                items,
                body,
                redirs,
                ..
            }
            | LoopStmt::Select {
                items,
                body,
                redirs,
                ..
            } => {
                if let Some(words) = items {
                    for &wid in words {
                        self.walk_word(unit, interner, wid, in_subshell, in_cmd_subst);
                    }
                }
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                for opt in [init, cond, step].into_iter().flatten() {
                    self.walk_arith(unit, interner, *opt, in_subshell, in_cmd_subst);
                }
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                self.walk_word(unit, interner, *count, in_subshell, in_cmd_subst);
                self.walk_stmt(unit, interner, *body, in_subshell, in_cmd_subst);
                self.walk_redirs(unit, interner, redirs, in_subshell, in_cmd_subst);
            }
        }
    }

    fn record_command(
        &mut self,
        argv: Vec<Option<String>>,
        assigns: Vec<String>,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        let (head, dynamic_head, dynamic_args) = match argv.split_first() {
            None => (None, false, false),
            Some((first, rest)) => (
                first.clone(),
                first.is_none(),
                rest.iter().any(Option::is_none),
            ),
        };
        if dynamic_head {
            self.features.has_dynamic_command = true;
        }
        if let Some(ref h) = head {
            if matches!(h.as_str(), "eval" | "source" | ".") {
                self.features.has_eval_or_source = true;
            }
            if matches!(h.as_str(), "ztcp" | "zsocket" | "zftp") {
                self.features.has_network_access = true;
            }
            if h == "zmodload"
                && argv[1..]
                    .iter()
                    .flatten()
                    .any(|arg| arg == "zsh/zftp" || arg.starts_with("zsh/net/"))
            {
                self.features.has_network_access = true;
            }
        }
        self.commands.push(InspectCommand {
            head,
            argv,
            assigns,
            dynamic_head,
            dynamic_args,
            in_subshell,
            in_cmd_subst,
        });
    }

    fn walk_assignment_words(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        a: &Assignment,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        if let AssignTarget::Subscript { var, index } = a.target {
            if interner.try_resolve(var) == Some(b"mapfile") {
                self.features.has_write_redir = true;
                self.mapfile_writes.push(static_word(unit, index));
            }
            self.walk_word(unit, interner, index, in_subshell, in_cmd_subst);
        }
        match &a.rhs {
            AssignRhs::Scalar(wid) => {
                self.walk_word(unit, interner, *wid, in_subshell, in_cmd_subst);
            }
            AssignRhs::Array(items) => {
                for item in items {
                    match item {
                        osh_hir::ArrayInitItem::Value(w) => {
                            self.walk_word(unit, interner, *w, in_subshell, in_cmd_subst);
                        }
                        osh_hir::ArrayInitItem::Keyed { key, value, .. } => {
                            self.walk_word(unit, interner, *key, in_subshell, in_cmd_subst);
                            self.walk_word(unit, interner, *value, in_subshell, in_cmd_subst);
                        }
                    }
                }
            }
        }
    }

    fn walk_redirs(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        redirs: &[RedirId],
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        for &rid in redirs {
            let Some((redir, _)) = unit.redir(rid) else {
                continue;
            };
            let fd = match redir.fd {
                RedirFd::Default | RedirFd::VarAlloc(_) => None,
                RedirFd::Explicit(f) => Some(f.as_raw()),
            };
            let (op, target, dynamic) = match &redir.kind {
                RedirKind::File { mode, target } => {
                    self.walk_word(unit, interner, *target, in_subshell, in_cmd_subst);
                    let op = match mode {
                        OpenMode::Read => "read",
                        OpenMode::Write => "write",
                        OpenMode::WriteClobber => "clobber",
                        OpenMode::Append | OpenMode::AppendClobber => "append",
                        OpenMode::ReadWrite => "read_write",
                    };
                    let t = static_word(unit, *target);
                    let dyn_flag = t.is_none();
                    (op, t, dyn_flag)
                }
                RedirKind::Dup { target, .. } => {
                    self.walk_word(unit, interner, *target, in_subshell, in_cmd_subst);
                    let t = static_word(unit, *target);
                    let op = if t.as_deref() == Some("-") {
                        "close"
                    } else if matches!(redir.fd, RedirFd::Explicit(Fd::STDIN)) {
                        "dup_in"
                    } else {
                        "dup_out"
                    };
                    let dyn_flag = t.is_none();
                    (op, t, dyn_flag)
                }
                RedirKind::Close => ("close", None, false),
                RedirKind::BothOut { append, target, .. } => {
                    self.walk_word(unit, interner, *target, in_subshell, in_cmd_subst);
                    let t = static_word(unit, *target);
                    let dyn_flag = t.is_none();
                    (
                        if *append { "append_both" } else { "write_both" },
                        t,
                        dyn_flag,
                    )
                }
                RedirKind::HereDoc { body, .. } => match body {
                    HereDocBody::Literal(_) => ("heredoc", None, false),
                    HereDocBody::Expanded(wid) => {
                        self.walk_word(unit, interner, *wid, in_subshell, in_cmd_subst);
                        ("heredoc", None, true)
                    }
                },
                RedirKind::HereString(wid) => {
                    self.walk_word(unit, interner, *wid, in_subshell, in_cmd_subst);
                    let t = static_word(unit, *wid);
                    let dyn_flag = t.is_none();
                    ("herestring", t, dyn_flag)
                }
            };
            if is_write_redir_op(op) {
                self.features.has_write_redir = true;
            }
            if target
                .as_deref()
                .is_some_and(|t| ExecPolicy::is_network_path(t.as_bytes()))
            {
                self.features.has_network_access = true;
            }
            self.redirs.push(InspectRedir {
                fd,
                op,
                target,
                dynamic,
            });
        }
    }

    fn walk_word(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        wid: WordId,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        let Some((word, _)) = unit.word(wid) else {
            return;
        };
        for part in &word.parts {
            self.walk_word_part(unit, interner, part, in_subshell, in_cmd_subst);
        }
    }

    fn walk_word_part(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        part: &WordPart,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        match part {
            WordPart::DoubleQuoted(parts) => {
                for p in parts {
                    self.walk_word_part(unit, interner, p, in_subshell, in_cmd_subst);
                }
            }
            WordPart::CmdSubst { body, .. } => {
                self.features.has_cmd_subst = true;
                self.walk_stmt(unit, interner, *body, in_subshell, true);
            }
            WordPart::ProcSubst { body, .. } => {
                self.features.has_proc_subst = true;
                self.walk_stmt(unit, interner, *body, true, in_cmd_subst);
            }
            WordPart::Arith(aid) => {
                self.walk_arith(unit, interner, *aid, in_subshell, in_cmd_subst);
            }
            WordPart::Param(param) => {
                self.walk_param(unit, interner, param, in_subshell, in_cmd_subst);
            }
            WordPart::Brace(brace) => match brace.as_ref() {
                BraceExpr::Alternation(words) => {
                    for &w in words {
                        self.walk_word(unit, interner, w, in_subshell, in_cmd_subst);
                    }
                }
                BraceExpr::Ccl(w) => self.walk_word(unit, interner, *w, in_subshell, in_cmd_subst),
                BraceExpr::IntSeq { .. } | BraceExpr::CharSeq { .. } => {}
            },
            WordPart::Glob(GlobPart::ExtGlob { patterns, .. }) => {
                for &w in patterns {
                    self.walk_word(unit, interner, w, in_subshell, in_cmd_subst);
                }
            }
            WordPart::Literal { .. }
            | WordPart::Tilde(_)
            | WordPart::UnicodeEscape(_)
            | WordPart::Glob(_) => {}
        }
    }

    fn walk_param(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        param: &ParamExpand,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        if let Some(sub) = &param.subscript {
            match sub {
                Subscript::Index(a) => {
                    self.walk_arith(unit, interner, *a, in_subshell, in_cmd_subst);
                }
                Subscript::IndexOrKey { arith, key } => {
                    self.walk_arith(unit, interner, *arith, in_subshell, in_cmd_subst);
                    self.walk_word(unit, interner, *key, in_subshell, in_cmd_subst);
                }
                Subscript::Slice {
                    start,
                    end,
                    raw_key,
                } => {
                    self.walk_arith(unit, interner, *start, in_subshell, in_cmd_subst);
                    if let Some(e) = end {
                        self.walk_arith(unit, interner, *e, in_subshell, in_cmd_subst);
                    }
                    if let Some(k) = raw_key {
                        self.walk_word(unit, interner, *k, in_subshell, in_cmd_subst);
                    }
                }
                Subscript::Key(k) => self.walk_word(unit, interner, *k, in_subshell, in_cmd_subst),
                Subscript::At | Subscript::Star => {}
            }
        }
        match &param.op {
            ParamOp::Default { word, .. }
            | ParamOp::AssignDefault { word, .. }
            | ParamOp::AssignAlways { word }
            | ParamOp::Alternate { word, .. }
            | ParamOp::Trim { pattern: word, .. }
            | ParamOp::Filter { pattern: word }
            | ParamOp::Combine { word, .. }
            | ParamOp::SliceText(word) => {
                self.walk_word(unit, interner, *word, in_subshell, in_cmd_subst);
            }
            ParamOp::ErrorIfUnset {
                msg: Some(word), ..
            }
            | ParamOp::CaseMod {
                pattern: Some(word),
                ..
            } => self.walk_word(unit, interner, *word, in_subshell, in_cmd_subst),
            ParamOp::Replace {
                pattern,
                replacement,
                ..
            } => {
                self.walk_word(unit, interner, *pattern, in_subshell, in_cmd_subst);
                self.walk_word(unit, interner, *replacement, in_subshell, in_cmd_subst);
            }
            ParamOp::Slice { offset, length } => {
                self.walk_arith(unit, interner, *offset, in_subshell, in_cmd_subst);
                if let Some(l) = length {
                    self.walk_arith(unit, interner, *l, in_subshell, in_cmd_subst);
                }
            }
            _ => {}
        }
        match &param.target {
            osh_hir::ParamTarget::Nested(inner) | osh_hir::ParamTarget::Indirect(inner) => {
                self.walk_param(unit, interner, inner, in_subshell, in_cmd_subst);
            }
            _ => {}
        }
    }

    fn walk_arith(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        aid: osh_hir::ArithId,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        let Some((expr, _)) = unit.arith(aid) else {
            return;
        };
        match expr {
            ArithExpr::Dynamic(w) | ArithExpr::Word(w) => {
                self.walk_word(unit, interner, *w, in_subshell, in_cmd_subst);
            }
            ArithExpr::Unary { expr, .. } | ArithExpr::Format { expr, .. } => {
                self.walk_arith(unit, interner, *expr, in_subshell, in_cmd_subst);
            }
            ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
                self.walk_arith(unit, interner, *lhs, in_subshell, in_cmd_subst);
                self.walk_arith(unit, interner, *rhs, in_subshell, in_cmd_subst);
            }
            ArithExpr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                self.walk_arith(unit, interner, *cond, in_subshell, in_cmd_subst);
                self.walk_arith(unit, interner, *then_expr, in_subshell, in_cmd_subst);
                self.walk_arith(unit, interner, *else_expr, in_subshell, in_cmd_subst);
            }
            ArithExpr::Assign { index, value, .. } => {
                if let Some(i) = index {
                    self.walk_arith(unit, interner, *i, in_subshell, in_cmd_subst);
                }
                self.walk_arith(unit, interner, *value, in_subshell, in_cmd_subst);
            }
            ArithExpr::Subscript { index, .. } => {
                self.walk_arith(unit, interner, *index, in_subshell, in_cmd_subst);
            }
            ArithExpr::PreInc { index: Some(i), .. }
            | ArithExpr::PreDec { index: Some(i), .. }
            | ArithExpr::PostInc { index: Some(i), .. }
            | ArithExpr::PostDec { index: Some(i), .. } => {
                self.walk_arith(unit, interner, *i, in_subshell, in_cmd_subst);
            }
            ArithExpr::Call { args, .. } => {
                for &a in args {
                    self.walk_arith(unit, interner, a, in_subshell, in_cmd_subst);
                }
            }
            _ => {}
        }
    }

    fn walk_cond(
        &mut self,
        unit: &HirUnit,
        interner: &Interner,
        cid: osh_hir::CondId,
        in_subshell: bool,
        in_cmd_subst: bool,
    ) {
        let Some((expr, _)) = unit.cond(cid) else {
            return;
        };
        match expr {
            CondExpr::Not(inner) => {
                self.walk_cond(unit, interner, *inner, in_subshell, in_cmd_subst);
            }
            CondExpr::And(lhs, rhs) | CondExpr::Or(lhs, rhs) => {
                self.walk_cond(unit, interner, *lhs, in_subshell, in_cmd_subst);
                self.walk_cond(unit, interner, *rhs, in_subshell, in_cmd_subst);
            }
            CondExpr::WordNonEmpty(w) | CondExpr::Unary { arg: w, .. } => {
                self.walk_word(unit, interner, *w, in_subshell, in_cmd_subst);
            }
            CondExpr::Binary { lhs, rhs, .. } => {
                self.walk_word(unit, interner, *lhs, in_subshell, in_cmd_subst);
                self.walk_word(unit, interner, *rhs, in_subshell, in_cmd_subst);
            }
        }
    }
}

fn assign_var_name(interner: &Interner, a: &Assignment) -> String {
    let sym = match a.target {
        AssignTarget::Var(s) | AssignTarget::Subscript { var: s, .. } => s,
    };
    interner
        .try_resolve(sym)
        .map_or_else(String::new, |b| String::from_utf8_lossy(b).into_owned())
}

fn collect_leading_literal(parts: &[WordPart], out: &mut Vec<u8>, target_len: usize) -> bool {
    for part in parts {
        match part {
            WordPart::Literal { bytes, .. } => {
                out.extend_from_slice(bytes.as_bytes());
                if out.len() >= target_len {
                    return true;
                }
            }
            WordPart::DoubleQuoted(inner) => {
                if !collect_leading_literal(inner, out, target_len) {
                    return false;
                }
                if out.len() >= target_len {
                    return true;
                }
            }
            _ => return false,
        }
    }
    true
}

fn word_starts_with_literal(unit: &HirUnit, wid: WordId, prefix: &[u8]) -> bool {
    let Some((word, _)) = unit.word(wid) else {
        return false;
    };
    let mut collected = Vec::with_capacity(prefix.len());
    let _ = collect_leading_literal(&word.parts, &mut collected, prefix.len());
    collected.starts_with(prefix)
}

fn static_word(unit: &HirUnit, wid: WordId) -> Option<String> {
    let (word, _) = unit.word(wid)?;
    let mut out = String::new();
    for part in &word.parts {
        match part {
            WordPart::Literal { bytes, quoted } => {
                let raw = bytes.as_bytes();
                if !quoted && raw.iter().any(|&b| matches!(b, b'*' | b'?' | b'[')) {
                    return None;
                }
                out.push_str(&String::from_utf8_lossy(raw));
            }
            WordPart::DoubleQuoted(parts) => {
                for inner in parts {
                    let WordPart::Literal { bytes, .. } = inner else {
                        return None;
                    };
                    out.push_str(&String::from_utf8_lossy(bytes.as_bytes()));
                }
            }
            _ => return None,
        }
    }
    Some(out)
}
