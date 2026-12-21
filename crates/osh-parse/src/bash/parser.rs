//! The parser for the commands of Bash and POSIX shells.

use crate::grammar::{AssignGrammar, ClauseGrammar, Grammar, Lookahead, RedirGrammar};
use crate::token::{Token, TokenKind};
use crate::{Diagnostic, HereDocQueue, ShellInput, SourceCursor, SourceText, SyntaxView};
use osh_core::{Interner, Span};
use osh_hir::{
    AssignScope, Assignment, DeclCmd, DeclOperand, HirUnit, SimpleCmd, Stmt, StmtId, TimeFormat,
    WordId,
};
use smallvec::{SmallVec, smallvec};

use crate::bash::lexer::Lexer;
use crate::bash::word::{Bash, WordCtx};

/// Nesting beyond this is reported instead of overflowing the stack.
const MAX_PARSE_NESTING: u16 = 256;
/// Caps recursive `parse_nested_stmt` (`$(...)` / `` `...` `` / `<(...)`) below debug stack limits
/// while staying above runtime `MAX_CMDSUBST_DEPTH` (128).
const MAX_CMDSUBST_PARSE_DEPTH: u16 = 156;

thread_local! {
    static CMDSUBST_PARSE_DEPTH: std::cell::Cell<u16> = const { std::cell::Cell::new(0) };
}

struct CmdSubstDepthGuard;

impl CmdSubstDepthGuard {
    fn enter() -> Option<Self> {
        CMDSUBST_PARSE_DEPTH.with(|depth| {
            let cur = depth.get();
            if cur >= MAX_CMDSUBST_PARSE_DEPTH {
                return None;
            }
            depth.set(cur + 1);
            Some(Self)
        })
    }
}

impl Drop for CmdSubstDepthGuard {
    fn drop(&mut self) {
        CMDSUBST_PARSE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// A recursive-descent parser that adds what it parses to a [`HirUnit`].
pub(crate) struct BashParser<'src, 'view, 'b, 'c> {
    pub(crate) lexer: Lexer<'src, 'view, 'c>,
    pub(crate) interner: &'b mut Interner,
    pub(crate) unit: &'b mut HirUnit,
    parse_depth: u16,
    heredocs: HereDocQueue,
    lookahead: Lookahead,
}

impl<'src, 'view, 'c> Grammar<'src, 'view, 'c> for BashParser<'src, 'view, '_, 'c> {
    type Syntax = Bash;

    fn input(&mut self) -> &mut ShellInput<'src, 'view, 'c> {
        &mut self.lexer.input
    }

    fn unit(&mut self) -> &mut HirUnit {
        self.unit
    }

    fn heredocs(&mut self) -> &mut HereDocQueue {
        &mut self.heredocs
    }

    fn lookahead(&mut self) -> &mut Lookahead {
        &mut self.lookahead
    }

    fn word_ctx(&mut self) -> WordCtx<'view, '_> {
        self.input_and_ctx().1
    }

    fn input_and_ctx(&mut self) -> (&mut ShellInput<'src, 'view, 'c>, WordCtx<'view, '_>) {
        let input = &mut self.lexer.input;
        let ctx = WordCtx::with_heredocs(
            input.source(),
            &input.view,
            self.interner,
            self.unit,
            &mut self.heredocs,
        );
        (input, ctx)
    }

    fn lex(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        self.lexer.next_token(cmd_pos)
    }

    fn parse_pipeline(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.peek(true)?.span;
        let (mut timed, mut negated, mut saw_prefix) = (None, false, false);
        loop {
            if self.is_bash() && self.peek(true)?.is_keyword(b"time") {
                self.next_tok(true)?;
                saw_prefix = true;
                timed = Some(TimeFormat::Configured);
                for option in [&b"-p"[..], b"--"] {
                    if self.input().is_keyword_ahead(option) {
                        self.next_tok(false)?;
                        timed = Some(TimeFormat::Posix);
                    }
                }
            } else if self.peek(true)?.is_keyword(b"!") {
                self.next_tok(true)?;
                saw_prefix = true;
                negated = !negated;
            } else {
                break;
            }
        }
        // `!` and `time` may stand alone.
        let is_empty = saw_prefix
            && matches!(
                self.peek(true)?.kind,
                TokenKind::Newline | TokenKind::Semi | TokenKind::Amp | TokenKind::Eof
            );
        let first = if is_empty {
            self.unit
                .alloc_stmt(Stmt::Simple(SimpleCmd::default()), start)
        } else {
            self.parse_command()?
        };
        self.finish_pipeline(first, start, negated, timed)
    }

    fn parse_command(&mut self) -> Result<StmtId, Diagnostic> {
        if self.parse_depth >= MAX_PARSE_NESTING {
            let span = self.peek(true)?.span;
            return Err(Diagnostic::new(span, "maximum nesting depth exceeded"));
        }
        self.parse_depth += 1;
        let res = self.parse_command_inner();
        self.parse_depth -= 1;
        res
    }
}

impl<'src, 'view, 'b, 'c> BashParser<'src, 'view, 'b, 'c> {
    fn parse_command_inner(&mut self) -> Result<StmtId, Diagnostic> {
        let is_bash = self.is_bash();
        let token = self.peek(true)?;
        match token.kind {
            TokenKind::LParen => {
                let start = self.next_tok(true)?.span;
                return self.finish_subshell(start);
            }
            TokenKind::ArithCmd(_) => return self.parse_arith_cmd(),
            _ => {}
        }
        match token.unquoted_word() {
            Some(b"if") => self.parse_if(),
            Some(b"while") => self.parse_while_until(false),
            Some(b"until") => self.parse_while_until(true),
            Some(b"for") => self.parse_for(),
            Some(b"case") => self.parse_case(),
            Some(b"{") => self.parse_brace_group(),
            Some(b"select") if is_bash => self.parse_select(),
            Some(b"function") if is_bash => self.parse_function_kw(),
            Some(b"coproc") if is_bash => self.parse_coproc(),
            Some(b"[[") if is_bash => self.parse_cond_cmd(),
            Some(
                b"then" | b"elif" | b"else" | b"fi" | b"do" | b"done" | b"esac" | b"in" | b"}",
            ) => {
                let message = "reserved word where a command starts";
                Err(Diagnostic::new(token.span, message))
            }
            _ => self.parse_simple_or_funcdef(),
        }
    }

