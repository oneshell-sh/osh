//! Canonical Zsh syntax text formatter for HIR statements (matching Zsh `text.c` / `getpermtext`).
//!
//! Used for `ZSH_DEBUG_CMD`, `functions` / `which` output, and `$functions[...]`.

use osh_core::{Interner, Span, Symbol};

use crate::ids::{ArithId, CondId, RedirId, StmtId, WordId};
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, BlockScopeKind, CaseArm,
    CaseTerminator, FlowControl, HereDocBody, HirUnit, ListOp, LoopStmt, OpenMode, RedirFd,
    RedirKind, SimpleCmd, Stmt,
};
use crate::word::{ArithExpr, CmdSubstMode, CondExpr, ParamTarget, WordPart};
use crate::zsh_text_helpers::{assign_source_start, special_param_byte, strip_simple_quotes};

/// Formats a HIR statement into canonical Zsh command text using tab indentation starting at depth 0.
#[must_use]
pub fn format_zsh_stmt(unit: &HirUnit, stmt_id: StmtId, interner: &Interner) -> Vec<u8> {
    format_zsh_stmt_with_indent(unit, stmt_id, interner, b"\t", 0)
}

/// Formats a HIR statement structurally from HIR nodes without slicing `unit.source`.
#[must_use]
pub fn format_zsh_stmt_structural(unit: &HirUnit, stmt_id: StmtId, interner: &Interner) -> Vec<u8> {
    ZshFormatter::new(unit, interner, b"\t").render(stmt_id, 0, false)
}

/// Formats a HIR statement into canonical Zsh text with configurable indentation unit and depth.
#[must_use]
pub fn format_zsh_stmt_with_indent(
    unit: &HirUnit,
    stmt_id: StmtId,
    interner: &Interner,
    indent_unit: &[u8],
    initial_depth: usize,
) -> Vec<u8> {
    ZshFormatter::new(unit, interner, indent_unit).render(stmt_id, initial_depth, true)
}

/// Formats a shell function body into canonical Zsh text with configurable indentation unit.
///
/// Unwraps an outer redirect-free shared brace block (`fn() { body; }`) and indents lines
/// starting at depth 1, matching Zsh's `getpermtext()` output for `functions`/`which` and
/// `$functions[name]` (without a trailing newline).
#[must_use]
pub fn format_zsh_func_body(
    unit: &HirUnit,
    body_id: StmtId,
    interner: &Interner,
    indent_unit: &[u8],
) -> Vec<u8> {
    let mut fmt = ZshFormatter::new(unit, interner, indent_unit);
    let inner = fmt.unwrap_block(body_id);
    if fmt.is_empty(inner) {
        return Vec::new();
    }
    let redir_blk = inner == body_id
        && matches!(
            fmt.unit.stmt(body_id),
            Some((Stmt::Block { scope: BlockScopeKind::Shared, redirs, .. }, _)) if !redirs.is_empty()
        );
    if !redir_blk {
        fmt.put(indent_unit);
    }
    fmt.fmt_stmt(inner, usize::from(!redir_blk));
    fmt.flush_heredocs();
    fmt.out
}

struct ZshFormatter<'a> {
    unit: &'a HirUnit,
    interner: &'a Interner,
    indent_unit: &'a [u8],
    use_source: bool,
    heredocs: Vec<(Vec<u8>, Vec<u8>)>,
    out: Vec<u8>,
}

impl<'a> ZshFormatter<'a> {
    fn new(unit: &'a HirUnit, interner: &'a Interner, indent_unit: &'a [u8]) -> Self {
        Self {
            unit,
            interner,
            indent_unit,
            use_source: true,
            heredocs: Vec::new(),
            out: Vec::with_capacity(64),
        }
    }

    fn render(mut self, stmt_id: StmtId, depth: usize, use_source: bool) -> Vec<u8> {
        self.use_source = use_source;
        self.fmt_stmt(stmt_id, depth);
        self.flush_heredocs();
        self.out
    }

