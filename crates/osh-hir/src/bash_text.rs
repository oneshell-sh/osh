//! How Bash prints commands and functions: `declare -f`, `type` and `$BASH_COMMAND`.

use osh_core::Interner;

use crate::ids::{ArithId, RedirId, StmtId, WordId};
use crate::stmt::{
    BlockScopeKind, CaseArm, CaseTerminator, DeclOperand, FlowControl, HereDocBody, HirUnit,
    ListOp, LoopStmt, Redir, RedirKind, Reworded, Stmt,
};
use crate::syntax_text::{SyntaxText, TextBuffer};

const INDENT: usize = 4;

/// Returns the text of a command as in `$BASH_COMMAND`.
#[must_use]
pub fn format_bash_stmt(unit: &HirUnit, stmt: StmtId, interner: &Interner) -> Vec<u8> {
    let mut text = BashText::new(unit, interner);
    text.stmt(stmt, false);
    text.heredoc_bodies(b"");
    text.buf.out
}

/// Returns what a `DEBUG` trap sees as the command when the loop or `case` at `stmt` goes on: the
/// line up to its first body.
///
/// Returns `None` if `stmt` is another command.
#[must_use]
pub fn format_bash_head(unit: &HirUnit, stmt: StmtId, interner: &Interner) -> Option<Vec<u8>> {
    let mut text = BashText::new(unit, interner);
    match &unit.stmt(stmt)?.0 {
        Stmt::Case { scrutinee, .. } => text.wrapped(b"case ", b" in ", |s| s.word(*scrutinee)),
        Stmt::Loop(command @ (LoopStmt::ForIn { .. } | LoopStmt::Select { .. })) => {
            text.loop_words(command)
        }
        _ => return None,
    }
    Some(text.buf.out)
}

/// Returns the text of a clause of `for ((...))` as a command.
#[must_use]
pub fn format_bash_arith(unit: &HirUnit, expr: Option<ArithId>, interner: &Interner) -> Vec<u8> {
    let mut text = BashText::new(unit, interner);
    text.wrapped(b"((", b"))", |s| s.clause(expr));
    text.buf.out
}

/// Returns the definition of the function `name`, without a newline after it.
#[must_use]
pub fn format_bash_function(
    name: &[u8],
    unit: &HirUnit,
    body: StmtId,
    interner: &Interner,
) -> Vec<u8> {
    let mut text = BashText::new(unit, interner);
    text.put(name);
    text.put(b" () \n{ \n");
    text.function_body(body);
    text.buf.out
}

struct BashText<'a> {
    buf: TextBuffer<'a>,
    depth: usize,
    /// How many function bodies the text is in. Each command there has a line of its own.
    functions: usize,
    /// How many lists and pipelines the text is in. They print here-documents after an operator.
    lists: usize,
    heredocs: Vec<&'a Redir>,
    /// Whether the body of a here-document ended the last command.
    after_heredoc: bool,
    /// Whether the text is the code of a `$(...)`, which keeps its line breaks.
    is_substitution: bool,
}

impl<'a> SyntaxText<'a> for BashText<'a> {
    const ZSH: bool = false;

    fn buf(&mut self) -> &mut TextBuffer<'a> {
        &mut self.buf
    }

    fn nested_stmt(&mut self, id: StmtId) {
        self.stmt(id, false);
    }

    fn written_word(&mut self, id: WordId, text: &[u8]) {
        let unit = self.buf.unit;
        let start = unit.word(id).map_or(0, |(_, span)| span.start);
        let mut rest = 0;
        for (part, span) in unit.reworded_in(id) {
            let (from, to) = ((span.start - start) as usize, (span.end - start) as usize);
            self.put(&text[rest..from]);
            rest = to;
            let body = match part {
                Reworded::Code(body) => *body,
                Reworded::Quote(quote) => {
                    self.single_quoted(quote.as_bytes());
                    continue;
                }
            };
            let mut code = Self::new(unit, self.buf.interner);
            code.is_substitution = true;
            code.stmt(body, false);
            code.heredoc_bodies(b"");
            if code.buf.out.starts_with(b"(") {
                self.put(b" ");
            }
            self.put(&code.buf.out);
        }
        self.put(&text[rest..]);
    }
}

impl<'a> BashText<'a> {
    fn new(unit: &'a HirUnit, interner: &'a Interner) -> Self {
        Self {
            buf: TextBuffer::new(unit, interner),
            depth: 0,
            functions: 0,
            lists: 0,
            heredocs: Vec::new(),
            after_heredoc: false,
            is_substitution: false,
        }
    }

