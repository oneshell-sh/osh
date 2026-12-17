//! Canonical Zsh function formatting (`functions`, `typeset -f`, `which`, `whence -f`).

use osh_core::Span;
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, BlockScopeKind, CaseTerminator, FlowControl, ListOp,
    LoopStmt, RedirId, SimpleCmd, Stmt, StmtId, WordId,
};
use osh_state::{AutoloadSpec, FunctionEntry, ShellState};

use super::func_format_aux::{ZshFormatter, format_func_name, make_indent};

/// Formats an autoload stub function (`# undefined` + `builtin autoload -X...`).
pub(crate) fn format_autoload_entry(
    name: &[u8],
    spec: &AutoloadSpec,
    tab_spaces: Option<usize>,
    state: &ShellState,
    out: &mut Vec<u8>,
) {
    let indent = make_indent(tab_spaces);
    format_func_name(name, state, out);
    out.extend_from_slice(b" () {\n");
    out.extend_from_slice(&indent);
    out.extend_from_slice(b"# undefined\n");
    out.extend_from_slice(&indent);
    out.extend_from_slice(b"builtin autoload -X");
    if spec.unaliased {
        out.push(b'U');
    }
    if spec.zsh_style {
        out.push(b'z');
    }
    if spec.ksh_style {
        out.push(b'k');
    }
    out.extend_from_slice(b"\n}\n");
}

/// Formats a shell function definition in canonical Zsh `getpermtext()` style.
pub(crate) fn format_function_entry(
    name: &[u8],
    entry: &FunctionEntry,
    tab_spaces: Option<usize>,
    state: &ShellState,
    out: &mut Vec<u8>,
) {
    let indent = make_indent(tab_spaces);
    format_func_name(name, state, out);
    out.extend_from_slice(b" () {\n");
    if entry.traced {
        out.extend_from_slice(&indent);
        out.extend_from_slice(b"# traced\n");
    }

    let unit = &entry.hir;
    let (inner_root, trailing_redirs): (StmtId, &[RedirId]) = match unit.stmt(entry.root) {
        Some((
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            },
            _,
        )) => (*body, redirs.as_slice()),
        _ => (entry.root, &[]),
    };

    let mut fmt = ZshFormatter {
        unit,
        interner: &state.interner,
        indent: &indent,
        pending_heredocs: Vec::new(),
    };
    if !matches!(unit.stmt(inner_root), Some((Stmt::Empty, _)) | None) {
        fmt.push_indent(out, 1);
        fmt.fmt_stmt(inner_root, 1, out);
        fmt.flush_heredocs(out);
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    out.push(b'}');
    if !trailing_redirs.is_empty() {
        fmt.fmt_redirs(trailing_redirs, out);
        fmt.flush_heredocs(out);
    }
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
}