    fn put(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    fn is_empty(&self, id: StmtId) -> bool {
        matches!(self.unit.stmt(id), Some((Stmt::Empty, _)) | None)
    }

    fn unwrap_block(&self, id: StmtId) -> StmtId {
        match self.unit.stmt(id) {
            Some((
                Stmt::Block {
                    body,
                    scope: BlockScopeKind::Shared,
                    redirs,
                },
                _,
            )) if redirs.is_empty() => *body,
            _ => id,
        }
    }

    fn nl(&mut self, depth: usize) {
        self.flush_heredocs();
        self.out.push(b'\n');
        for _ in 0..depth {
            self.put(self.indent_unit);
        }
    }

    fn flush_heredocs(&mut self) {
        for (body, delim) in std::mem::take(&mut self.heredocs) {
            self.out.push(b'\n');
            self.put(&body);
            if !body.is_empty() && !body.ends_with(b"\n") {
                self.out.push(b'\n');
            }
            self.put(&delim);
        }
    }

    fn sym(&mut self, s: Symbol) {
        if let Some(name) = self.interner.try_resolve(s) {
            self.put(name);
        }
    }

    fn word_slice(&self, id: WordId) -> Option<&'a [u8]> {
        if !self.use_source {
            return None;
        }
        self.unit
            .word(id)
            .and_then(|(_, s)| self.unit.source_slice(*s))
            .filter(|sl| !sl.is_empty())
    }

    fn fmt_word(&mut self, id: WordId) {
        if let Some(sl) = self.word_slice(id) {
            self.put(sl);
        } else if let Some((expr, _)) = self.unit.word(id) {
            self.fmt_word_parts(&expr.parts, false);
        }
    }

    fn fmt_words(&mut self, words: &[WordId], sep: &[u8], leading_sep: bool) {
        for (i, &w) in words.iter().enumerate() {
            if leading_sep || i > 0 {
                self.put(sep);
            }
            self.fmt_word(w);
        }
    }

    fn fmt_wrapped(&mut self, open: &[u8], close: &[u8], f: impl FnOnce(&mut Self)) {
        self.put(open);
        f(self);
        self.put(close);
    }

    fn fmt_word_parts(&mut self, parts: &[WordPart], heredoc_esc: bool) {
        for part in parts {
            match part {
                WordPart::Literal { bytes, .. } if heredoc_esc => {
                    let raw = bytes.as_bytes();
                    for (i, &b) in raw.iter().enumerate() {
                        let next_esc = raw
                            .get(i + 1)
                            .is_none_or(|&n| matches!(n, b'$' | b'`' | b'\\' | b'\n'));
                        if matches!(b, b'$' | b'`') || (b == b'\\' && next_esc) {
                            self.out.push(b'\\');
                        }
                        self.out.push(b);
                    }
                }
                WordPart::Literal { bytes, .. } => self.put(bytes.as_bytes()),
                WordPart::DoubleQuoted(inner) => {
                    self.fmt_wrapped(b"\"", b"\"", |s| s.fmt_word_parts(inner, false));
                }
                WordPart::Param(p) => self.fmt_wrapped(b"${", b"}", |s| match &p.target {
                    ParamTarget::Named(sym) => s.sym(*sym),
                    ParamTarget::Positional(n) => s.put(n.to_string().as_bytes()),
                    ParamTarget::Special(sp) => s.out.push(special_param_byte(*sp)),
                    ParamTarget::Nested(_) | ParamTarget::Indirect(_) => {}
                }),
                WordPart::CmdSubst { body, mode } => {
                    let (o, c): (&[u8], &[u8]) = match mode {
                        CmdSubstMode::DollarParen => (b"$(", b")"),
                        CmdSubstMode::Backtick => (b"`", b"`"),
                        CmdSubstMode::NoFork => (b"${ ", b"; }"),
                    };
                    self.fmt_wrapped(o, c, |s| s.fmt_stmt(*body, 0));
                }
                WordPart::Arith(aid) => self.fmt_wrapped(b"$((", b"))", |s| s.fmt_arith(*aid)),
                _ => {}
            }
        }
    }

