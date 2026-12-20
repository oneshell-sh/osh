//! Canonical Zsh syntax text formatter for HIR statements (matching Zsh `text.c` / `getpermtext`).
//!
//! Used for `ZSH_DEBUG_CMD`, `functions` / `which` output, and `$functions[...]`.

use osh_core::{Interner, Span};

use crate::ids::{RedirId, StmtId, WordId};
use crate::stmt::{
    ArrayInitItem, AssignRhs, AssignScope, Assignment, BlockScopeKind, CaseArm, CaseTerminator,
    FlowControl, HereDocBody, HirUnit, ListOp, LoopStmt, RedirKind, SimpleCmd, Stmt,
};
use crate::syntax_text::{SyntaxText, TextBuffer};

/// Formats a HIR statement into canonical Zsh command text using tab indentation starting at depth 0.
#[must_use]
pub fn format_zsh_stmt(unit: &HirUnit, stmt_id: StmtId, interner: &Interner) -> Vec<u8> {
    format_zsh_stmt_with_indent(unit, stmt_id, interner, b"\t", 0)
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
    ZshFormatter::new(unit, interner, indent_unit).render(stmt_id, initial_depth)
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
            fmt.buf.unit.stmt(body_id),
            Some((Stmt::Block { scope: BlockScopeKind::Shared, redirs, .. }, _)) if !redirs.is_empty()
        );
    if !redir_blk {
        fmt.put(indent_unit);
    }
    fmt.fmt_stmt(inner, usize::from(!redir_blk));
    fmt.flush_heredocs();
    fmt.buf.out
}

struct ZshFormatter<'a> {
    buf: TextBuffer<'a>,
    indent_unit: &'a [u8],
    /// The text and the delimiter of each here-document that starts in this line.
    heredocs: Vec<(&'a [u8], Vec<u8>)>,
}

impl<'a> SyntaxText<'a> for ZshFormatter<'a> {
    const ZSH: bool = true;

    fn buf(&mut self) -> &mut TextBuffer<'a> {
        &mut self.buf
    }

    fn nested_stmt(&mut self, id: StmtId) {
        self.fmt_stmt(id, 0);
    }
}

impl<'a> ZshFormatter<'a> {
    fn new(unit: &'a HirUnit, interner: &'a Interner, indent_unit: &'a [u8]) -> Self {
        Self {
            buf: TextBuffer::new(unit, interner),
            indent_unit,
            heredocs: Vec::new(),
        }
    }

    fn render(mut self, stmt_id: StmtId, depth: usize) -> Vec<u8> {
        self.fmt_stmt(stmt_id, depth);
        self.flush_heredocs();
        self.buf.out
    }

    fn is_empty(&self, id: StmtId) -> bool {
        matches!(self.buf.unit.stmt(id), Some((Stmt::Empty, _)) | None)
    }

