use std::fmt::Write as _;

use osh_core::{Interner, Symbol};

use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignTarget, Assignment, CaseTerminator, FlowControl, HereDocBody,
    HirUnit, LoopStmt, RedirFd, RedirKind, Stmt,
};
use crate::word::{
    ArithExpr, BraceExpr, CondExpr, FishIndex, GlobPart, ParamExpand, ParamOp, ParamTarget,
    Subscript, TildePrefix, WordPart, ZshModifier,
};

macro_rules! w {
    ($p:expr, $($arg:tt)+) => {{ let _ = write!($p.out, $($arg)+); }};
}

macro_rules! sx {
    ($p:expr, ($($hdr:tt)+) $(, $e:expr)* $(,)?) => {{
        $p.out.push('(');
        w!($p, $($hdr)+);
        $($p.out.push(' '); $e;)*
        $p.out.push(')');
    }};
}

macro_rules! enter_arena {
    ($self:expr, $arena:ident, $active:ident, $id:expr) => {{
        let idx = $id.index();
        let Some((node, _)) = $self.unit.$arena.get(idx) else {
            w!($self, "<invalid-{}>", $id);
            return;
        };
        if $self.$active[idx] {
            w!($self, "<cycle-{}>", $id);
            return;
        }
        $self.$active[idx] = true;
        (idx, node)
    }};
}

/// Formats `unit` into a deterministic S-expression for snapshot tests and debugging.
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
    sx!(p, ("hir {:?}", unit.dialect), p.stmt(unit.root));
    p.out
}

struct Printer<'a> {
    unit: &'a HirUnit,
    interner: &'a Interner,
    out: String,
    active_stmts: Vec<bool>,
    active_words: Vec<bool>,
    active_ariths: Vec<bool>,
    active_conds: Vec<bool>,
}

