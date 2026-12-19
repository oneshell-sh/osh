//! The grammar of Bash arithmetic, after `expr.c`.
//!
//! Error messages quote the expression and point at a token. So that they agree with Bash, the
//! parser also keeps track of the token before the current one the way Bash does.

use osh_core::{SmallBytes, Span, Symbol, int_constant_len, parse_int_constant};
use osh_frontend::Diagnostic;
use osh_frontend::arith::{ArithOperator as Operator, c_precedence};
use osh_frontend::scan::{is_ident_cont, is_ident_start};
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithText, ArithUnaryOp};

use super::lexer::Token;
use crate::word::{SCAN, WordCtx, parse_arith_dynamic_word};

/// Nesting beyond this is reported instead of overflowing the stack.
const MAX_NESTING: u16 = 512;

/// What `$` means in the text.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum Expansions {
    /// The text has been expanded, so `$` is out of place.
    Done,
    /// `$name` and `${…}` are operands.
    Operands,
}

pub(super) struct Parser<'p, 'text, 'view, 'ctx> {
    text: &'text [u8],
    span: Span,
    ctx: &'p mut WordCtx<'view, 'ctx>,
    expansions: Expansions,
    /// Position after the current token.
    pos: usize,
    /// Start of the last token read, which error messages quote.
    token_start: usize,
    current: Token,
    previous: Token,
    /// The operand that `current` stands for.
    operand: Option<ArithId>,
    nesting: u16,
}

type Parsed<T> = Result<T, Diagnostic>;

impl<'p, 'text, 'view, 'ctx> Parser<'p, 'text, 'view, 'ctx> {
    pub(super) fn new(
        text: &'text [u8],
        span: Span,
        ctx: &'p mut WordCtx<'view, 'ctx>,
        expansions: Expansions,
    ) -> Self {
        Self {
            text,
            span,
            ctx,
            expansions,
            pos: 0,
            token_start: 0,
            current: Token::End,
            previous: Token::End,
            operand: None,
            nesting: 0,
        }
    }

    /// Parses the whole text. An empty expression is 0.
    pub(super) fn parse(mut self) -> Parsed<ArithId> {
        self.advance()?;
        if self.current == Token::End {
            return Ok(self.alloc(ArithExpr::Int(0)));
        }
        let id = self.comma()?;
        if self.current == Token::End {
            Ok(id)
        } else {
            Err(self.error("arithmetic syntax error in expression"))
        }
    }

    fn alloc(&mut self, expr: ArithExpr) -> ArithId {
        self.ctx.unit.alloc_arith(expr, self.span)
    }

    fn error(&self, message: &str) -> Diagnostic {
        Diagnostic::new(
            self.span,
            ArithText::describe_at(self.text, self.token_start, message),
        )
    }

    /// Reads the next token.
    fn advance(&mut self) -> Parsed<()> {
        let blank = |b: &&u8| matches!(b, b' ' | b'\t' | b'\n');
        self.pos += self.text[self.pos..].iter().take_while(blank).count();
        let rest = &self.text[self.pos..];
        let Some(&first) = rest.first() else {
            self.shift_to(Token::End);
            return Ok(());
        };
        self.token_start = self.pos;
        if is_ident_start(first) {
            let len = rest.iter().take_while(|&&b| is_ident_cont(b)).count();
            self.variable(len)?;
            self.shift_to(Token::Variable);
        } else if first.is_ascii_digit() {
            let len = int_constant_len(rest);
            // Bash looks no further than the number.
            let seen = &self.text[..self.pos + len];
            let value = parse_int_constant(&rest[..len]).map_err(|err| {
                let msg = ArithText::describe_at(seen, self.pos, err.message());
                Diagnostic::new(self.span, msg)
            })?;
            self.pos += len;
            self.operand = Some(self.alloc(ArithExpr::Int(value)));
            self.shift_to(Token::Number);
        } else if first == b'$' && self.expansions == Expansions::Operands {
            self.expansion(rest)?;
            self.shift_to(Token::Number);
        } else if matches!(rest, [b'+', b'+', ..] | [b'-', b'-', ..]) {
            let (token, len) = self.increment(rest)?;
            self.pos += len;
            self.shift_to(token);
        } else if let Some((operator, len)) = Operator::read(rest, false) {
            self.pos += len;
            self.shift_to(Token::Op(operator));
        } else if self.current.is_operand() {
            return Err(self.error("arithmetic syntax error: invalid arithmetic operator"));
        } else {
            return Err(self.error("arithmetic syntax error: operand expected"));
        }
        Ok(())
    }