    fn fmt_assign(&mut self, assign: &Assignment) {
        match &assign.target {
            AssignTarget::Var(s) => self.sym(*s),
            AssignTarget::Subscript { var, index } => {
                self.sym(*var);
                self.fmt_wrapped(b"[", b"]", |s| s.fmt_word(*index));
            }
        }
        self.put(if assign.append { b"+=" } else { b"=" });
        match &assign.rhs {
            AssignRhs::Scalar(w) => self.fmt_word(*w),
            AssignRhs::Array(items) => self.fmt_wrapped(b"(", b")", |s| {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        s.out.push(b' ');
                    }
                    match item {
                        ArrayInitItem::Value(w) => s.fmt_word(*w),
                        ArrayInitItem::Keyed { key, value, append } => {
                            s.fmt_wrapped(b"[", if *append { b"]+=" } else { b"]=" }, |me| {
                                me.fmt_word(*key);
                            });
                            s.fmt_word(*value);
                        }
                    }
                }
            }),
        }
    }

    fn fmt_redir_fd(&mut self, fd: RedirFd) {
        match fd {
            RedirFd::Default => {}
            RedirFd::Explicit(f) => self.put(f.as_raw().to_string().as_bytes()),
            RedirFd::VarAlloc(s) => self.fmt_wrapped(b"{", b"}", |me| me.sym(s)),
        }
    }

    fn fmt_redirs(&mut self, redirs: &[RedirId]) {
        for &rid in redirs {
            let Some((redir, rspan)) = self.unit.redir(rid) else {
                continue;
            };
            if !self.out.is_empty() && !self.out.ends_with(b" ") {
                self.out.push(b' ');
            }
            match &redir.kind {
                RedirKind::HereDoc {
                    body, delimiter, ..
                } => {
                    self.fmt_redir_fd(redir.fd);
                    let unquoted = if delimiter.is_empty() {
                        b"EOF".to_vec()
                    } else {
                        strip_simple_quotes(delimiter.as_bytes())
                    };
                    self.put(b"<<");
                    let body_bytes = match body {
                        HereDocBody::Literal(b) => {
                            self.out.push(b'\'');
                            for &c in &unquoted {
                                let single = [c];
                                self.put(if c == b'\'' { b"'\\''" } else { &single });
                            }
                            self.out.push(b'\'');
                            b.as_bytes().to_vec()
                        }
                        HereDocBody::Expanded(wid) => {
                            self.put(&unquoted);
                            let mut sub = Self::new(self.unit, self.interner, self.indent_unit);
                            if let Some((expr, _)) = self.unit.word(*wid) {
                                sub.fmt_word_parts(&expr.parts, true);
                            }
                            sub.out
                        }
                    };
                    self.heredocs.push((body_bytes, unquoted));
                }
                RedirKind::File { mode, target } => {
                    self.fmt_redir_fd(redir.fd);
                    self.put(match mode {
                        OpenMode::Read => b"< ",
                        OpenMode::Write => b"> ",
                        OpenMode::WriteClobber => b">| ",
                        OpenMode::Append => b">> ",
                        OpenMode::AppendClobber => b">>| ",
                        OpenMode::ReadWrite => b"<> ",
                    });
                    self.fmt_word(*target);
                }
                _ => {
                    if let Some(sl) = self.unit.source_slice(*rspan) {
                        self.put(sl);
                    }
                }
            }
        }
    }

    fn fmt_simple(&mut self, sc: &SimpleCmd, span: Span) {
        if sc.args.is_empty()
            && sc
                .assigns
                .first()
                .is_some_and(|a| a.scope != AssignScope::Default)
            && let Some(kw) = self
                .unit
                .source_slice(span)
                .filter(|sl| crate::is_zsh_decl_builtin(sl))
        {
            self.put(kw);
            self.out.push(b' ');
        }
        for (i, a) in sc.assigns.iter().enumerate() {
            if i > 0 {
                self.out.push(b' ');
            }
            self.fmt_assign(a);
        }
        if !sc.assigns.is_empty() {
            // Zsh `text.c` appends a trailing space after simple-command assignments.
            self.out.push(b' ');
        }
        let decl_assign = sc
            .args
            .first()
            .and_then(|&w| self.word_slice(w))
            .is_some_and(crate::is_zsh_decl_builtin)
            && sc.args[1..]
                .iter()
                .any(|&w| self.word_slice(w).is_some_and(|s| s.contains(&b'=')));
        self.fmt_words(&sc.args, b" ", false);
        if decl_assign && sc.redirs.is_empty() {
            self.out.push(b' ');
        }
        self.fmt_redirs(&sc.redirs);
    }

    fn try_fmt_merged_decl(&mut self, first: StmtId, second: StmtId) -> bool {
        let (Some((Stmt::Simple(sc1), s1)), Some((Stmt::Simple(sc2), s2))) =
            (self.unit.stmt(first), self.unit.stmt(second))
        else {
            return false;
        };
        if s1 != s2 || !sc1.args.is_empty() || sc1.assigns.is_empty() || !sc2.assigns.is_empty() {
            return false;
        }
        let Some(kw) = sc2
            .args
            .first()
            .and_then(|&w| self.word_slice(w))
            .filter(|s| crate::is_zsh_decl_builtin(s))
        else {
            return false;
        };
        let mut pieces: Vec<(u32, Result<WordId, &Assignment>)> = sc2.args[1..]
            .iter()
            .map(|&w| (self.unit.word(w).map_or(u32::MAX, |(_, s)| s.start), Ok(w)))
            .chain(
                sc1.assigns
                    .iter()
                    .map(|a| (assign_source_start(self.unit, a), Err(a))),
            )
            .collect();
        pieces.sort_by_key(|(pos, _)| *pos);
        self.put(kw);
        for (_, p) in pieces {
            self.out.push(b' ');
            match p {
                Ok(w) => self.fmt_word(w),
                Err(a) => self.fmt_assign(a),
            }
        }
        if sc1.redirs.is_empty() && sc2.redirs.is_empty() {
            self.out.push(b' ');
        } else {
            self.fmt_redirs(&sc1.redirs);
            self.fmt_redirs(&sc2.redirs);
        }
        true
    }

    fn fmt_body(&mut self, body: StmtId, depth: usize) {
        if !self.is_empty(body) {
            self.nl(depth);
            self.fmt_stmt(body, depth);
        }
    }

    fn fmt_block(&mut self, open: &[u8], close: &[u8], body: StmtId, depth: usize) {
        self.put(open);
        self.fmt_body(body, depth + 1);
        self.nl(depth);
        self.put(close);
    }

    fn fmt_stmt(&mut self, stmt_id: StmtId, depth: usize) {
        let Some((stmt, span)) = self.unit.stmt(stmt_id) else {
            return;
        };
        match stmt {
            Stmt::Empty => {}
            Stmt::Simple(sc) => self.fmt_simple(sc, *span),
            Stmt::DeclCmd(dc) => {
                for a in &dc.assigns {
                    self.fmt_assign(a);
                    self.out.push(b' ');
                }
                self.fmt_words(&dc.header, b" ", false);
                for op in &dc.operands {
                    self.out.push(b' ');
                    match op {
                        crate::stmt::DeclOperand::Word(w) => self.fmt_word(*w),
                        crate::stmt::DeclOperand::Array(a) => self.fmt_assign(a),
                    }
                }
                self.fmt_redirs(&dc.redirs);
            }
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                negated,
                timed,
            } => {
                if let Some(format) = timed {
                    self.put(format.keyword());
                }
                if *negated {
                    if stages.len() == 1 && self.is_empty(stages[0]) {
                        self.out.push(b'!');
                        return;
                    }
                    self.put(b"! ");
                }
                for (i, &stage) in stages.iter().enumerate() {
                    if i > 0 {
                        let err = pipe_stderr.get(i - 1).copied().unwrap_or(false);
                        self.put(if err { b" 2>&1 | " } else { b" | " });
                    }
                    self.fmt_stmt(stage, depth);
                }
            }
            Stmt::List { first, op, second } => {
                if *op == ListOp::Seq && self.try_fmt_merged_decl(*first, *second) {
                    return;
                }
                self.fmt_stmt(*first, depth);
                let empty2 = self.is_empty(*second);
                match op {
                    ListOp::Seq if !empty2 => self.fmt_body(*second, depth),
                    ListOp::Seq => {}
                    ListOp::And | ListOp::Or => {
                        self.put(if *op == ListOp::And { b" && " } else { b" || " });
                        self.fmt_stmt(*second, depth);
                    }
                    ListOp::Async | ListOp::Disown => {
                        self.put(if *op == ListOp::Async { b" &" } else { b" &!" });
                        if !empty2 {
                            self.out.push(b' ');
                            self.fmt_stmt(*second, depth);
                        }
                    }
                }
            }
            Stmt::FuncDef { names, body, .. } => {
                self.fmt_words(names, b" ", false);
                self.fmt_block(b" () {", b"}", self.unwrap_block(*body), depth);
            }
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => {
                self.fmt_block(b"() {", b"}", self.unwrap_block(*body), depth);
                self.fmt_words(args, b" ", true);
                self.fmt_redirs(redirs);
            }
            Stmt::Block { body, redirs, .. } | Stmt::Subshell { body, redirs } => {
                let (o, c) = if matches!(stmt, Stmt::Block { .. }) {
                    (b"{", b"}")
                } else {
                    (b"(", b")")
                };
                self.fmt_block(o, c, *body, depth);
                self.fmt_redirs(redirs);
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                self.fmt_stmt(*try_body, depth);
                let (inner, redirs) = match self.unit.stmt(*always_body) {
                    Some((Stmt::Block { body, redirs, .. }, _)) => (*body, redirs.as_slice()),
                    _ => (*always_body, &[][..]),
                };
                self.fmt_block(b" always {", b"}", inner, depth);
                self.fmt_redirs(redirs);
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                for (i, &(cond, body)) in branches.iter().enumerate() {
                    if i > 0 {
                        self.nl(depth);
                    }
                    self.put(if i == 0 { b"if " } else { b"elif " });
                    self.fmt_stmt(cond, depth);
                    self.nl(depth);
                    self.put(b"then");
                    self.fmt_body(body, depth + 1);
                }
                if let Some(eb) = else_body {
                    self.nl(depth);
                    self.put(b"else");
                    self.fmt_body(*eb, depth + 1);
                }
                self.nl(depth);
                self.put(b"fi");
                self.fmt_redirs(redirs);
            }
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => self.fmt_case(*scrutinee, arms, redirs, depth),
            Stmt::Loop(lp) => self.fmt_loop(stmt_id, lp, depth),
            Stmt::CondCmd { expr, redirs } => {
                self.fmt_wrapped(b"[[ ", b" ]]", |s| s.fmt_cond(*expr));
                self.fmt_redirs(redirs);
            }
            Stmt::ArithCmd { expr, redirs } => {
                if let Some(t) = self.unit.source_slice(*span).map(<[u8]>::trim_ascii)
                    && (t == b"!" || t.starts_with(b"(("))
                {
                    self.put(t);
                } else {
                    self.fmt_wrapped(b"(( ", b" ))", |s| s.fmt_arith(*expr));
                }
                self.fmt_redirs(redirs);
            }
            Stmt::Coproc { body, .. } => {
                self.put(b"coproc ");
                self.fmt_stmt(*body, depth);
            }
            Stmt::Flow(flow) => {
                let (kw, arg): (&[u8], Option<WordId>) = match flow {
                    FlowControl::Return(w) => (b"return", *w),
                    FlowControl::Break(w) => (b"break", *w),
                    FlowControl::Continue(w) => (b"continue", *w),
                    FlowControl::Exit(w) => (b"exit", *w),
                };
                self.put(kw);
                self.fmt_words(arg.as_slice(), b" ", true);
            }
        }
    }

    fn fmt_case(&mut self, scrutinee: WordId, arms: &[CaseArm], redirs: &[RedirId], depth: usize) {
        self.put(b"case ");
        self.fmt_word(scrutinee);
        self.put(b" in");
        for arm in arms {
            self.nl(depth + 1);
            self.out.push(b'(');
            self.fmt_words(&arm.patterns, b" | ", false);
            self.put(b") ");
            let term: &[u8] = match arm.terminator {
                CaseTerminator::Break => b";;",
                CaseTerminator::Fallthrough => b";&",
                CaseTerminator::ContinueTest => b";|",
            };
            if self.is_empty(arm.body) {
                self.out.push(b' ');
            } else if self.is_multiline_stmt(arm.body) {
                self.fmt_body(arm.body, depth + 2);
                self.nl(depth + 1);
            } else {
                self.fmt_stmt(arm.body, depth + 1);
                self.out.push(b' ');
            }
            self.put(term);
        }
        self.nl(depth);
        self.put(b"esac");
        self.fmt_redirs(redirs);
    }

    fn fmt_loop(&mut self, stmt_id: StmtId, lp: &LoopStmt, depth: usize) {
        let (body, redirs) = match lp {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                self.put(if matches!(lp, LoopStmt::While { .. }) {
                    b"while "
                } else {
                    b"until "
                });
                self.fmt_stmt(*cond, depth);
                (*body, redirs.as_slice())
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
                let is_for = matches!(lp, LoopStmt::ForIn { .. });
                self.put(if is_for { b"for " } else { b"select " });
                self.sym(*var);
                if is_for {
                    for &ex in self.unit.for_extra_vars_for(stmt_id) {
                        self.out.push(b' ');
                        self.sym(ex);
                    }
                }
                if let Some(words) = items {
                    self.put(b" in");
                    self.fmt_words(words, b" ", true);
                }
                (*body, redirs.as_slice())
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                self.put(b"for (( ");
                for (i, cl) in [init, cond, step].iter().enumerate() {
                    if i > 0 {
                        self.put(b" ; ");
                    }
                    if let Some(a) = cl {
                        self.fmt_arith(*a);
                    }
                }
                self.put(b" ))");
                (*body, redirs.as_slice())
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                self.put(b"repeat ");
                self.fmt_word(*count);
                (*body, redirs.as_slice())
            }
        };
        self.nl(depth);
        self.put(b"do");
        self.fmt_body(body, depth + 1);
        self.nl(depth);
        self.put(b"done");
        self.fmt_redirs(redirs);
    }

    fn fmt_cond(&mut self, id: CondId) {
        let Some((expr, _)) = self.unit.cond(id) else {
            return;
        };
        match expr {
            CondExpr::Not(inner) => {
                self.put(b"! ");
                self.fmt_cond(*inner);
            }
            CondExpr::And(l, r) | CondExpr::Or(l, r) => {
                self.fmt_cond(*l);
                self.put(if matches!(expr, CondExpr::And(..)) {
                    b" && "
                } else {
                    b" || "
                });
                self.fmt_cond(*r);
            }
            CondExpr::Unary { op, arg } => {
                self.put(op.as_bytes());
                self.out.push(b' ');
                self.fmt_word(*arg);
            }
            CondExpr::Binary { op, lhs, rhs } => {
                self.fmt_word(*lhs);
                self.out.push(b' ');
                self.put(op.as_bytes());
                self.out.push(b' ');
                self.fmt_word(*rhs);
            }
            CondExpr::WordNonEmpty(w) => self.fmt_word(*w),
        }
    }

    fn fmt_arith(&mut self, id: ArithId) {
        let Some((expr, span)) = self.unit.arith(id) else {
            return;
        };
        if let Some(t) = self.unit.source_slice(*span).map(<[u8]>::trim_ascii)
            && !t.is_empty()
            && !t.starts_with(b"((")
        {
            self.put(t);
        } else {
            match expr {
                ArithExpr::Int(n) => self.put(n.to_string().as_bytes()),
                ArithExpr::Var(s) => self.sym(*s),
                ArithExpr::Word(w) | ArithExpr::Dynamic(w) => self.fmt_word(*w),
                _ => {}
            }
        }
    }

    fn is_multiline_stmt(&self, stmt_id: StmtId) -> bool {
        !matches!(
            self.unit.stmt(stmt_id).map(|(s, _)| s),
            None | Some(
                Stmt::Empty
                    | Stmt::Simple(_)
                    | Stmt::Pipeline { .. }
                    | Stmt::CondCmd { .. }
                    | Stmt::ArithCmd { .. }
                    | Stmt::Flow(_)
                    | Stmt::Coproc { .. }
                    | Stmt::List {
                        op: ListOp::And | ListOp::Or | ListOp::Async | ListOp::Disown,
                        ..
                    }
            )
        )
    }
}
