use osh_core::Span;
use osh_frontend::Diagnostic;
use osh_hir::{CondExpr, CondId};

use crate::lexer::{Lexer, Token, TokenKind};
use crate::word::{WordCtx, parse_word_expr, parse_word_no_glob};

/// Parses a `[[ ... ]]` conditional expression after the opening `[[` has been consumed.
///
/// # Errors
///
/// Returns [`Diagnostic`] if the conditional expression is malformed or missing `]]`.
pub(crate) fn parse_cond_expr(
    lexer: &mut Lexer<'_, '_, '_>,
    ctx: &mut WordCtx<'_, '_>,
    start_span: Span,
) -> Result<CondId, Diagnostic> {
    let mut p = CondParser {
        lexer,
        peeked: None,
        start_span,
    };
    let expr = p.parse_or(ctx)?;
    let end = p.next_tok(false)?;
    if !end.is_keyword(b"]]") {
        return Err(Diagnostic::new(
            end.span,
            "expected ']]' closing conditional expression",
        ));
    }
    Ok(expr)
}

struct CondParser<'src, 'view, 'c, 'l> {
    lexer: &'l mut Lexer<'src, 'view, 'c>,
    peeked: Option<Token>,
    start_span: Span,
}

impl CondParser<'_, '_, '_, '_> {
    fn next_tok(&mut self, allow_regex_parens: bool) -> Result<Token, Diagnostic> {
        if let Some(tok) = self.peeked.take() {
            return Ok(tok);
        }
        self.lexer.next_cond_token(allow_regex_parens)
    }

    fn peek_tok(&mut self) -> Result<&Token, Diagnostic> {
        if self.peeked.is_none() {
            self.peeked = Some(self.lexer.next_cond_token(false)?);
        }
        Ok(self.peeked.as_ref().expect("just filled"))
    }