    fn unwrap_block(&self, id: StmtId) -> StmtId {
        match self.buf.unit.stmt(id) {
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
        self.buf.out.push(b'\n');
        for _ in 0..depth {
            self.put(self.indent_unit);
        }
    }

    fn flush_heredocs(&mut self) {
        for (body, delim) in std::mem::take(&mut self.heredocs) {
            self.buf.out.push(b'\n');
            self.put(body);
            if !body.is_empty() && !body.ends_with(b"\n") {
                self.buf.out.push(b'\n');
            }
            self.put(&delim);
        }
    }

    fn fmt_redirs(&mut self, redirs: &[RedirId]) {
        for &rid in redirs {
            let Some(redir) = self.buf.unit.redir(rid) else {
                continue;
            };
            if !self.buf.out.is_empty() && !self.buf.out.ends_with(b" ") {
                self.put(b" ");
            }
            let RedirKind::HereDoc {
                body, delimiter, ..
            } = &redir.0.kind
            else {
                self.plain_redir(redir);
                continue;
            };
            self.redir_fd(redir.0.fd, -1);
            let delimiter = if delimiter.is_empty() {
                b"EOF".to_vec()
            } else {
                strip_simple_quotes(delimiter.as_bytes())
            };
            self.put(b"<<");
            let text = match body {
                HereDocBody::Literal(text) => {
                    self.single_quoted(&delimiter);
                    text.as_bytes()
                }
                HereDocBody::Expanded(word) => {
                    self.put(&delimiter);
                    self.buf.unit.written_text(*word)
                }
            };
            self.heredocs.push((text, delimiter));
        }
    }

    fn spaced_words(&mut self, words: &[WordId]) {
        for &word in words {
            self.put(b" ");
            self.word(word);
        }
    }

    fn fmt_simple(&mut self, sc: &SimpleCmd, span: Span) {
        if sc.args.is_empty()
            && sc
                .assigns
                .first()
                .is_some_and(|a| a.scope != AssignScope::Default)
            && let Some(kw) = self
                .buf
                .unit
                .source_slice(span)
                .filter(|sl| crate::is_zsh_decl_builtin(sl))
        {
            self.put(kw);
            self.buf.out.push(b' ');
        }
        for (i, a) in sc.assigns.iter().enumerate() {
            if i > 0 {
                self.buf.out.push(b' ');
            }
            self.assignment(a);
        }
        if !sc.assigns.is_empty() {
            // Zsh `text.c` appends a trailing space after simple-command assignments.
            self.buf.out.push(b' ');
        }
        let decl_assign = sc
            .args
            .first()
            .map(|&w| self.buf.unit.written_text(w))
            .is_some_and(crate::is_zsh_decl_builtin)
            && sc.args[1..]
                .iter()
                .any(|&w| self.buf.unit.written_text(w).contains(&b'='));
        self.words(&sc.args, b" ");
        if decl_assign && sc.redirs.is_empty() {
            self.buf.out.push(b' ');
        }
        self.fmt_redirs(&sc.redirs);
    }

    fn try_fmt_merged_decl(&mut self, first: StmtId, second: StmtId) -> bool {
        let (Some((Stmt::Simple(sc1), s1)), Some((Stmt::Simple(sc2), s2))) =
            (self.buf.unit.stmt(first), self.buf.unit.stmt(second))
        else {
            return false;
        };
        if s1 != s2 || !sc1.args.is_empty() || sc1.assigns.is_empty() || !sc2.assigns.is_empty() {
            return false;
        }
        let Some(kw) = sc2
            .args
            .first()
            .map(|&w| self.buf.unit.written_text(w))
            .filter(|s| crate::is_zsh_decl_builtin(s))
        else {
            return false;
        };
        let mut pieces: Vec<(u32, Result<WordId, &Assignment>)> = sc2.args[1..]
            .iter()
            .map(|&w| {
                (
                    self.buf.unit.word(w).map_or(u32::MAX, |(_, s)| s.start),
                    Ok(w),
                )
            })
            .chain(
                sc1.assigns
                    .iter()
                    .map(|a| (assign_source_start(self.buf.unit, a), Err(a))),
            )
            .collect();
        pieces.sort_by_key(|(pos, _)| *pos);
        self.put(kw);
        for (_, p) in pieces {
            self.buf.out.push(b' ');
            match p {
                Ok(w) => self.word(w),
                Err(a) => self.assignment(a),
            }
        }
        if sc1.redirs.is_empty() && sc2.redirs.is_empty() {
            self.buf.out.push(b' ');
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
        let Some((stmt, span)) = self.buf.unit.stmt(stmt_id) else {
            return;
        };
        match stmt {
            Stmt::Empty => {}
            Stmt::Simple(sc) => self.fmt_simple(sc, *span),
            Stmt::DeclCmd(dc) => {
                for a in &dc.assigns {
                    self.assignment(a);
                    self.buf.out.push(b' ');
                }
                self.words(&dc.header, b" ");
                for op in &dc.operands {
                    self.buf.out.push(b' ');
                    match op {
                        crate::stmt::DeclOperand::Word(w) => self.word(*w),
                        crate::stmt::DeclOperand::Array(a) => self.assignment(a),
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
                        self.buf.out.push(b'!');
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
                            self.buf.out.push(b' ');
                            self.fmt_stmt(*second, depth);
                        }
                    }
                }
            }
            Stmt::FuncDef { names, body, .. } => {
                self.words(names, b" ");
                self.fmt_block(b" () {", b"}", self.unwrap_block(*body), depth);
            }
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => {
                self.fmt_block(b"() {", b"}", self.unwrap_block(*body), depth);
                self.spaced_words(args);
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
                let (inner, redirs) = match self.buf.unit.stmt(*always_body) {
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
                self.wrapped(b"[[ ", b" ]]", |s| s.cond(*expr));
                self.fmt_redirs(redirs);
            }
            Stmt::ArithCmd { expr, redirs } => {
                if let Some(t) = self.buf.unit.source_slice(*span).map(<[u8]>::trim_ascii)
                    && (t == b"!" || t.starts_with(b"(("))
                {
                    self.put(t);
                } else {
                    self.wrapped(b"(( ", b" ))", |s| s.arith(*expr));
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
                self.spaced_words(arg.as_slice());
            }
        }
    }

    fn fmt_case(&mut self, scrutinee: WordId, arms: &[CaseArm], redirs: &[RedirId], depth: usize) {
        self.put(b"case ");
        self.word(scrutinee);
        self.put(b" in");
        for arm in arms {
            self.nl(depth + 1);
            self.buf.out.push(b'(');
            self.words(&arm.patterns, if arm.is_group { b"|" } else { b" | " });
            self.put(b") ");
            let term: &[u8] = match arm.terminator {
                CaseTerminator::Break => b";;",
                CaseTerminator::Fallthrough => b";&",
                CaseTerminator::ContinueTest => b";|",
            };
            if self.is_empty(arm.body) {
                self.buf.out.push(b' ');
            } else if self.is_multiline_stmt(arm.body) {
                self.fmt_body(arm.body, depth + 2);
                self.nl(depth + 1);
            } else {
                self.fmt_stmt(arm.body, depth + 1);
                self.buf.out.push(b' ');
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
                self.buf.sym(*var);
                if is_for {
                    for &ex in self.buf.unit.for_extra_vars_for(stmt_id) {
                        self.buf.out.push(b' ');
                        self.buf.sym(ex);
                    }
                }
                if let Some(words) = items {
                    self.put(b" in");
                    self.spaced_words(words);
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
                        self.arith(*a);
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
                self.word(*count);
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

    fn is_multiline_stmt(&self, stmt_id: StmtId) -> bool {
        !matches!(
            self.buf.unit.stmt(stmt_id).map(|(s, _)| s),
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

fn assign_source_start(unit: &HirUnit, assign: &Assignment) -> u32 {
    match &assign.rhs {
        AssignRhs::Scalar(w) => unit.word(*w).map_or(u32::MAX, |(_, s)| s.start),
        AssignRhs::Array(items) => items
            .first()
            .and_then(|it| {
                unit.word(match it {
                    ArrayInitItem::Value(w) | ArrayInitItem::Keyed { key: w, .. } => *w,
                })
            })
            .map_or(u32::MAX, |(_, s)| s.start),
    }
}

fn strip_simple_quotes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' {
            out.extend(raw.get(i + 1).copied());
            i += 2;
        } else {
            if !matches!(raw[i], b'\'' | b'"') {
                out.push(raw[i]);
            }
            i += 1;
        }
    }
    out
}