    pub(crate) fn new(
        cursor: &'c mut SourceCursor<'src>,
        view: SyntaxView<'view>,
        interner: &'b mut Interner,
        unit: &'b mut HirUnit,
    ) -> Self {
        Self {
            lexer: Lexer::new(cursor, view),
            interner,
            unit,
            parse_depth: 0,
            heredocs: HereDocQueue::new(),
            lookahead: None,
        }
    }

    pub(crate) fn is_bash(&self) -> bool {
        self.lexer.is_bash()
    }

    fn parse_simple_or_funcdef(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.peek(true)?.span;
        let mut command = SimpleCmd::default();
        let mut declaration: Option<Declaration> = None;
        let mut accepts_paren_assign = false;
        loop {
            let cmd_pos = command.args.is_empty();
            if let Some(redir) = self.parse_redir(cmd_pos)? {
                command.redirs.push(redir);
                continue;
            }
            if !matches!(self.peek(cmd_pos)?.kind, TokenKind::Word(_)) {
                break;
            }
            let token = self.next_tok(cmd_pos)?;
            let TokenKind::Word(raw) = &token.kind else {
                break;
            };
            let (raw, span) = (raw.as_bytes(), token.span);
            if cmd_pos {
                if !token.quoted
                    && self.is_bash()
                    && self.input().peek_raw() == Some(b'(')
                    && crate::bash::lexer::ends_with_assign_op(raw)
                    && !self.input().is_complete_array_literal_ahead()
                {
                    let mut full_raw = raw.to_vec();
                    let mark = self.input().mark_start();
                    self.lexer.scan_paren_suffix(&mut full_raw, mark)?;
                    let full_span = Span::new(
                        span.source,
                        span.start,
                        self.input().current_span().end.max(span.end),
                    );
                    if let Some(assignment) = self.parse_assignment(&full_raw, full_span)? {
                        command.assigns.push(assignment);
                        continue;
                    }
                    let word = self.alloc_word(&full_raw, full_span)?;
                    command.args.push(word);
                    continue;
                }
                if let Some(assignment) = self.parse_assignment(raw, span)? {
                    command.assigns.push(assignment);
                    continue;
                }
            }
            let is_first = cmd_pos && command.assigns.is_empty() && command.redirs.is_empty();
            if is_first && (self.is_bash() || !token.quoted) && self.input().is_text_ahead(b"(") {
                self.next_tok(false)?;
                self.expect_func_paren()?;
                let name = if self.is_bash() && !token.from_alias {
                    let raw_name = self
                        .input()
                        .source()
                        .locate(span)
                        .map_or(raw, |(_, src)| src);
                    let word = osh_hir::WordExpr::literal(raw_name, true);
                    self.unit.alloc_word(word, span)
                } else {
                    self.alloc_word(raw, span)?
                };
                return self.finish_func_def(smallvec![name], false, start);
            }
            if cmd_pos {
                declaration = (!token.quoted)
                    .then(|| Declaration::of_builtin(raw))
                    .flatten();
                accepts_paren_assign =
                    !token.quoted && self.is_bash() && matches!(raw, b"eval" | b"let");
            } else if let Some(declaration) = &mut declaration
                && !declaration.is_option(raw)
            {
                let scope = declaration.scope;
                let operand = if let Some(array) = self.parse_array_assignment(raw, span, scope)? {
                    declaration.has_array = true;
                    DeclOperand::Array(array)
                } else if !token.quoted
                    && self.is_bash()
                    && self.input().peek_raw() == Some(b'(')
                    && crate::bash::lexer::ends_with_assign_op(raw)
                {
                    let mut full_raw = raw.to_vec();
                    let mark = self.input().mark_start();
                    self.lexer.scan_paren_suffix(&mut full_raw, mark)?;
                    let full_span = Span::new(
                        span.source,
                        span.start,
                        self.input().current_span().end.max(span.end),
                    );
                    let word = match self.parse_assignment_arg(&full_raw, full_span)? {
                        Some(w) => w,
                        None => self.alloc_word(&full_raw, full_span)?,
                    };
                    DeclOperand::Word(word)
                } else if let Some(word) = self.parse_assignment_arg(raw, span)? {
                    DeclOperand::Word(word)
                } else {
                    DeclOperand::Word(self.alloc_word(raw, span)?)
                };
                declaration.operands.push(operand);
                continue;
            } else if accepts_paren_assign
                && !token.quoted
                && self.input().peek_raw() == Some(b'(')
                && crate::bash::lexer::ends_with_assign_op(raw)
            {
                let mut full_raw = raw.to_vec();
                let mark = self.input().mark_start();
                self.lexer.scan_paren_suffix(&mut full_raw, mark)?;
                let full_span = Span::new(
                    span.source,
                    span.start,
                    self.input().current_span().end.max(span.end),
                );
                let word = match self.parse_assignment_arg(&full_raw, full_span)? {
                    Some(w) => w,
                    None => self.alloc_word(&full_raw, full_span)?,
                };
                command.args.push(word);
                continue;
            }
            command.args.push(self.alloc_word(raw, span)?);
        }

        if command == SimpleCmd::default() {
            let bad = self.next_tok(true)?;
            return Err(if bad.kind == TokenKind::Eof {
                Diagnostic::at_end(bad.span, "unexpected end of file")
            } else {
                Diagnostic::new(bad.span, "unexpected token")
            });
        }
        if !command.args.is_empty() {
            for assignment in &mut command.assigns {
                assignment.scope = AssignScope::EnvPrefix;
            }
        }
        let stmt = match declaration {
            Some(declaration) if declaration.has_array => Stmt::DeclCmd(Box::new(DeclCmd {
                assigns: command.assigns,
                header: command.args,
                operands: declaration.operands,
                redirs: command.redirs,
            })),
            declaration => {
                let operands = declaration.map(|d| d.operands).unwrap_or_default();
                command
                    .args
                    .extend(operands.into_iter().filter_map(as_word));
                Stmt::Simple(command)
            }
        };
        Ok(self.unit.alloc_stmt(stmt, start))
    }
}

fn as_word(operand: DeclOperand) -> Option<WordId> {
    match operand {
        DeclOperand::Word(word) => Some(word),
        DeclOperand::Array(Assignment { .. }) => None,
    }
}

/// The arguments of a builtin such as `declare`, which can be array literals.
struct Declaration {
    scope: AssignScope,
    options_ended: bool,
    has_array: bool,
    operands: SmallVec<[DeclOperand; 4]>,
}

impl Declaration {
    fn of_builtin(name: &[u8]) -> Option<Self> {
        let scope = match name {
            b"declare" | b"typeset" => AssignScope::Default,
            b"local" => AssignScope::Local,
            b"export" => AssignScope::Export,
            b"readonly" => AssignScope::Readonly,
            _ => return None,
        };
        Some(Self {
            scope,
            options_ended: false,
            has_array: false,
            operands: SmallVec::new(),
        })
    }