impl Printer<'_> {
    fn sym(&mut self, sym: Symbol) {
        match self.interner.try_resolve(sym) {
            Some(bytes) => self.bytes(bytes),
            None => w!(self, "sym#{}", sym.as_u32()),
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.out.push('"');
        for &b in bytes {
            match b {
                b'\\' => self.out.push_str("\\\\"),
                b'"' => self.out.push_str("\\\""),
                b'\n' => self.out.push_str("\\n"),
                b'\r' => self.out.push_str("\\r"),
                b'\t' => self.out.push_str("\\t"),
                0x20..=0x7e => self.out.push(char::from(b)),
                _ => w!(self, "\\x{b:02x}"),
            }
        }
        self.out.push('"');
    }

    fn list<T>(&mut self, items: &[T], mut f: impl FnMut(&mut Self, &T)) {
        for item in items {
            self.out.push(' ');
            f(self, item);
        }
    }

    fn sep_list<T>(&mut self, items: &[T], mut f: impl FnMut(&mut Self, &T)) {
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.out.push(' ');
            }
            f(self, item);
        }
    }

    fn word_group(&mut self, words: &[WordId]) {
        self.out.push('(');
        self.sep_list(words, |p, &w| p.word(w));
        self.out.push(')');
    }

    fn opt_arith(&mut self, id: Option<ArithId>) {
        match id {
            Some(a) => self.arith(a),
            None => self.out.push('_'),
        }
    }

    fn form(&mut self, head: &str, f: impl FnOnce(&mut Self)) {
        self.out.push('(');
        self.out.push_str(head);
        f(self);
        self.out.push(')');
    }

    fn redir_form(&mut self, head: &str, redirs: &[RedirId], f: impl FnOnce(&mut Self)) {
        self.form(head, |p| {
            f(p);
            p.redirs(redirs);
        });
    }

    fn stmt(&mut self, id: StmtId) {
        let (idx, stmt) = enter_arena!(self, stmts, active_stmts, id);
        match stmt {
            Stmt::Empty => self.out.push_str("(empty)"),
            Stmt::Simple(cmd) => self.redir_form("simple", &cmd.redirs, |p| {
                if !cmd.assigns.is_empty() {
                    p.out.push(' ');
                    p.form("assigns", |p| p.list(&cmd.assigns, Self::assign));
                }
                if !cmd.args.is_empty() {
                    p.out.push(' ');
                    p.form("args", |p| p.list(&cmd.args, |p, &w| p.word(w)));
                }
            }),
            Stmt::DeclCmd(cmd) => self.redir_form("decl", &cmd.redirs, |p| {
                if !cmd.assigns.is_empty() {
                    p.out.push(' ');
                    p.form("assigns", |p| p.list(&cmd.assigns, Self::assign));
                }
                if !cmd.header.is_empty() {
                    p.out.push(' ');
                    p.form("header", |p| p.list(&cmd.header, |p, &w| p.word(w)));
                }
            }),
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                negated,
                timed,
            } => self.form("pipeline", |p| {
                if *negated {
                    p.out.push_str(" :negated");
                }
                if *timed {
                    p.out.push_str(" :timed");
                }
                if pipe_stderr.iter().any(|&v| v) {
                    w!(p, " :pipe_stderr {pipe_stderr:?}");
                }
                p.list(stages, |p, &s| p.stmt(s));
            }),
            Stmt::List { first, op, second } => {
                sx!(self, ("list {op:?}"), self.stmt(*first), self.stmt(*second));
            }
            Stmt::Subshell { body, redirs } => {
                self.redir_form("subshell ", redirs, |p| p.stmt(*body))
            }
            Stmt::Block {
                body,
                scope,
                redirs,
            } => self.redir_form("block ", redirs, |p| {
                w!(p, "{scope:?} ");
                p.stmt(*body);
            }),
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => self.redir_form("if", redirs, |p| {
                for &(cond, body) in branches {
                    p.out.push(' ');
                    sx!(p, ("branch"), p.stmt(cond), p.stmt(body));
                }
                if let Some(el) = else_body {
                    p.out.push(' ');
                    sx!(p, ("else"), p.stmt(*el));
                }
            }),
            Stmt::Loop(lp) => self.loop_stmt(lp),
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => self.redir_form("case ", redirs, |p| {
                p.word(*scrutinee);
                for arm in arms {
                    p.out.push(' ');
                    p.form("arm ", |p| {
                        p.word_group(&arm.patterns);
                        p.out.push(' ');
                        p.stmt(arm.body);
                        if arm.terminator != CaseTerminator::Break {
                            w!(p, " {:?}", arm.terminator);
                        }
                    });
                }
            }),
            Stmt::FuncDef { names, body, attrs } => self.form("funcdef ", |p| {
                p.word_group(names);
                p.out.push(' ');
                if let Some(d) = attrs.sticky_emulation {
                    w!(p, ":emulate {d:?} ");
                }
                p.stmt(*body);
            }),
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => self.redir_form("anonfunc ", redirs, |p| {
                p.stmt(*body);
                p.list(args, |p, &w| p.word(w));
            }),
            Stmt::ArithCmd { expr, redirs } => {
                self.redir_form("arith-cmd ", redirs, |p| p.arith(*expr))
            }
            Stmt::CondCmd { expr, redirs } => {
                self.redir_form("cond-cmd ", redirs, |p| p.cond(*expr))
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                sx!(
                    self,
                    ("try-always"),
                    self.stmt(*try_body),
                    self.stmt(*always_body)
                );
            }
            Stmt::Coproc { name, body } => self.form("coproc ", |p| {
                if let Some(sym) = name {
                    p.sym(*sym);
                    p.out.push(' ');
                }
                p.stmt(*body);
            }),
            Stmt::Flow(flow) => {
                let (tag, arg) = match flow {
                    FlowControl::Return(w) => ("return", *w),
                    FlowControl::Break(w) => ("break", *w),
                    FlowControl::Continue(w) => ("continue", *w),
                    FlowControl::Exit(w) => ("exit", *w),
                };
                self.form("flow ", |p| {
                    p.out.push_str(tag);
                    if let Some(w) = arg {
                        p.out.push(' ');
                        p.word(w);
                    }
                });
            }
        }
        self.active_stmts[idx] = false;
    }

    fn loop_stmt(&mut self, lp: &LoopStmt) {
        let redirs = match lp {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                let tag = if matches!(lp, LoopStmt::While { .. }) {
                    "while"
                } else {
                    "until"
                };
                w!(self, "({tag} ");
                self.stmt(*cond);
                self.out.push(' ');
                self.stmt(*body);
                redirs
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
                w!(self, "({tag} ");
                self.sym(*var);
                self.out.push(' ');
                match items {
                    Some(words) => self.word_group(words),
                    None => self.out.push_str(":positional"),
                }
                self.out.push(' ');
                self.stmt(*body);
                redirs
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
                redirs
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
                redirs
            }
        };
        self.redirs(redirs);
        self.out.push(')');
    }

    fn assign(&mut self, assign: &Assignment) {
        w!(self, "(assign {:?} ", assign.scope);
        match &assign.target {
            AssignTarget::Var(sym) => self.sym(*sym),
            AssignTarget::Subscript { var, index } => {
                sx!(self, ("sub"), self.sym(*var), self.word(*index));
            }
        }
        self.out
            .push_str(if assign.append { " += " } else { " = " });
        match &assign.rhs {
            AssignRhs::Scalar(w) => self.word(*w),
            AssignRhs::Array(items) => {
                self.out.push_str("(array");
                self.list(items, |p, item| match item {
                    ArrayInitItem::Value(w) => p.word(*w),
                    ArrayInitItem::Keyed { key, value, append } => {
                        let tag = if *append { "kv+" } else { "kv" };
                        sx!(p, ("{tag}"), p.word(*key), p.word(*value));
                    }
                });
                self.out.push(')');
            }
        }
        self.out.push(')');
    }

    fn redirs(&mut self, redirs: &[RedirId]) {
        if !redirs.is_empty() {
            self.out.push_str(" (redirs");
            self.list(redirs, |p, &r| p.redir(r));
            self.out.push(')');
        }
    }

    fn redir(&mut self, id: RedirId) {
        let Some((redir, _)) = self.unit.redirs.get(id.index()) else {
            w!(self, "<invalid-{id}>");
            return;
        };
        self.out.push_str("(redir ");
        match redir.fd {
            RedirFd::Default => self.out.push_str("default"),
            RedirFd::Explicit(fd) => w!(self, "fd:{fd}"),
            RedirFd::VarAlloc(sym) => {
                self.out.push_str("var:");
                self.sym(sym);
            }
        }
        self.out.push(' ');
        match &redir.kind {
            RedirKind::File { mode, target } => {
                w!(self, "{mode:?} ");
                self.word(*target);
            }
            RedirKind::Dup { target, move_fd } => {
                w!(self, "dup(move={move_fd}) ");
                self.word(*target);
            }
            RedirKind::Close => self.out.push_str("close"),
            RedirKind::BothOut {
                append,
                clobber,
                target,
            } => {
                w!(self, "both(append={append},clobber={clobber}) ");
                self.word(*target);
            }
            RedirKind::HereDoc {
                strip_tabs, body, ..
            } => {
                w!(self, "heredoc(strip={strip_tabs}) ");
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

    fn word(&mut self, id: WordId) {
        let (idx, word) = enter_arena!(self, words, active_words, id);
        self.out.push_str("(word");
        if let Some(mode) = word.concat_override {
            w!(self, " :concat {mode:?}");
        }
        self.list(&word.parts, Self::word_part);
        self.out.push(')');
        self.active_words[idx] = false;
    }

    fn word_part(&mut self, part: &WordPart) {
        match part {
            WordPart::Literal { bytes, quoted } => {
                let tag = if *quoted { "qlit" } else { "lit" };
                sx!(self, ("{tag}"), self.bytes(bytes.as_bytes()));
            }
            WordPart::DoubleQuoted(parts) => {
                self.out.push_str("(dquote");
                self.list(parts, Self::word_part);
                self.out.push(')');
            }
            WordPart::Tilde(t) => sx!(
                self,
                ("tilde"),
                match t {
                    TildePrefix::Home => self.out.push_str("home"),
                    TildePrefix::User(u) => self.bytes(u.as_bytes()),
                    TildePrefix::Pwd => self.out.push_str("pwd"),
                    TildePrefix::OldPwd => self.out.push_str("oldpwd"),
                    TildePrefix::DirStack { offset } => w!(self, "stack:{offset}"),
                    TildePrefix::NamedDir(sym) => self.sym(*sym),
                }
            ),
            WordPart::Brace(brace) => sx!(
                self,
                ("brace"),
                match brace {
                    BraceExpr::Alternation(words) => self.word_group(words),
                    BraceExpr::Ccl(w) => {
                        self.out.push_str("ccl ");
                        self.word(*w);
                    }
                    other => w!(self, "{other:?}"),
                }
            ),
            WordPart::Param(param) => self.param(param),
            WordPart::CmdSubst { body, mode } => {
                sx!(self, ("cmd-subst {mode:?}"), self.stmt(*body))
            }
            WordPart::Arith(id) => sx!(self, ("arith"), self.arith(*id)),
            WordPart::ProcSubst { dir, body } => {
                sx!(self, ("proc-subst {dir:?}"), self.stmt(*body))
            }
            WordPart::Glob(glob) => match glob {
                GlobPart::ExtGlob { kind, patterns } => {
                    sx!(self, ("glob ext {kind:?}"), self.word_group(patterns));
                }
                GlobPart::ZshNegate(w) => sx!(self, ("glob neg"), self.word(*w)),
                GlobPart::ZshExclude { include, exclude } => {
                    sx!(
                        self,
                        ("glob excl"),
                        self.word(*include),
                        self.word(*exclude)
                    );
                }
                GlobPart::ZshRepeat {
                    pattern,
                    one_or_more,
                } => {
                    sx!(
                        self,
                        ("glob repeat(plus={one_or_more})"),
                        self.word(*pattern)
                    );
                }
                other => w!(self, "(glob {other:?})"),
            },
        }
    }

    fn param(&mut self, param: &ParamExpand) {
        self.out.push_str("(param ");
        match &param.target {
            ParamTarget::Named(sym) => self.sym(*sym),
            ParamTarget::Positional(n) => w!(self, "${n}"),
            ParamTarget::Special(sp) => w!(self, "{sp:?}"),
            ParamTarget::Nested(inner) => self.param(inner),
        }
        if let Some(sub) = &param.subscript {
            self.out.push_str(" [");
            match sub {
                Subscript::At => self.out.push('@'),
                Subscript::Star => self.out.push('*'),
                Subscript::Index(id) | Subscript::IndexOrKey { arith: id, .. } => self.arith(*id),
                Subscript::Slice { start, end, .. } => {
                    self.arith(*start);
                    self.out.push(',');
                    self.opt_arith(*end);
                }
                Subscript::Key(w) => self.word(*w),
                Subscript::Fish(items) => self.sep_list(items, |p, item| match item {
                    FishIndex::Single(id) => p.arith(*id),
                    FishIndex::Range { start, end } => {
                        p.opt_arith(*start);
                        p.out.push_str("..");
                        p.opt_arith(*end);
                    }
                }),
            }
            self.out.push(']');
        }
        match &param.op {
            ParamOp::None => {}
            ParamOp::Length => self.out.push_str(" :len"),
            ParamOp::Keys { splice } => w!(self, " :keys(splice={splice})"),
            ParamOp::Indirect => self.out.push_str(" :indirect"),
            ParamOp::Default { colon_null, word }
            | ParamOp::AssignDefault { colon_null, word }
            | ParamOp::Alternate { colon_null, word } => {
                let tag = match param.op {
                    ParamOp::Default { .. } => "default",
                    ParamOp::AssignDefault { .. } => "assign-default",
                    _ => "alt",
                };
                w!(self, " :{tag}(colon={colon_null}) ");
                self.word(*word);
            }
            ParamOp::ErrorIfUnset { colon_null, msg } => {
                w!(self, " :err-unset(colon={colon_null})");
                if let Some(w) = msg {
                    self.out.push(' ');
                    self.word(*w);
                }
            }
            ParamOp::Trim {
                side,
                longest,
                pattern,
            } => {
                w!(self, " :trim({side},longest={longest}) ");
                self.word(*pattern);
            }
            ParamOp::Replace {
                mode,
                pattern,
                replacement,
            } => {
                w!(self, " :replace({mode:?}) ");
                self.word(*pattern);
                self.out.push(' ');
                self.word(*replacement);
            }
            ParamOp::CaseMod { mode, pattern } => {
                w!(self, " :case({mode:?})");
                if let Some(w) = pattern {
                    self.out.push(' ');
                    self.word(*w);
                }
            }
            ParamOp::BadSubst(msg) => w!(self, " :bad-subst({:?})", msg.as_bytes()),
        }
        if !param.zsh_flags.is_empty() {
            w!(self, " :flags {:?}", param.zsh_flags);
        }
        if !param.modifiers.is_empty() {
            self.out.push_str(" :mods (");
            self.sep_list(&param.modifiers, |p, m| match m {
                ZshModifier::Substitute {
                    pattern,
                    replacement,
                    global,
                } => {
                    sx!(
                        p,
                        ("sub global={global}"),
                        p.word(*pattern),
                        p.word(*replacement)
                    );
                }
                other => w!(p, "{other:?}"),
            });
            self.out.push(')');
        }
        if param.exists_test {
            self.out.push_str(" :exists");
        }
        self.out.push(')');
    }

    fn arith(&mut self, id: ArithId) {
        let (idx, expr) = enter_arena!(self, ariths, active_ariths, id);
        match expr {
            ArithExpr::Int(n) => w!(self, "{n}"),
            ArithExpr::Float(v) => w!(self, "{v}"),
            ArithExpr::Var(sym) => self.sym(*sym),
            ArithExpr::Subscript { var, index } => {
                sx!(self, ("aref"), self.sym(*var), self.arith(*index));
            }
            ArithExpr::Word(w) | ArithExpr::Dynamic(w) => self.word(*w),
            ArithExpr::Unary { op, expr } => sx!(self, ("{op:?}"), self.arith(*expr)),
            ArithExpr::Binary { op, lhs, rhs } => {
                sx!(self, ("{op:?}"), self.arith(*lhs), self.arith(*rhs));
            }
            ArithExpr::Assign {
                op,
                target,
                index,
                value,
            } => {
                w!(self, "({op:?} ");
                self.sym(*target);
                if let Some(i) = index {
                    self.out.push('[');
                    self.arith(*i);
                    self.out.push(']');
                }
                self.out.push(' ');
                self.arith(*value);
                self.out.push(')');
            }
            ArithExpr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                sx!(
                    self,
                    ("?:"),
                    self.arith(*cond),
                    self.arith(*then_expr),
                    self.arith(*else_expr)
                );
            }
            ArithExpr::Comma { lhs, rhs } => {
                sx!(self, (","), self.arith(*lhs), self.arith(*rhs));
            }
            ArithExpr::PreInc { var, .. }
            | ArithExpr::PreDec { var, .. }
            | ArithExpr::PostInc { var, .. }
            | ArithExpr::PostDec { var, .. } => {
                let tag = match expr {
                    ArithExpr::PreInc { .. } => "++pre",
                    ArithExpr::PreDec { .. } => "--pre",
                    ArithExpr::PostInc { .. } => "++post",
                    _ => "--post",
                };
                sx!(self, ("{tag}"), self.sym(*var));
            }
            ArithExpr::Call { name, args, .. } => {
                self.out.push_str("(call ");
                self.sym(*name);
                self.list(args, |p, &a| p.arith(a));
                self.out.push(')');
            }
            ArithExpr::CharCode(sym) => {
                self.out.push('#');
                self.sym(*sym);
            }
            ArithExpr::CharLiteral { raw, .. } => {
                w!(self, "##{}", String::from_utf8_lossy(raw.as_bytes()))
            }
            ArithExpr::LeadingZeroInt(raw) => {
                w!(self, "{}", String::from_utf8_lossy(raw.as_bytes()))
            }
            ArithExpr::Format { expr, .. } => sx!(self, ("fmt"), self.arith(*expr)),
            ArithExpr::Error(msg) => {
                w!(self, "(err {:?})", String::from_utf8_lossy(msg.as_bytes()))
            }
        }
        self.active_ariths[idx] = false;
    }

    fn cond(&mut self, id: CondId) {
        let (idx, expr) = enter_arena!(self, conds, active_conds, id);
        match expr {
            CondExpr::WordNonEmpty(w) => sx!(self, ("non-empty"), self.word(*w)),
            CondExpr::Unary { op, arg } => {
                sx!(self, ("unary"), self.bytes(op.as_bytes()), self.word(*arg));
            }
            CondExpr::Binary { op, lhs, rhs } => {
                sx!(
                    self,
                    ("binary"),
                    self.bytes(op.as_bytes()),
                    self.word(*lhs),
                    self.word(*rhs)
                );
            }
            CondExpr::Not(inner) => sx!(self, ("not"), self.cond(*inner)),
            CondExpr::And(lhs, rhs) | CondExpr::Or(lhs, rhs) => {
                let tag = if matches!(expr, CondExpr::And(..)) {
                    "and"
                } else {
                    "or"
                };
                sx!(self, ("{tag}"), self.cond(*lhs), self.cond(*rhs));
            }
        }
        self.active_conds[idx] = false;
    }
}