    fn shift_to(&mut self, token: Token) {
        self.previous = self.current;
        self.current = token;
    }

    /// Decides what `++` or `--` at the start of `rest` is.
    fn increment(&self, rest: &[u8]) -> Parsed<(Token, usize)> {
        let plus = rest[0] == b'+';
        let is_name_next = || {
            rest[2..]
                .iter()
                .find(|b| !matches!(b, b' ' | b'\t' | b'\n'))
                .is_some_and(|&b| is_ident_start(b))
        };
        let (token, len) = match self.current {
            Token::Variable if plus => (Token::PostInc, 2),
            Token::Variable => (Token::PostDec, 2),
            Token::Number if matches!(self.previous, Token::PreInc | Token::PreDec) => {
                return Err(self.error(if plus {
                    "++: assignment requires lvalue"
                } else {
                    "--: assignment requires lvalue"
                }));
            }
            _ if is_name_next() && plus => (Token::PreInc, 2),
            _ if is_name_next() => (Token::PreDec, 2),
            _ if plus => (Token::Op(Operator::Binary(ArithBinOp::Add)), 1),
            _ => (Token::Op(Operator::Binary(ArithBinOp::Sub)), 1),
        };
        Ok((token, len))
    }

    /// Reads a name of `len` bytes and its subscript, if it has one.
    fn variable(&mut self, len: usize) -> Parsed<()> {
        let var = self
            .ctx
            .interner
            .intern(&self.text[self.pos..self.pos + len]);
        let end = self.pos + len;
        let index = if self.text.get(end) == Some(&b'[') {
            let Some(close) = SCAN.find_matching_bracket(self.text, end) else {
                return Err(self.error("bad array subscript"));
            };
            let index = self.subscript(&self.text[end + 1..close]);
            self.pos = close + 1;
            Some(index)
        } else {
            self.pos = end;
            None
        };
        self.operand = Some(self.alloc(match index {
            Some(index) => ArithExpr::Subscript { var, index },
            None => ArithExpr::Var(var),
        }));
        Ok(())
    }

    /// Parses a subscript. Whether it is an expression or a key depends on the array, so an
    /// invalid expression is only an error if it is evaluated.
    fn subscript(&mut self, text: &[u8]) -> ArithId {
        let unquoted: Vec<u8>;
        let text = if text.iter().any(|b| matches!(b, b'\'' | b'"' | b'\\')) {
            unquoted = remove_quotes(text);
            &unquoted
        } else {
            text
        };
        let parsed = Parser {
            nesting: self.nesting,
            ..Parser::new(text, self.span, self.ctx, self.expansions)
        }
        .parse();
        let id = parsed
            .unwrap_or_else(|err| self.alloc(ArithExpr::Error(SmallBytes::from(err.message))));
        // The key `h[x]` can be told from the expression.
        if !is_name(text) {
            self.record(id, SmallBytes::from_slice(text), 0);
        }
        id
    }

    /// Reads `$name` or `${…}` at the start of `rest`.
    fn expansion(&mut self, rest: &[u8]) -> Parsed<()> {
        let len = if rest.get(1) == Some(&b'{') {
            SCAN.find_matching_param_brace(rest, 1, false)
                .map(|close| close + 1)
        } else {
            let name = rest[1..].iter().take_while(|&&b| is_ident_cont(b)).count();
            (name > 0).then_some(name + 1)
        };
        let Some(len) = len else {
            return Err(self.error("arithmetic syntax error: operand expected"));
        };
        // The value would join whatever follows it: `${a}1`, `$a#7`, `$a[1]`.
        if rest
            .get(len)
            .is_some_and(|&b| is_ident_cont(b) || matches!(b, b'#' | b'@' | b'[' | b'$'))
        {
            return Err(self.error("arithmetic syntax error in expression"));
        }
        let word = parse_arith_dynamic_word(&rest[..len], self.span, self.ctx)?;
        let word = self.ctx.unit.alloc_word(word, self.span);
        self.pos += len;
        self.operand = Some(self.alloc(ArithExpr::Word(word)));
        Ok(())
    }