    /// Returns `true` if `arg` is an option, and applies it to the scope.
    fn is_option(&mut self, arg: &[u8]) -> bool {
        let is_option = !self.options_ended
            && matches!(arg, [b'-' | b'+', letters @ ..]
                if !letters.is_empty() && letters.iter().all(u8::is_ascii_alphabetic));
        let ends_options = !self.options_ended && arg == b"--";
        self.options_ended |= !is_option;
        if is_option && arg[0] == b'-' {
            for letter in &arg[1..] {
                match letter {
                    b'A' => self.scope = AssignScope::Assoc,
                    b'a' => self.scope = AssignScope::Array,
                    b'g' => self.scope = AssignScope::Global,
                    _ => {}
                }
            }
        }
        is_option || ends_options
    }
}

/// Parses the code of a substitution into `unit`.
pub(crate) fn parse_nested_stmt(
    source: SourceText<'_>,
    view: &SyntaxView<'_>,
    interner: &mut Interner,
    unit: &mut HirUnit,
    outer_heredocs: Option<&mut HereDocQueue>,
) -> Result<StmtId, Diagnostic> {
    let mut cursor = SourceCursor::of(source);
    let mut parser = BashParser::new(&mut cursor, *view, interner, unit);
    let Some(_guard) = CmdSubstDepthGuard::enter() else {
        return Err(Diagnostic::new(
            parser.input().current_span(),
            "maximum nesting depth exceeded",
        ));
    };
    let list = parser.parse_commands(|token| token.kind == TokenKind::Eof)?;
    if let Some(outer) = outer_heredocs {
        while let Some(hd) = parser.heredocs.pop_front() {
            outer.push(hd);
        }
    } else {
        parser.drain_heredocs()?;
    }
    Ok(list)
}
