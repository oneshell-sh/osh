//! The grammar of `[[ ... ]]`, which Bash and Zsh share.

use osh_core::{SmallBytes, Span};
use osh_hir::{CondExpr, CondId, WordId};

use crate::context::{Diagnostic, DiagnosticDetail};
use crate::input::ShellInput;
use crate::scan::{Scanner, is_valid_ident};
use crate::token::{Token, TokenKind};
use crate::word::{
    WordCtx, WordSyntax, parse_cond_word, parse_word_expr, parse_word_no_glob, unexpected,
};

/// Parses a conditional expression after its `[[`, which is at `start`, up to its `]]`.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if the expression is malformed.
pub fn parse_cond_expr<S: WordSyntax>(
    input: &mut ShellInput<'_, '_, '_>,
    ctx: &mut WordCtx<'_, '_, S>,
    start: Span,
) -> Result<CondId, Diagnostic> {
    let mut parser = CondParser {
        input,
        ctx,
        peeked: None,
        start,
    };
    let expr = parser.parse_or()?;
    let end = parser.next(false)?;
    if end.is_keyword(b"]]") {
        Ok(expr)
    } else if !S::ZSH {
        let is_eof = end.kind == TokenKind::Eof;
        let message = if is_eof {
            "unexpected EOF while looking for `]]'".to_owned()
        } else {
            format!(
                "syntax error in conditional expression: unexpected token `{}'",
                end.display()
            )
        };
        let detail = DiagnosticDetail::Cond {
            message: message.clone(),
            near: (!is_eof).then(|| SmallBytes::from(end.display().as_bytes())),
            open_offset: is_eof.then_some(start.start),
        };
        let diag = if is_eof {
            Diagnostic::at_end(end.span, message)
        } else {
            Diagnostic::new(end.span, message)
        };
        Err(diag.with_detail(detail))
    } else {
        let message = "expected ']]' closing conditional expression";
        Err(unexpected::<S>(&end, message))
    }
}

struct CondParser<'p, 'src, 'view, 'c, 'ctx, 'b, S> {
    input: &'p mut ShellInput<'src, 'view, 'c>,
    ctx: &'p mut WordCtx<'ctx, 'b, S>,
    peeked: Option<Token>,
    start: Span,
}

impl<S: WordSyntax> CondParser<'_, '_, '_, '_, '_, '_, S> {
    fn next(&mut self, in_pattern: bool) -> Result<Token, Diagnostic> {
        match self.peeked.take() {
            Some(token) => Ok(token),
            None => self.input.scan_cond_token(in_pattern),
        }
    }

    fn peek(&mut self) -> Result<&Token, Diagnostic> {
        let token = self.next(false)?;
        Ok(self.peeked.insert(token))
    }

