//! The parser for the commands of Zsh.

mod declare;

use osh_core::{Interner, SmallBytes, SourceId, Span};
use osh_frontend::grammar::{AssignGrammar, ClauseGrammar, Grammar, Lookahead, RedirGrammar};
use osh_frontend::token::{Token, TokenKind};
use osh_frontend::{Diagnostic, HereDocQueue, ShellInput, SourceCursor, SyntaxView};
use osh_hir::{AssignScope, HirUnit, SimpleCmd, Stmt, StmtId, TimeFormat};

use crate::lexer::Lexer;
use crate::word::{WordCtx, Zsh};
use declare::Declaration;

/// A recursive-descent parser that adds what it parses to a [`HirUnit`].
pub(crate) struct ZshParser<'src, 'view, 'b, 'c> {
    pub(crate) lexer: Lexer<'src, 'view, 'c>,
    pub(crate) interner: &'b mut Interner,
    pub(crate) unit: &'b mut HirUnit,
    pub(crate) if_depth: usize,
    pub(crate) loop_depth: usize,
    heredocs: HereDocQueue,
    lookahead: Lookahead,
}

impl<'src, 'view, 'c> Grammar<'src, 'view, 'c> for ZshParser<'src, 'view, '_, 'c> {
    type Syntax = Zsh;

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
        let ctx = WordCtx::new(input.source_id(), &input.view, self.interner, self.unit);
        (input, ctx)
    }

    fn lex(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        self.lexer.next_token(cmd_pos)
    }

    fn parse_pipeline(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.peek(true)?.span;
        let (mut timed, mut negated, mut has_bang) = (None, false, false);
        loop {
            if timed.is_none() && self.peek(true)?.is_keyword(b"time") {
                timed = Some(TimeFormat::Configured);
            } else if self.peek(true)?.is_keyword(b"!") {
                negated = !negated;
                has_bang = true;
            } else {
                break;
            }
            self.next_tok(true)?;
        }
        if has_bang && self.is_at_command_end()? {
            let stmt = self.make_standalone_bang(negated, start);
            return self.finish_pipeline(stmt, start, false, timed);
        }
        let first = self.parse_command()?;
        self.finish_pipeline(first, start, negated, timed)
    }

    fn parse_command(&mut self) -> Result<StmtId, Diagnostic> {
        let token = self.peek(true)?;
        match token.kind {
            TokenKind::ArithCmd(_) => return self.parse_arith_cmd(),
            TokenKind::LParen => return self.parse_subshell_or_anon_func(),
            _ => {}
        }
        match token.unquoted_word() {
            Some(b"{" | b"{}") => self.parse_brace_or_try_always(),
            Some(b"[[") => self.parse_cond_cmd(),
            Some(b"if") => self.parse_if(),
            Some(b"while") => self.parse_while_until(false),
            Some(b"until") => self.parse_while_until(true),
            Some(b"for") => self.parse_for_or_select(false),
            Some(b"foreach") => self.parse_foreach(),
            Some(b"select") => self.parse_for_or_select(true),
            Some(b"repeat") => self.parse_repeat(),
            Some(b"case") => self.parse_case(),
            Some(b"function") => self.parse_function_kw(),
            Some(b"coproc") => self.parse_coproc(),
            Some(b"end") => Err(error_near(token)),
            _ => self.parse_simple_or_funcdef(),
        }
    }
}