    fn parse_or(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<CondId, Diagnostic> {
        let mut lhs = self.parse_and(ctx)?;
        while self.peek_tok()?.kind == TokenKind::OrIf {
            let op_tok = self.next_tok(false)?;
            let rhs = self.parse_and(ctx)?;
            lhs = ctx.unit.alloc_cond(CondExpr::Or(lhs, rhs), op_tok.span);
        }
        Ok(lhs)
    }

    fn parse_and(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<CondId, Diagnostic> {
        let mut lhs = self.parse_not(ctx)?;
        while self.peek_tok()?.kind == TokenKind::AndIf {
            let op_tok = self.next_tok(false)?;
            let rhs = self.parse_not(ctx)?;
            lhs = ctx.unit.alloc_cond(CondExpr::And(lhs, rhs), op_tok.span);
        }
        Ok(lhs)
    }

    fn parse_not(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<CondId, Diagnostic> {
        if self.peek_tok()?.is_keyword(b"!") {
            let bang = self.next_tok(false)?;
            let inner = self.parse_not(ctx)?;
            return Ok(ctx.unit.alloc_cond(CondExpr::Not(inner), bang.span));
        }
        self.parse_primary(ctx)
    }

    fn parse_primary(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<CondId, Diagnostic> {
        let tok = self.next_tok(false)?;
        match tok.kind {
            TokenKind::LParen => {
                let inner = self.parse_or(ctx)?;
                let close = self.next_tok(false)?;
                if close.kind != TokenKind::RParen {
                    return Err(Diagnostic::new(
                        close.span,
                        "expected ')' in conditional expression",
                    ));
                }
                Ok(inner)
            }
            TokenKind::Word(first_raw) => {
                if !tok.quoted && first_raw.as_bytes() == b"]]" {
                    return Err(Diagnostic::new(
                        tok.span,
                        "empty or incomplete conditional expression before ']]'",
                    ));
                }
                if !tok.quoted && is_pattern_unary_cond_op(first_raw.as_bytes()) {
                    let arg_tok = self.next_tok(true)?;
                    let TokenKind::Word(arg_raw) = arg_tok.kind else {
                        return Err(Diagnostic::new(
                            arg_tok.span,
                            "expected operand after unary conditional operator",
                        ));
                    };
                    let arg_word = parse_word_expr(arg_raw.as_bytes(), arg_tok.span, ctx)?;
                    let arg = ctx.unit.alloc_word(arg_word, arg_tok.span);
                    // Zsh completion tests `-prefix N pattern` / `-suffix N pattern` accept an
                    // optional numeric count before the pattern.
                    if !arg_tok.quoted
                        && !arg_raw.is_empty()
                        && arg_raw.as_bytes().iter().all(u8::is_ascii_digit)
                        && self.peeked.is_none()
                        && !self.next_ends_cond_term()
                    {
                        let pat_tok = self.next_tok(true)?;
                        let TokenKind::Word(pat_raw) = pat_tok.kind else {
                            return Err(Diagnostic::new(
                                pat_tok.span,
                                "expected pattern operand after count in conditional test",
                            ));
                        };
                        let pat_word = parse_word_expr(pat_raw.as_bytes(), pat_tok.span, ctx)?;
                        let pat = ctx.unit.alloc_word(pat_word, pat_tok.span);
                        return Ok(ctx.unit.alloc_cond(
                            CondExpr::Binary {
                                op: first_raw,
                                lhs: arg,
                                rhs: pat,
                            },
                            tok.span,
                        ));
                    }
                    return Ok(ctx
                        .unit
                        .alloc_cond(CondExpr::Unary { op: first_raw, arg }, tok.span));
                }
                let next_is_binary = self
                    .peek_tok()?
                    .unquoted_word()
                    .is_some_and(|w| is_binary_cond_op(w) || is_custom_cond_op(w));
                let next_is_term = is_cond_terminator(self.peek_tok()?);
                if !tok.quoted
                    && !next_is_binary
                    && (is_unary_cond_op(first_raw.as_bytes())
                        || (!next_is_term && is_custom_cond_op(first_raw.as_bytes())))
                {
                    let arg_tok = self.next_tok(false)?;
                    if arg_tok.is_keyword(b"]]") {
                        return Err(Diagnostic::new(
                            arg_tok.span,
                            "expected operand after unary conditional operator",
                        ));
                    }
                    let TokenKind::Word(arg_raw) = arg_tok.kind else {
                        return Err(Diagnostic::new(
                            arg_tok.span,
                            "expected operand after unary conditional operator",
                        ));
                    };
                    let arg_word = if first_raw.as_bytes() == b"-v" {
                        parse_word_no_glob(arg_raw.as_bytes(), arg_tok.span, ctx)?
                    } else {
                        parse_word_expr(arg_raw.as_bytes(), arg_tok.span, ctx)?
                    };
                    let arg = ctx.unit.alloc_word(arg_word, arg_tok.span);
                    return Ok(ctx
                        .unit
                        .alloc_cond(CondExpr::Unary { op: first_raw, arg }, tok.span));
                }
                let lhs_word = parse_word_expr(first_raw.as_bytes(), tok.span, ctx)?;
                let lhs = ctx.unit.alloc_word(lhs_word, tok.span);

                if next_is_binary {
                    let op_tok = self.next_tok(false)?;
                    let TokenKind::Word(op_bytes) = op_tok.kind else {
                        unreachable!("checked unquoted_word");
                    };
                    let allow_pattern_parens = matches!(
                        op_bytes.as_bytes(),
                        b"=~"
                            | b"=="
                            | b"="
                            | b"!="
                            | b"-pcre-match"
                            | b"-regex-match"
                            | b"-eq"
                            | b"-ne"
                            | b"-lt"
                            | b"-le"
                            | b"-gt"
                            | b"-ge"
                    );
                    let rhs_tok = self.next_tok(allow_pattern_parens)?;
                    if rhs_tok.is_keyword(b"]]") {
                        return Err(Diagnostic::new(
                            rhs_tok.span,
                            "expected right-hand operand in conditional expression",
                        ));
                    }
                    let TokenKind::Word(rhs_raw) = rhs_tok.kind else {
                        return Err(Diagnostic::new(
                            rhs_tok.span,
                            "expected right-hand operand in conditional expression",
                        ));
                    };
                    let rhs_word = parse_word_expr(rhs_raw.as_bytes(), rhs_tok.span, ctx)?;
                    let rhs = ctx.unit.alloc_word(rhs_word, rhs_tok.span);
                    return Ok(ctx.unit.alloc_cond(
                        CondExpr::Binary {
                            op: op_bytes,
                            lhs,
                            rhs,
                        },
                        op_tok.span,
                    ));
                }
                Ok(ctx.unit.alloc_cond(CondExpr::WordNonEmpty(lhs), tok.span))
            }
            TokenKind::Eof => Err(Diagnostic::new(
                self.start_span,
                "unterminated '[[' conditional expression",
            )),
            _ => Err(Diagnostic::new(
                tok.span,
                "unexpected token in conditional expression",
            )),
        }
    }

    fn next_ends_cond_term(&mut self) -> bool {
        self.lexer.skip_ws_and_comments();
        matches!(
            self.lexer.peek_byte(),
            None | Some(b')' | b'&' | b'|' | b';')
        ) || self.lexer.is_keyword_ahead(b"]]")
    }
}

fn is_unary_cond_op(op: &[u8]) -> bool {
    matches!(
        op,
        b"-a"
            | b"-b"
            | b"-c"
            | b"-d"
            | b"-e"
            | b"-f"
            | b"-g"
            | b"-h"
            | b"-k"
            | b"-n"
            | b"-o"
            | b"-p"
            | b"-r"
            | b"-s"
            | b"-t"
            | b"-u"
            | b"-v"
            | b"-w"
            | b"-x"
            | b"-z"
            | b"-G"
            | b"-L"
            | b"-N"
            | b"-O"
            | b"-S"
            | b"-R"
            | b"-prefix"
            | b"-suffix"
            | b"-iprefix"
            | b"-isuffix"
            | b"-after"
    )
}

fn is_pattern_unary_cond_op(op: &[u8]) -> bool {
    matches!(
        op,
        b"-prefix" | b"-suffix" | b"-iprefix" | b"-isuffix" | b"-after"
    )
}

fn is_cond_terminator(tok: &Token) -> bool {
    matches!(
        tok.kind,
        TokenKind::AndIf | TokenKind::OrIf | TokenKind::RParen | TokenKind::Semi | TokenKind::Eof
    ) || tok.is_keyword(b"]]")
}

fn is_custom_cond_op(op: &[u8]) -> bool {
    op.len() >= 2
        && op[0] == b'-'
        && op[1].is_ascii_alphabetic()
        && op[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_binary_cond_op(op: &[u8]) -> bool {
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
            | b"-pcre-match"
            | b"-regex-match"
    )
}