    fn get(&self, id: StmtId) -> &'a Stmt {
        self.buf
            .unit
            .stmt(id)
            .map_or(&Stmt::Empty, |(stmt, _)| stmt)
    }

    fn indent(&mut self) {
        let width = self.buf.out.len() + self.depth * INDENT;
        self.buf.out.resize(width, b' ');
    }

    fn line(&mut self, text: &[u8]) {
        self.put(b"\n");
        self.indent();
        self.put(text);
    }

    fn semicolon(&mut self) {
        if !matches!(self.buf.out.last(), None | Some(b'&' | b'\n')) {
            self.put(b";");
        }
    }

    /// Prints the bodies of the here-documents that wait for the operator of their list.
    fn heredoc_bodies(&mut self, operator: &[u8]) {
        self.put(operator);
        if self.heredocs.is_empty() {
            return;
        }
        for redir in std::mem::take(&mut self.heredocs) {
            let RedirKind::HereDoc {
                delimiter, body, ..
            } = &redir.kind
            else {
                continue;
            };
            self.put(b"\n");
            match body {
                HereDocBody::Literal(text) => self.put(text.as_bytes()),
                HereDocBody::Expanded(word) => self.word(*word),
            }
            self.put(delimiter.as_bytes());
        }
        self.put(b"\n");
        if !operator.is_empty() {
            self.put(b" ");
        }
        self.after_heredoc = true;
    }

    fn redirs(&mut self, redirs: &[RedirId]) {
        self.after_heredoc &= redirs.is_empty();
        for &id in redirs {
            let Some(redir) = self.buf.unit.redir(id) else {
                continue;
            };
            self.put(b" ");
            let RedirKind::HereDoc {
                strip_tabs,
                delimiter,
                body,
            } = &redir.0.kind
            else {
                self.plain_redir(redir);
                continue;
            };
            self.redir_fd(redir.0.fd, 0);
            self.put(if *strip_tabs { b"<<-" } else { b"<<" });
            match body {
                HereDocBody::Literal(_) => self.single_quoted(delimiter.as_bytes()),
                HereDocBody::Expanded(_) => self.put(delimiter.as_bytes()),
            }
            self.heredocs.push(&redir.0);
        }
        if self.lists == 0 {
            self.heredoc_bodies(b"");
        }
    }

    /// Prints a body on lines of its own.
    fn body(&mut self, id: StmtId) {
        self.depth += 1;
        self.stmt(id, true);
        self.heredoc_bodies(b"");
        self.depth -= 1;
    }

    /// Prints what decides about a body, and the word before that body.
    ///
    /// After a here-document, `indent` blanks are before that word.
    fn test(&mut self, id: StmtId, keyword: &[u8], indent: usize) {
        self.stmt(id, false);
        self.heredoc_bodies(b"");
        self.semicolon();
        if std::mem::take(&mut self.after_heredoc) {
            self.buf.out.resize(self.buf.out.len() + indent, b' ');
        } else {
            self.put(b" ");
        }
        self.put(keyword);
        self.put(b"\n");
    }

    fn function_body(&mut self, id: StmtId) {
        let (body, redirs): (_, &[RedirId]) = match self.get(id) {
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            } => (*body, redirs),
            _ => (id, &[]),
        };
        self.functions += 1;
        self.body(body);
        self.functions -= 1;
        self.line(b"}");
        self.after_heredoc = false;
        self.redirs(redirs);
    }

    /// Prints a command, with the indentation before it if it starts a line.
    fn stmt(&mut self, id: StmtId, starts_line: bool) {
        if starts_line && !matches!(self.get(id), Stmt::List { .. } | Stmt::Pipeline { .. }) {
            self.indent();
        }
        match self.get(id) {
            Stmt::Empty => {}
            Stmt::Simple(command) => {
                let mut separator: &[u8] = b"";
                for assignment in &command.assigns {
                    self.put(separator);
                    self.assignment(assignment);
                    separator = b" ";
                }
                for &word in &command.args {
                    self.put(separator);
                    self.word(word);
                    separator = b" ";
                }
                let end = self.buf.out.len();
                self.redirs(&command.redirs);
                if separator.is_empty() && self.buf.out.len() > end {
                    self.buf.out.remove(end);
                }
            }
            Stmt::DeclCmd(command) => {
                for assignment in &command.assigns {
                    self.assignment(assignment);
                    self.put(b" ");
                }
                self.words(&command.header, b" ");
                for operand in &command.operands {
                    self.put(b" ");
                    match operand {
                        DeclOperand::Word(word) => self.word(*word),
                        DeclOperand::Array(array) => self.assignment(array),
                    }
                }
                self.redirs(&command.redirs);
            }
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                negated,
                timed,
            } => {
                if starts_line {
                    self.indent();
                }
                if let Some(format) = timed {
                    self.put(format.keyword());
                }
                if *negated {
                    self.put(b"! ");
                }
                self.lists += usize::from(stages.len() > 1);
                for (i, &stage) in stages.iter().enumerate() {
                    if i > 0 {
                        let with_stderr = pipe_stderr.get(i - 1).copied().unwrap_or(false);
                        self.heredoc_bodies(if with_stderr { b" 2>&1 |" } else { b" |" });
                        self.put(b" ");
                    }
                    self.stmt(stage, false);
                }
                self.end_list(stages.len() > 1);
            }
            Stmt::List { first, op, second } => {
                self.lists += 1;
                self.stmt(*first, starts_line);
                let is_line_break = self.is_substitution && self.is_line_break(id);
                self.list_rest(*first, *op, *second, is_line_break);
                self.end_list(true);
            }
            Stmt::FuncDef { names, body, .. } => {
                self.put(b"function ");
                self.words(names, b" ");
                self.put(b" () ");
                self.line(b"{ \n");
                self.function_body(*body);
            }
            Stmt::AnonFunc { body, .. } | Stmt::TryAlways { try_body: body, .. } => {
                self.stmt(*body, false);
            }
            Stmt::Block { body, redirs, .. } => {
                self.put(b"{ ");
                if self.functions == 0 {
                    self.stmt(*body, false);
                    self.heredoc_bodies(b"");
                    self.semicolon();
                    self.put(b" }");
                } else {
                    self.put(b"\n");
                    self.body(*body);
                    self.line(b"}");
                }
                self.after_heredoc = false;
                self.redirs(redirs);
            }
            Stmt::Subshell { body, redirs } => {
                self.put(b"( ");
                self.stmt(*body, false);
                self.heredoc_bodies(b"");
                self.put(b" )");
                self.after_heredoc = false;
                self.redirs(redirs);
            }
            Stmt::If {
                branches,
                else_body,
                redirs,
            } => {
                self.branches(branches, *else_body);
                self.redirs(redirs);
            }
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            } => {
                self.wrapped(b"case ", b" in ", |s| s.word(*scrutinee));
                self.depth += 1;
                for (i, arm) in arms.iter().enumerate() {
                    if i > 0 || !self.is_substitution {
                        self.line(b"");
                    }
                    self.case_arm(arm);
                }
                self.depth -= 1;
                self.line(b"esac");
                self.redirs(redirs);
            }
            Stmt::Loop(command) => self.loop_command(command),
            Stmt::CondCmd { expr, redirs } => {
                self.wrapped(b"[[ ", b" ]]", |s| s.cond(*expr));
                self.redirs(redirs);
            }
            Stmt::ArithCmd { expr, redirs } => {
                self.wrapped(b"((", b"))", |s| s.arith_source(*expr));
                self.redirs(redirs);
            }
            Stmt::Coproc { name, body } => {
                self.put(b"coproc ");
                if !matches!(self.get(*body), Stmt::Simple(_) | Stmt::DeclCmd(_)) {
                    match name {
                        Some(name) => self.buf.sym(*name),
                        None => self.put(b"COPROC"),
                    }
                    self.put(b" ");
                }
                self.stmt(*body, false);
            }
            Stmt::Flow(flow) => {
                let (keyword, word): (&[u8], _) = match flow {
                    FlowControl::Return(word) => (b"return", word),
                    FlowControl::Break(word) => (b"break", word),
                    FlowControl::Continue(word) => (b"continue", word),
                    FlowControl::Exit(word) => (b"exit", word),
                };
                self.put(keyword);
                if let Some(word) = word {
                    self.put(b" ");
                    self.word(*word);
                }
            }
        }
    }

    /// Prints the operator after `first`, and `second`.
    fn list_rest(&mut self, first: StmtId, op: ListOp, second: StmtId, is_line_break: bool) {
        let is_last = matches!(self.get(second), Stmt::Empty);
        match op {
            ListOp::Async | ListOp::Disown => {
                self.heredoc_bodies(b" &");
                if !is_last {
                    self.put(b" ");
                    self.stmt(second, false);
                }
                return;
            }
            ListOp::And | ListOp::Or => {
                self.heredoc_bodies(if op == ListOp::And { b" && " } else { b" || " });
                self.stmt(second, false);
                return;
            }
            ListOp::Seq if is_last => return,
            ListOp::Seq => {}
        }
        // `a & b` has no other separator.
        if self.ends_async(first) && self.buf.out.ends_with(b"&") {
            self.put(b" ");
            self.stmt(second, false);
            return;
        }
        let has_heredoc = !self.heredocs.is_empty();
        self.heredoc_bodies(b"");
        let after_heredoc = std::mem::replace(&mut self.after_heredoc, has_heredoc) || has_heredoc;
        if is_line_break {
            self.put(b"\n");
            self.stmt(second, false);
            return;
        }
        if !after_heredoc {
            self.put(b";");
        }
        if self.functions > 0 {
            self.put(b"\n");
            self.stmt(second, true);
        } else {
            self.put(b" ");
            self.stmt(second, false);
        }
    }

    /// Returns `true` if a newline separates the commands of the list `id`.
    fn is_line_break(&self, id: StmtId) -> bool {
        let unit = self.buf.unit;
        unit.stmt(id)
            .and_then(|(_, span)| unit.source_slice(*span))
            .is_some_and(|text| text == b"\n")
    }

    fn ends_async(&self, id: StmtId) -> bool {
        match self.get(id) {
            Stmt::List {
                op: ListOp::Async | ListOp::Disown,
                second,
                ..
            } => matches!(self.get(*second), Stmt::Empty),
            Stmt::List { second, .. } => self.ends_async(*second),
            _ => false,
        }
    }

    /// Ends a list, where the last here-documents of the outermost one have no operator to wait for.
    fn end_list(&mut self, is_list: bool) {
        if is_list {
            if self.lists == 1 {
                self.heredoc_bodies(b"");
            }
            self.lists -= 1;
        }
    }

    fn branches(&mut self, branches: &[(StmtId, StmtId)], else_body: Option<StmtId>) {
        let [(condition, body), rest @ ..] = branches else {
            return;
        };
        self.put(b"if ");
        // Bash does not count the depth here.
        self.test(*condition, b"then", INDENT);
        self.body(*body);
        if !rest.is_empty() || else_body.is_some() {
            self.semicolon();
            self.line(b"else\n");
            if rest.is_empty() {
                self.body(else_body.unwrap_or(*body));
            } else {
                self.depth += 1;
                self.indent();
                self.branches(rest, else_body);
                self.depth -= 1;
            }
        }
        self.semicolon();
        self.line(b"fi");
    }

    fn case_arm(&mut self, arm: &CaseArm) {
        let is_esac = |&word| self.buf.unit.written_text(word) == b"esac";
        if arm.patterns.first().is_some_and(is_esac) {
            self.put(b"(");
        }
        self.words(&arm.patterns, b" | ");
        self.put(b")\n");
        if !matches!(self.get(arm.body), Stmt::Empty) {
            self.body(arm.body);
        }
        self.line(match arm.terminator {
            CaseTerminator::Break => b";;",
            CaseTerminator::Fallthrough => b";&",
            CaseTerminator::ContinueTest => b";;&",
        });
    }

    /// Prints `for name in words`.
    fn loop_words(&mut self, command: &LoopStmt) {
        let (keyword, var, items): (&[u8], _, _) = match command {
            LoopStmt::ForIn { var, items, .. } => (b"for ", var, items),
            LoopStmt::Select { var, items, .. } => (b"select ", var, items),
            _ => return,
        };
        self.put(keyword);
        self.buf.sym(*var);
        self.put(b" in ");
        match items {
            Some(words) => self.words(words, b" "),
            None => self.put(b"\"$@\""),
        }
    }

    fn loop_command(&mut self, command: &LoopStmt) {
        let (body, redirs) = match command {
            LoopStmt::While { cond, body, redirs } | LoopStmt::Until { cond, body, redirs } => {
                let is_while = matches!(command, LoopStmt::While { .. });
                self.put(if is_while { b"while " } else { b"until " });
                self.test(*cond, b"do", self.depth * INDENT);
                self.body(*body);
                self.semicolon();
                self.line(b"done");
                self.redirs(redirs);
                return;
            }
            LoopStmt::ForIn { body, redirs, .. } | LoopStmt::Select { body, redirs, .. } => {
                self.loop_words(command);
                self.put(b";");
                (*body, redirs)
            }
            LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            } => {
                self.put(b"for ((");
                self.clause(*init);
                self.put(b"; ");
                self.clause(*cond);
                self.put(b"; ");
                self.clause(*step);
                self.put(b"))");
                (*body, redirs)
            }
            LoopStmt::Repeat {
                count,
                body,
                redirs,
            } => {
                self.put(b"repeat ");
                self.word(*count);
                self.put(b";");
                (*body, redirs)
            }
        };
        self.line(b"do\n");
        self.body(body);
        self.semicolon();
        self.line(b"done");
        self.redirs(redirs);
    }

    /// Prints a clause of `for ((...))`. One that is missing is true.
    fn clause(&mut self, expr: Option<ArithId>) {
        match expr {
            Some(expr) => self.arith(expr),
            None => self.put(b"1"),
        }
    }

    /// Prints an expression with the blanks around it.
    fn arith_source(&mut self, id: ArithId) {
        let unit = self.buf.unit;
        match unit
            .arith(id)
            .and_then(|(_, span)| unit.source_slice(*span))
        {
            Some(text) if !text.is_empty() => self.put(text),
            _ => self.arith(id),
        }
    }
}