impl ZshFormatter<'_> {
    fn fmt_stmt(&mut self, stmt_id: StmtId, depth: usize, out: &mut Vec<u8>) {
        let Some((stmt, span)) = self.unit.stmt(stmt_id) else {
            return;
        };
        let span = *span;
        match stmt {
            Stmt::Empty => {}
            Stmt::Simple(sc) => self.fmt_simple(sc, span, out),
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                negated,
                timed,
            } => {
                if *timed {
                    out.extend_from_slice(b"time");
                    if *negated || !stages.is_empty() {
                        out.push(b' ');
                    }
                }
                if *negated {
                    out.push(b'!');
                    if !stages.is_empty() {
                        out.push(b' ');
                    }
                }
                for (idx, &stage) in stages.iter().enumerate() {
                    if idx > 0 {
                        let sep = if pipe_stderr.get(idx - 1).copied().unwrap_or(false) {
                            b" 2>&1 | ".as_slice()
                        } else {
                            b" | "
                        };
                        out.extend_from_slice(sep);
                    }
                    self.fmt_stmt(stage, depth, out);
                }
            }
            Stmt::List { first, op, second } => {
                if *op == ListOp::Seq
                    && self.try_fmt_synthetic_decl_list(*first, *second, span, out)
                {
                    return;
                }
                self.fmt_stmt(*first, depth, out);
                match op {
                    ListOp::Seq => {
                        self.flush_heredocs(out);
                        if !matches!(self.unit.stmt(*second), Some((Stmt::Empty, _)) | None) {
                            out.push(b'\n');
                            self.push_indent(out, depth);
                            self.fmt_stmt(*second, depth, out);
                        }
                    }
                    ListOp::And => {
                        out.extend_from_slice(b" && ");
                        self.fmt_stmt(*second, depth, out);
                    }
                    ListOp::Or => {
                        out.extend_from_slice(b" || ");
                        self.fmt_stmt(*second, depth, out);
                    }
                    ListOp::Async | ListOp::Disown => {
                        out.extend_from_slice(if *op == ListOp::Async { b" &" } else { b" &!" });
                        self.flush_heredocs(out);
                        if !matches!(self.unit.stmt(*second), Some((Stmt::Empty, _)) | None) {
                            out.push(b'\n');
                            self.push_indent(out, depth);
                            self.fmt_stmt(*second, depth, out);
                        }
                    }
                }
            }
            Stmt::Block { body, redirs, .. } => {
                self.fmt_enclosed(b"{\n", b"}", *body, depth, out);
                self.fmt_redirs(redirs, out);
            }
            Stmt::Subshell { body, redirs } => {
                self.fmt_enclosed(b"(\n", b")", *body, depth, out);
                self.fmt_redirs(redirs, out);
            }
            Stmt::TryAlways {
                try_body,
                always_body,
            } => {
                self.fmt_enclosed(
                    b"{\n",
                    b"}",
                    self.unwrap_shared_block(*try_body),
                    depth,
                    out,
                );
                out.extend_from_slice(b" always ");
                self.fmt_enclosed(
                    b"{\n",
                    b"}",
                    self.unwrap_shared_block(*always_body),
                    depth,
                    out,
                );
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                for (i, &(cond, body)) in branches.iter().enumerate() {
                    if i == 0 {
                        out.extend_from_slice(b"if ");
                    } else {
                        out.push(b'\n');
                        self.push_indent(out, depth);
                        out.extend_from_slice(b"elif ");
                    }
                    self.fmt_stmt(cond, depth, out);
                    self.flush_heredocs(out);
                    out.push(b'\n');
                    self.push_indent(out, depth);
                    out.extend_from_slice(b"then\n");
                    self.push_indent(out, depth + 1);
                    self.fmt_stmt(body, depth + 1, out);
                    self.flush_heredocs(out);
                }
                if let Some(eb) = else_body {
                    out.push(b'\n');
                    self.push_indent(out, depth);
                    out.extend_from_slice(b"else\n");
                    self.push_indent(out, depth + 1);
                    self.fmt_stmt(*eb, depth + 1, out);
                    self.flush_heredocs(out);
                }
                out.push(b'\n');
                self.push_indent(out, depth);
                out.extend_from_slice(b"fi");
                self.fmt_redirs(redirs, out);
            }
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => {
                out.extend_from_slice(b"case ");
                self.fmt_word(*scrutinee, out);
                out.extend_from_slice(b" in\n");
                for arm in arms {
                    self.push_indent(out, depth + 1);
                    out.push(b'(');
                    for (pi, &pat) in arm.patterns.iter().enumerate() {
                        if pi > 0 {
                            out.extend_from_slice(b" | ");
                        }
                        let before = out.len();
                        self.fmt_word(pat, out);
                        while out.len() > before && out.last().is_some_and(u8::is_ascii_whitespace)
                        {
                            out.pop();
                        }
                    }
                    out.extend_from_slice(b") ");
                    if !matches!(self.unit.stmt(arm.body), Some((Stmt::Empty, _)) | None) {
                        self.fmt_stmt(arm.body, depth + 2, out);
                        self.flush_heredocs(out);
                    }
                    let term = match arm.terminator {
                        CaseTerminator::Break => b" ;;\n".as_slice(),
                        CaseTerminator::Fallthrough => b" ;&\n",
                        CaseTerminator::ContinueTest => b" ;|\n",
                    };
                    out.extend_from_slice(term);
                }
                self.push_indent(out, depth);
                out.extend_from_slice(b"esac");
                self.fmt_redirs(redirs, out);
            }
            Stmt::AnonFunc {
                body, args, redirs, ..
            } => {
                self.fmt_enclosed(b"() {\n", b"}", self.unwrap_shared_block(*body), depth, out);
                for &a in args {
                    out.push(b' ');
                    self.fmt_word(a, out);
                }
                self.fmt_redirs(redirs, out);
            }
            Stmt::FuncDef { names, body, .. } => {
                for (i, &w) in names.iter().enumerate() {
                    if i > 0 {
                        out.push(b' ');
                    }
                    self.fmt_word(w, out);
                }
                self.fmt_enclosed(
                    b" () {\n",
                    b"}",
                    self.unwrap_shared_block(*body),
                    depth,
                    out,
                );
            }
            Stmt::Loop(loop_stmt) => self.fmt_loop(loop_stmt, stmt_id, depth, out),
            Stmt::Coproc { body, .. } => {
                out.extend_from_slice(b"coproc ");
                self.fmt_stmt(*body, depth, out);
            }
            Stmt::Flow(flow) => {
                let (kw, arg) = match flow {
                    FlowControl::Return(w) => (b"return".as_slice(), w),
                    FlowControl::Break(w) => (b"break".as_slice(), w),
                    FlowControl::Continue(w) => (b"continue".as_slice(), w),
                    FlowControl::Exit(w) => (b"exit".as_slice(), w),
                };
                out.extend_from_slice(kw);
                if let Some(w) = arg {
                    out.push(b' ');
                    self.fmt_word(*w, out);
                }
            }
            Stmt::CondCmd { expr, redirs } => {
                out.extend_from_slice(b"[[ ");
                self.fmt_cond(*expr, out);
                out.extend_from_slice(b" ]]");
                self.fmt_redirs(redirs, out);
            }
            Stmt::ArithCmd { expr, redirs } => {
                let raw = self.unit.source_slice(span).map(<[u8]>::trim_ascii);
                if raw == Some(b"!") {
                    out.push(b'!');
                } else if let Some(s) = raw
                    && s.starts_with(b"((")
                    && s.ends_with(b"))")
                {
                    out.extend_from_slice(s);
                } else {
                    out.extend_from_slice(b"(( ");
                    if let Some((_, aspan)) = self.unit.arith(*expr)
                        && let Some(slice) = self.unit.source_slice(*aspan)
                    {
                        out.extend_from_slice(slice.trim_ascii());
                    } else if let Some(s) = raw {
                        out.extend_from_slice(s);
                    }
                    out.extend_from_slice(b" ))");
                }
                self.fmt_redirs(redirs, out);
            }
        }
    }

    fn fmt_enclosed(
        &mut self,
        open: &[u8],
        close: &[u8],
        body: StmtId,
        depth: usize,
        out: &mut Vec<u8>,
    ) {
        out.extend_from_slice(open);
        if !matches!(self.unit.stmt(body), Some((Stmt::Empty, _)) | None) {
            self.push_indent(out, depth + 1);
            self.fmt_stmt(body, depth + 1, out);
            self.flush_heredocs(out);
            out.push(b'\n');
        }
        self.push_indent(out, depth);
        out.extend_from_slice(close);
    }

    fn fmt_simple(&mut self, sc: &SimpleCmd, span: Span, out: &mut Vec<u8>) {
        let mut is_decl_cmd = false;
        if sc.args.is_empty()
            && !sc.assigns.is_empty()
            && sc.assigns[0].scope != AssignScope::Default
            && let Some(kw) = self.unit.source_slice(span)
            && is_decl_keyword(kw)
        {
            out.extend_from_slice(kw);
            out.push(b' ');
            is_decl_cmd = true;
        }
        for assign in &sc.assigns {
            self.fmt_assign(assign, out);
            out.push(b' ');
        }
        if !sc.args.is_empty() {
            if let Some((_, s0)) = self.unit.word(sc.args[0])
                && self.unit.source_slice(*s0).is_some_and(is_decl_keyword)
            {
                is_decl_cmd = true;
            }
            let mut ended_with_assign = false;
            for (idx, &w) in sc.args.iter().enumerate() {
                if idx > 0 {
                    out.push(b' ');
                }
                let before = out.len();
                self.fmt_word(w, out);
                if is_decl_cmd && idx > 0 {
                    let rendered = &out[before..];
                    ended_with_assign = !rendered.starts_with(b"-")
                        && !rendered.starts_with(b"+")
                        && rendered.contains(&b'=');
                }
            }
            if is_decl_cmd && ended_with_assign {
                out.push(b' ');
            }
        }
        self.fmt_redirs(&sc.redirs, out);
    }

    fn try_fmt_synthetic_decl_list(
        &mut self,
        first_id: StmtId,
        second_id: StmtId,
        list_span: Span,
        out: &mut Vec<u8>,
    ) -> bool {
        let (Some((Stmt::Simple(s1), sp1)), Some((Stmt::Simple(s2), sp2))) =
            (self.unit.stmt(first_id), self.unit.stmt(second_id))
        else {
            return false;
        };
        if *sp1 != list_span || *sp2 != list_span {
            return false;
        }
        let (arr_cmd, decl_cmd) =
            if s1.args.is_empty() && !s1.assigns.is_empty() && !s2.args.is_empty() {
                (s1, s2)
            } else if s2.args.is_empty() && !s2.assigns.is_empty() && !s1.args.is_empty() {
                (s2, s1)
            } else {
                return false;
            };
        let Some((_, kw_span)) = self.unit.word(decl_cmd.args[0]) else {
            return false;
        };
        if !self
            .unit
            .source_slice(*kw_span)
            .is_some_and(is_decl_keyword)
        {
            return false;
        }

        enum DeclItem<'a> {
            Word(WordId),
            Assign(&'a osh_hir::Assignment),
        }

        let mut items: Vec<(u32, DeclItem<'_>)> = Vec::new();
        for (i, &w) in decl_cmd.args.iter().enumerate() {
            let pos = self.unit.word(w).map_or(0, |(_, s)| s.start);
            if i > 0 && pos == list_span.start {
                continue;
            }
            items.push((pos, DeclItem::Word(w)));
        }
        for a in &arr_cmd.assigns {
            let pos = match &a.rhs {
                AssignRhs::Array(elems) => elems
                    .first()
                    .and_then(|e| match e {
                        ArrayInitItem::Value(w) | ArrayInitItem::Keyed { key: w, .. } => {
                            self.unit.word(*w).map(|(_, s)| s.start)
                        }
                    })
                    .unwrap_or(u32::MAX),
                AssignRhs::Scalar(w) => self.unit.word(*w).map_or(u32::MAX, |(_, s)| s.start),
            };
            items.push((pos, DeclItem::Assign(a)));
        }
        items.sort_by_key(|(pos, _)| *pos);

        let mut last_is_assign = false;
        for (idx, (_, item)) in items.iter().enumerate() {
            if idx > 0 {
                out.push(b' ');
            }
            match item {
                DeclItem::Word(w) => {
                    let before = out.len();
                    self.fmt_word(*w, out);
                    let rendered = &out[before..];
                    last_is_assign = idx > 0
                        && !rendered.starts_with(b"-")
                        && !rendered.starts_with(b"+")
                        && rendered.contains(&b'=');
                }
                DeclItem::Assign(a) => {
                    self.fmt_assign(a, out);
                    last_is_assign = true;
                }
            }
        }
        if last_is_assign {
            out.push(b' ');
        }
        self.fmt_redirs(&arr_cmd.redirs, out);
        self.fmt_redirs(&decl_cmd.redirs, out);
        true
    }

    fn fmt_loop(&mut self, loop_stmt: &LoopStmt, stmt_id: StmtId, depth: usize, out: &mut Vec<u8>) {
        let (body, redirs) = match loop_stmt {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                out.extend_from_slice(if matches!(loop_stmt, LoopStmt::While { .. }) {
                    b"while ".as_slice()
                } else {
                    b"until "
                });
                self.fmt_stmt(*cond, depth, out);
                self.flush_heredocs(out);
                (*body, redirs)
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
                out.extend_from_slice(if matches!(loop_stmt, LoopStmt::ForIn { .. }) {
                    b"for ".as_slice()
                } else {
                    b"select "
                });
                if let Some(n) = self.interner.try_resolve(*var) {
                    out.extend_from_slice(n);
                }
                for &extra in self.unit.for_extra_vars_for(stmt_id) {
                    if let Some(n) = self.interner.try_resolve(extra) {
                        out.push(b' ');
                        out.extend_from_slice(n);
                    }
                }
                if let Some(words) = items {
                    out.extend_from_slice(b" in");
                    for &w in words {
                        out.push(b' ');
                        self.fmt_word(w, out);
                    }
                }
                (*body, redirs)
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                out.extend_from_slice(b"repeat ");
                self.fmt_word(*count, out);
                (*body, redirs)
            }
            LoopStmt::CFor { body, redirs, .. } => {
                out.extend_from_slice(b"for (( ; ; ))");
                (*body, redirs)
            }
        };
        out.push(b'\n');
        self.push_indent(out, depth);
        out.extend_from_slice(b"do\n");
        self.push_indent(out, depth + 1);
        self.fmt_stmt(body, depth + 1, out);
        self.flush_heredocs(out);
        out.push(b'\n');
        self.push_indent(out, depth);
        out.extend_from_slice(b"done");
        self.fmt_redirs(redirs, out);
    }

    fn unwrap_shared_block(&self, stmt_id: StmtId) -> StmtId {
        match self.unit.stmt(stmt_id) {
            Some((
                Stmt::Block {
                    body,
                    scope: BlockScopeKind::Shared,
                    redirs,
                },
                _,
            )) if redirs.is_empty() => *body,
            _ => stmt_id,
        }
    }
}

fn is_decl_keyword(word: &[u8]) -> bool {
    matches!(
        word,
        b"typeset"
            | b"local"
            | b"declare"
            | b"export"
            | b"readonly"
            | b"integer"
            | b"float"
            | b"private"
    )
}