    /// Keeps `text` for node `id`. An operator that is a whole subscript already has it.
    fn record(&mut self, id: ArithId, text: SmallBytes, token: usize) {
        let texts = &mut self.ctx.unit.arith_texts;
        if let Err(at) = texts.binary_search_by_key(&id, |t| t.id) {
            let token = token as u32;
            texts.insert(at, ArithText { id, text, token });
        }
    }

    /// Keeps what an error in operator `id` must say if its right operand does not allow for it.
    fn record_fault(&mut self, id: ArithId, op: ArithBinOp, rhs: ArithId, token: usize) {
        let constant = match self.ctx.unit.arith(rhs) {
            Some((ArithExpr::Int(n), _)) => Some(*n),
            _ => None,
        };
        let can_fail = match op {
            ArithBinOp::Div | ArithBinOp::Rem => constant.is_none_or(|n| n == 0),
            ArithBinOp::Pow => constant.is_none_or(|n| n < 0),
            _ => false,
        };
        if can_fail {
            self.record(id, SmallBytes::from_slice(self.text), token);
        }
    }

    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        if self.nesting >= MAX_NESTING {
            return Err(self.error("expression recursion level exceeded"));
        }
        self.nesting += 1;
        let parsed = parse(self);
        self.nesting -= 1;
        parsed
    }

    fn comma(&mut self) -> Parsed<ArithId> {
        let mut lhs = self.assignment()?;
        while self.current == Token::Op(Operator::Comma) {
            self.advance()?;
            let rhs = self.assignment()?;
            lhs = self.alloc(ArithExpr::Comma { lhs, rhs });
        }
        Ok(lhs)
    }

    fn assignment(&mut self) -> Parsed<ArithId> {
        let lhs = self.conditional()?;
        let Token::Op(Operator::Assign(op)) = self.current else {
            return Ok(lhs);
        };
        // After an operator or a closing parenthesis the previous token is something else.
        let target = match self.previous {
            Token::Variable => self.target(lhs),
            _ => None,
        };
        let Some((target, index)) = target else {
            return Err(self.error("attempted assignment to non-variable"));
        };
        self.advance()?;
        let value = self.nested(Self::assignment)?;
        let id = self.alloc(ArithExpr::Assign {
            op,
            target,
            index,
            value,
        });
        let fallible = match op {
            ArithAssignOp::DivAssign => Some(ArithBinOp::Div),
            ArithAssignOp::RemAssign => Some(ArithBinOp::Rem),
            _ => None,
        };
        if let Some(op) = fallible {
            self.record_fault(id, op, value, self.token_start);
        }
        Ok(id)
    }

    fn target(&self, id: ArithId) -> Option<(Symbol, Option<ArithId>)> {
        match self.ctx.unit.arith(id)?.0 {
            ArithExpr::Var(var) => Some((var, None)),
            ArithExpr::Subscript { var, index } => Some((var, Some(index))),
            _ => None,
        }
    }

    fn conditional(&mut self) -> Parsed<ArithId> {
        let cond = self.binary(1)?;
        if self.current != Token::Op(Operator::Question) {
            return Ok(cond);
        }
        self.advance()?;
        if matches!(self.current, Token::End | Token::Op(Operator::Colon)) {
            return Err(self.error("expression expected"));
        }
        let then_expr = self.nested(Self::comma)?;
        if self.current != Token::Op(Operator::Colon) {
            return Err(self.error("`:' expected for conditional expression"));
        }
        self.advance()?;
        if self.current == Token::End {
            return Err(self.error("expression expected"));
        }
        let else_expr = self.nested(Self::conditional)?;
        self.previous = Token::Op(Operator::Question);
        Ok(self.alloc(ArithExpr::Ternary {
            cond,
            then_expr,
            else_expr,
        }))
    }

    /// Parses operators that bind at least as tightly as `min`.
    fn binary(&mut self, min: u8) -> Parsed<ArithId> {
        let mut lhs = self.unary()?;
        while let Token::Op(Operator::Binary(op)) = self.current
            && c_precedence(op) >= min
        {
            let blanks = self.text[self.pos..]
                .iter()
                .take_while(|b| matches!(b, b' ' | b'\t'))
                .count();
            let rhs_start = self.pos + blanks;
            self.advance()?;
            let is_pow = op == ArithBinOp::Pow;
            let rhs_min = c_precedence(op) + u8::from(!is_pow);
            let rhs = self.nested(|p| p.binary(rhs_min))?;
            self.previous = Token::Number;
            let id = self.alloc(ArithExpr::Binary { op, lhs, rhs });
            let token = if is_pow { self.token_start } else { rhs_start };
            self.record_fault(id, op, rhs, token);
            lhs = id;
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Parsed<ArithId> {
        let op = match self.current {
            Token::Op(Operator::Not) => ArithUnaryOp::LogNot,
            Token::Op(Operator::BitNot) => ArithUnaryOp::BitNot,
            Token::Op(Operator::Binary(ArithBinOp::Sub)) => ArithUnaryOp::Neg,
            Token::Op(Operator::Binary(ArithBinOp::Add)) => ArithUnaryOp::Plus,
            _ => return self.primary(),
        };
        self.advance()?;
        let expr = self.nested(Self::unary)?;
        self.previous = Token::Number;
        Ok(self.alloc(ArithExpr::Unary { op, expr }))
    }

    fn primary(&mut self) -> Parsed<ArithId> {
        match self.current {
            Token::Op(Operator::Open) => {
                self.advance()?;
                let id = self.nested(Self::comma)?;
                if self.current != Token::Op(Operator::Close) {
                    return Err(self.error("missing `)'"));
                }
                self.advance()?;
                Ok(id)
            }
            Token::PreInc | Token::PreDec => {
                let is_inc = self.current == Token::PreInc;
                self.advance()?;
                let Some((var, index)) = self.operand.take().and_then(|id| self.target(id)) else {
                    return Err(
                        self.error("identifier expected after pre-increment or pre-decrement")
                    );
                };
                // So that `--x--` and `--x=7` are errors.
                self.current = Token::Number;
                self.advance()?;
                Ok(self.alloc(if is_inc {
                    ArithExpr::PreInc { var, index }
                } else {
                    ArithExpr::PreDec { var, index }
                }))
            }
            Token::Number | Token::Variable => {
                let Some(id) = self.operand.take() else {
                    return Err(self.error("arithmetic syntax error: operand expected"));
                };
                self.advance()?;
                let is_inc = self.current == Token::PostInc;
                if !is_inc && self.current != Token::PostDec {
                    return Ok(id);
                }
                let Some((var, index)) = self.target(id) else {
                    return Ok(id);
                };
                self.current = Token::Number;
                self.advance()?;
                Ok(self.alloc(if is_inc {
                    ArithExpr::PostInc { var, index }
                } else {
                    ArithExpr::PostDec { var, index }
                }))
            }
            _ => Err(self.error("arithmetic syntax error: operand expected")),
        }
    }
}

/// Removes the quotes of a subscript, which Bash expands again once the expression is.
fn remove_quotes(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut quote = None;
    let mut bytes = text.iter().copied();
    while let Some(b) = bytes.next() {
        match (b, quote) {
            (b'\\', None | Some(b'"')) => out.extend(bytes.next()),
            (b'\'' | b'"', None) => quote = Some(b),
            _ if quote == Some(b) => quote = None,
            _ => out.push(b),
        }
    }
    out
}

fn is_name(text: &[u8]) -> bool {
    text.first().is_some_and(|&b| is_ident_start(b)) && text.iter().all(|&b| is_ident_cont(b))
}