impl<'src, 'view, 'b, 'c> ZshParser<'src, 'view, 'b, 'c> {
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
            if_depth: 0,
            loop_depth: 0,
            heredocs: HereDocQueue::new(),
            lookahead: None,
        }
    }

    /// Returns `true` if what is next cannot start a command, so a `!` before it stands alone.
    fn is_at_command_end(&mut self) -> Result<bool, Diagnostic> {
        let in_braces = self.lexer.brace_depth > 0;
        let token = self.peek(true)?;
        Ok(match token.unquoted_word() {
            Some(b"}") => in_braces,
            Some(word) => is_closing_keyword(word),
            None => {
                token.kind.ends_case_clause()
                    || matches!(
                        token.kind,
                        TokenKind::Semi
                            | TokenKind::Newline
                            | TokenKind::Eof
                            | TokenKind::AndIf
                            | TokenKind::OrIf
                            | TokenKind::Amp
                            | TokenKind::AmpBang
                            | TokenKind::AmpPipe
                            | TokenKind::RParen
                    )
            }
        })
    }

    pub(crate) fn make_standalone_bang(&mut self, negated: bool, span: Span) -> osh_hir::StmtId {
        let val = i64::from(!negated);
        let aid = self.unit.alloc_arith(osh_hir::ArithExpr::Int(val), span);
        self.unit.alloc_stmt(
            osh_hir::Stmt::ArithCmd {
                expr: aid,
                redirs: smallvec::SmallVec::new(),
            },
            span,
        )
    }

    fn parse_simple_or_funcdef(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.peek(true)?.span;
        let mut command = SimpleCmd::default();
        let mut declaration: Option<Declaration> = None;
        let mut next_can_be_alias = false;
        let mut name_alias: Option<SmallBytes> = None;
        loop {
            let is_first = command.args.is_empty();
            self.lexer.in_declaration = declaration.is_some();
            self.lexer.after_blank_alias = next_can_be_alias;
            if let Some(redir) = self.parse_redir(is_first)? {
                command.redirs.push(redir);
                continue;
            }
            let ignores_braces = self.lexer.input.view.options.ignore_braces;
            let in_braces = self.lexer.brace_depth > 0 && (!ignores_braces || is_first);
            let token = self.peek(is_first)?;
            if in_braces && token.is_keyword(b"}") {
                break;
            }
            let is_func_def = token.kind == TokenKind::LParen
                && command.assigns.is_empty()
                && command.redirs.is_empty()
                && !is_first
                && declaration.as_ref().is_none_or(|d| d.arrays.is_empty());
            if is_func_def {
                let paren = self.next_tok(false)?;
                self.expect_func_paren()?;
                if let Some(alias) = name_alias
                    && !paren.from_alias
                    && !self.lexer.input.view.options.alias_func_def
                {
                    let alias = String::from_utf8_lossy(alias.as_bytes()).into_owned();
                    let message = format!(
                        "defining function based on alias `{alias}'\nosh: parse error near `()'"
                    );
                    return Err(Diagnostic::new(start, message));
                }
                return self.finish_func_def(command.args.into_iter().collect(), false, start);
            }
            if !matches!(token.kind, TokenKind::Word(_)) {
                break;
            }
            let token = self.next_tok(is_first)?;
            let TokenKind::Word(raw) = &token.kind else {
                break;
            };
            let (raw, span) = (raw.as_bytes(), token.span);
            if token.from_alias {
                name_alias.clone_from(&self.lexer.last_alias_name);
            }
            next_can_be_alias = token.alias_allows_next;
            if is_first {
                if let Some(assignment) = self.parse_assignment(raw, span)? {
                    command.assigns.push(assignment);
                    continue;
                }
                let is_disabled = self.lexer.input.view.aliases.is_resword_disabled(raw);
                if !token.quoted && !is_disabled {
                    let is_bare = command.assigns.is_empty() && command.redirs.is_empty();
                    if is_bare && (is_closing_keyword(raw) || matches!(raw, b"}" | b"end")) {
                        return Err(error_near(&token));
                    }
                    declaration = Declaration::of_builtin(raw);
                }
            } else if let Some(declaration) = &mut declaration
                && !declaration.is_option(raw, token.quoted)
            {
                let scope = declaration.scope;
                if let Some(array) = self.parse_array_assignment(raw, span, scope)? {
                    declaration.arrays.push(array);
                    continue;
                }
                declaration.has_scalars = true;
                if let Some(word) = self.parse_assignment_arg(raw, span)? {
                    command.args.push(word);
                    continue;
                }
            }
            command.args.push(self.alloc_word(raw, span)?);
        }
        self.lexer.in_declaration = false;
        self.lexer.after_blank_alias = false;

        if let Some(declaration) = declaration
            && !declaration.arrays.is_empty()
        {
            return Ok(self.finish_declaration(declaration, command, start));
        }
        if command == SimpleCmd::default() {
            let bad = self.next_tok(false)?;
            if bad.kind == TokenKind::Eof {
                return Err(Diagnostic::new(bad.span, "expected command"));
            }
            return Err(error_near(&bad));
        }
        if !command.args.is_empty() {
            for assignment in &mut command.assigns {
                assignment.scope = AssignScope::EnvPrefix;
            }
        }
        Ok(self.unit.alloc_stmt(Stmt::Simple(command), start))
    }
}

/// Returns `true` for reserved words that end a part of a compound command.
fn is_closing_keyword(word: &[u8]) -> bool {
    matches!(
        word,
        b"then" | b"elif" | b"else" | b"fi" | b"do" | b"done" | b"esac"
    )
}

/// Returns the error that Zsh reports for a token that cannot be here.
pub(crate) fn error_near(token: &Token) -> Diagnostic {
    Diagnostic::new(
        token.span,
        format!("parse error near `{}'", token.display()),
    )
}

/// Parses the code of a substitution into `unit`.
pub(crate) fn parse_nested_stmt(
    source: &[u8],
    source_id: SourceId,
    view: &SyntaxView<'_>,
    interner: &mut Interner,
    unit: &mut HirUnit,
) -> Result<StmtId, Diagnostic> {
    let mut cursor = SourceCursor::new(source_id, source);
    let mut parser = ZshParser::new(&mut cursor, *view, interner, unit);
    let list = parser.parse_commands(|token| token.kind == TokenKind::Eof)?;
    parser.drain_heredocs()?;
    Ok(list)
}