    fn parse_or(&mut self) -> Result<CondId, Diagnostic> {
        let mut lhs = self.parse_and()?;
        while self.peek()?.kind == TokenKind::OrIf {
            let op = self.next(false)?;
            let rhs = self.parse_and()?;
            lhs = self.ctx.unit.alloc_cond(CondExpr::Or(lhs, rhs), op.span);
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<CondId, Diagnostic> {
        let mut lhs = self.parse_not()?;
        while self.peek()?.kind == TokenKind::AndIf {
            let op = self.next(false)?;
            let rhs = self.parse_not()?;
            lhs = self.ctx.unit.alloc_cond(CondExpr::And(lhs, rhs), op.span);
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<CondId, Diagnostic> {
        if !self.peek()?.is_keyword(b"!") {
            return self.parse_primary();
        }
        let bang = self.next(false)?;
        let inner = self.parse_not()?;
        Ok(self.ctx.unit.alloc_cond(CondExpr::Not(inner), bang.span))
    }

    fn parse_primary(&mut self) -> Result<CondId, Diagnostic> {
        let token = self.next(false)?;
        let word = match &token.kind {
            TokenKind::Word(word) => word.clone(),
            TokenKind::LParen => {
                let inner = self.parse_or()?;
                let close = self.next(false)?;
                if close.kind != TokenKind::RParen {
                    if !S::ZSH {
                        let is_eof = close.kind == TokenKind::Eof;
                        let tok = if is_eof {
                            std::borrow::Cow::Borrowed("EOF")
                        } else {
                            close.display()
                        };
                        let message = format!("unexpected token `{tok}', expected `)'");
                        let detail = DiagnosticDetail::Cond {
                            message: message.clone(),
                            near: (!is_eof).then(|| SmallBytes::from(tok.as_bytes())),
                            open_offset: (is_eof).then_some(self.start.start),
                        };
                        let diag = if is_eof {
                            Diagnostic::at_end(close.span, message)
                        } else {
                            Diagnostic::new(close.span, message)
                        };
                        return Err(diag.with_detail(detail));
                    }
                    let message = "expected ')' in conditional expression";
                    return Err(unexpected::<S>(&close, message));
                }
                return Ok(inner);
            }
            TokenKind::Eof => {
                let message = "unterminated '[[' conditional expression";
                let span = if S::ZSH { token.span } else { self.start };
                return Err(Diagnostic::at_end(span, message));
            }
            _ => {
                if !S::ZSH {
                    let tok = token.display();
                    let message = format!("unexpected token `{tok}' in conditional command");
                    let detail = DiagnosticDetail::Cond {
                        message: message.clone(),
                        near: Some(SmallBytes::from(tok.as_bytes())),
                        open_offset: None,
                    };
                    return Err(Diagnostic::new(token.span, message).with_detail(detail));
                }
                let message = "unexpected token in conditional expression";
                return Err(unexpected::<S>(&token, message));
            }
        };
        if token.is_keyword(b"]]") {
            let message = "empty or incomplete conditional expression before ']]'";
            return Err(unexpected::<S>(&token, message));
        }
        if S::ZSH && !token.quoted && is_completion_op(word.as_bytes()) {
            return self.parse_completion_test(word, token.span);
        }
        let next = self.peek()?;
        let is_unary_tok = !token.quoted && is_unary_op(word.as_bytes());
        let is_binary =
            (!is_unary_tok || S::ZSH) && next.unquoted_word().is_some_and(is_binary_op::<S>);
        let has_operand = matches!(next.kind, TokenKind::Word(_)) && !next.is_keyword(b"]]");
        let is_unary = !token.quoted
            && !is_binary
            && (is_unary_tok || (S::ZSH && has_operand && is_module_op(word.as_bytes())));
        if is_unary {
            let names_param = matches!(word.as_bytes(), b"-v" | b"-R");
            let message = "expected operand after unary conditional operator";
            let arg = self.parse_operand(false, names_param, true, message)?;
            if S::ZSH && is_module_op(word.as_bytes()) && !self.is_at_term_end() {
                let second = self.peek()?;
                if matches!(second.kind, TokenKind::Word(_)) && !second.is_keyword(b"]]") {
                    let rhs = self.parse_operand(false, false, false, message)?;
                    let expr = CondExpr::Binary {
                        op: word,
                        lhs: arg,
                        rhs,
                    };
                    return Ok(self.ctx.unit.alloc_cond(expr, token.span));
                }
            }
            let expr = CondExpr::Unary { op: word, arg };
            return Ok(self.ctx.unit.alloc_cond(expr, token.span));
        }
        let lhs = self.alloc_word(&word, token.span, false)?;
        if !is_binary {
            if !S::ZSH {
                let next = self.peek()?;
                if !next.is_keyword(b"]]")
                    && !matches!(
                        next.kind,
                        TokenKind::AndIf | TokenKind::OrIf | TokenKind::RParen | TokenKind::Eof
                    )
                {
                    let tok = next.display();
                    let message =
                        format!("unexpected token `{tok}', conditional binary operator expected");
                    let detail = DiagnosticDetail::Cond {
                        message: message.clone(),
                        near: Some(SmallBytes::from(tok.as_bytes())),
                        open_offset: None,
                    };
                    return Err(Diagnostic::new(next.span, message).with_detail(detail));
                }
            }
            let expr = CondExpr::WordNonEmpty(lhs);
            return Ok(self.ctx.unit.alloc_cond(expr, token.span));
        }
        let op = self.next(false)?;
        let TokenKind::Word(text) = op.kind else {
            return Err(unexpected::<S>(&op, "expected binary operator"));
        };
        let takes_pattern = match text.as_bytes() {
            b"=~" | b"==" | b"=" | b"!=" => true,
            b"<" | b">" | b"-nt" | b"-ot" | b"-ef" => false,
            _ => S::ZSH,
        };
        let message = "expected right-hand operand in conditional expression";
        let rhs = self.parse_operand(takes_pattern, false, false, message)?;
        let expr = CondExpr::Binary { op: text, lhs, rhs };
        Ok(self.ctx.unit.alloc_cond(expr, op.span))
    }

    /// Parses the tests of completion widgets: `-prefix [count] pattern`.
    fn parse_completion_test(&mut self, op: SmallBytes, span: Span) -> Result<CondId, Diagnostic> {
        let message = "expected operand after unary conditional operator";
        let first = self.next(true)?;
        let TokenKind::Word(text) = &first.kind else {
            return Err(unexpected::<S>(&first, message));
        };
        let arg = self.alloc_word(text, first.span, false)?;
        let is_count = !first.quoted && text.as_bytes().iter().all(u8::is_ascii_digit);
        let expr = if is_count && !self.is_at_term_end() {
            CondExpr::Binary {
                op,
                lhs: arg,
                rhs: self.parse_operand(true, false, false, message)?,
            }
        } else {
            CondExpr::Unary { op, arg }
        };
        Ok(self.ctx.unit.alloc_cond(expr, span))
    }

    fn is_at_term_end(&mut self) -> bool {
        self.input.is_keyword_ahead(b"]]")
            || matches!(
                self.input.peek_raw(),
                None | Some(b')' | b'&' | b'|' | b';')
            )
    }

    fn parse_operand(
        &mut self,
        is_pattern: bool,
        names_param: bool,
        is_unary: bool,
        message: &'static str,
    ) -> Result<WordId, Diagnostic> {
        let token = self.next(is_pattern)?;
        match &token.kind {
            TokenKind::Word(text)
                if !token.is_keyword(b"]]")
                    && (S::ZSH || token.quoted || !matches!(text.as_bytes(), b"<" | b">")) =>
            {
                if names_param {
                    let word = parse_word_no_glob(text.as_bytes(), token.span, self.ctx)?;
                    return Ok(self.ctx.add_word(word, text.as_bytes(), token.span));
                }
                self.alloc_word(text, token.span, is_pattern)
            }
            _ => {
                if !S::ZSH && token.kind != TokenKind::Eof && !token.is_keyword(b"]]") {
                    let tok = token.display();
                    let kind = if is_unary { "unary" } else { "binary" };
                    let message =
                        format!("unexpected argument `{tok}' to conditional {kind} operator");
                    let detail = DiagnosticDetail::Cond {
                        message: message.clone(),
                        near: Some(SmallBytes::from(tok.as_bytes())),
                        open_offset: None,
                    };
                    return Err(Diagnostic::new(token.span, message).with_detail(detail));
                }
                Err(unexpected::<S>(&token, message))
            }
        }
    }

    fn alloc_word(
        &mut self,
        text: &SmallBytes,
        span: Span,
        is_pattern: bool,
    ) -> Result<WordId, Diagnostic> {
        let word = if S::ZSH {
            parse_word_expr(text.as_bytes(), span, self.ctx)?
        } else if !is_pattern && is_subscript_word(text.as_bytes()) {
            parse_word_no_glob(text.as_bytes(), span, self.ctx)?
        } else {
            parse_cond_word(text.as_bytes(), span, self.ctx)?
        };
        Ok(self.ctx.add_word(word, text.as_bytes(), span))
    }
}

fn is_subscript_word(raw: &[u8]) -> bool {
    let Some(open) = raw.iter().position(|&b| b == b'[') else {
        return false;
    };
    is_valid_ident(&raw[..open])
        && Scanner::BASH.find_matching_bracket(raw, open) == Some(raw.len() - 1)
}

fn is_unary_op(op: &[u8]) -> bool {
    matches!(op, [b'-', letter] if b"abcdefghknoprstuvwxzGLNORS".contains(letter))
}

fn is_binary_op<S: WordSyntax>(op: &[u8]) -> bool {
    matches!(
        op,
        b"=="
            | b"="
            | b"!="
            | b"=~"
            | b"<"
            | b">"
            | b"-eq"
            | b"-ne"
            | b"-lt"
            | b"-le"
            | b"-gt"
            | b"-ge"
            | b"-nt"
            | b"-ot"
            | b"-ef"
    ) || (S::ZSH && is_module_op(op))
}

fn is_completion_op(op: &[u8]) -> bool {
    matches!(
        op,
        b"-prefix" | b"-suffix" | b"-iprefix" | b"-isuffix" | b"-after"
    )
}

/// Returns `true` for what can be an operator of a Zsh module, such as `-regex-match`.
fn is_module_op(op: &[u8]) -> bool {
    matches!(op, [b'-', first, rest @ ..] if first.is_ascii_alphabetic()
        && rest.iter().all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
}
