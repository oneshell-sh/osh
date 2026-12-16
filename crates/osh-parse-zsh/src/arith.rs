use osh_core::{Span, Symbol};
use osh_frontend::Diagnostic;
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp};

use crate::word::{WordCtx, parse_word_expr};

/// Parses a Zsh/C arithmetic expression slice into `ctx.unit`.
///
/// # Errors
///
/// Returns [`Diagnostic`] if the arithmetic expression is syntactically invalid.
pub(crate) fn parse_arith_expr(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    let mut p = ArithParser {
        input,
        pos: 0,
        span,
    };
    let expr = p.parse_comma(ctx)?;
    p.skip_ws();
    if p.pos < p.input.len() {
        return Err(Diagnostic::new(
            span,
            format!(
                "unexpected trailing token in arithmetic expression near '{}'",
                String::from_utf8_lossy(&p.input[p.pos..p.input.len().min(p.pos + 16)])
            ),
        ));
    }
    Ok(expr)
}

/// Splits a `for (( init; cond; step ))` header into its three semicolon-separated clauses.
///
/// # Errors
///
/// Returns [`Diagnostic`] if the header does not contain exactly two top-level `;` separators.
pub(crate) fn split_cfor_clauses(input: &[u8], span: Span) -> Result<[&[u8]; 3], Diagnostic> {
    let mut parts: Vec<&[u8]> = Vec::with_capacity(3);
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < input.len() {
        match input[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&input[start..]);
    if parts.len() != 3 {
        return Err(Diagnostic::new(
            span,
            "expected 'for (( init; cond; step ))' with 3 clauses",
        ));
    }
    Ok([parts[0], parts[1], parts[2]])
}

struct ArithParser<'a> {
    input: &'a [u8],
    pos: usize,
    span: Span,
}

impl<'a> ArithParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.input.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn starts_with(&self, pat: &[u8]) -> bool {
        self.input[self.pos..].starts_with(pat)
    }

    fn parse_comma(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        let mut lhs = self.parse_assign(ctx)?;
        loop {
            self.skip_ws();
            if self.peek() == Some(b',') {
                self.pos += 1;
                let rhs = self.parse_assign(ctx)?;
                lhs = ctx
                    .unit
                    .alloc_arith(ArithExpr::Comma { lhs, rhs }, self.span);
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_assign(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        let lhs = self.parse_ternary(ctx)?;
        self.skip_ws();
        if let Some((op, len)) = self.peek_assign_op() {
            self.pos += len;
            let value = self.parse_assign(ctx)?;
            let (target, index) = extract_lvalue(ctx, lhs, self.span)?;
            return Ok(ctx.unit.alloc_arith(
                ArithExpr::Assign {
                    op,
                    target,
                    index,
                    value,
                },
                self.span,
            ));
        }
        Ok(lhs)
    }

    fn peek_assign_op(&self) -> Option<(ArithAssignOp, usize)> {
        let rest = &self.input[self.pos..];
        if rest.starts_with(b"<<=") {
            Some((ArithAssignOp::ShlAssign, 3))
        } else if rest.starts_with(b">>=") {
            Some((ArithAssignOp::ShrAssign, 3))
        } else if rest.starts_with(b"+=") {
            Some((ArithAssignOp::AddAssign, 2))
        } else if rest.starts_with(b"-=") {
            Some((ArithAssignOp::SubAssign, 2))
        } else if rest.starts_with(b"*=") {
            Some((ArithAssignOp::MulAssign, 2))
        } else if rest.starts_with(b"/=") {
            Some((ArithAssignOp::DivAssign, 2))
        } else if rest.starts_with(b"%=") {
            Some((ArithAssignOp::RemAssign, 2))
        } else if rest.starts_with(b"&=") {
            Some((ArithAssignOp::BitAndAssign, 2))
        } else if rest.starts_with(b"^=") {
            Some((ArithAssignOp::BitXorAssign, 2))
        } else if rest.starts_with(b"|=") {
            Some((ArithAssignOp::BitOrAssign, 2))
        } else if rest.starts_with(b"=") && !rest.starts_with(b"==") {
            Some((ArithAssignOp::Assign, 1))
        } else {
            None
        }
    }

    fn parse_ternary(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        let cond = self.parse_binary(1, ctx)?;
        self.skip_ws();
        if self.peek() == Some(b'?') {
            self.pos += 1;
            let then_expr = self.parse_comma(ctx)?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(Diagnostic::new(
                    self.span,
                    "expected ':' in ternary arithmetic expression",
                ));
            }
            self.pos += 1;
            let else_expr = self.parse_ternary(ctx)?;
            return Ok(ctx.unit.alloc_arith(
                ArithExpr::Ternary {
                    cond,
                    then_expr,
                    else_expr,
                },
                self.span,
            ));
        }
        Ok(cond)
    }

    fn parse_binary(
        &mut self,
        min_prec: u8,
        ctx: &mut WordCtx<'_, '_>,
    ) -> Result<ArithId, Diagnostic> {
        let mut lhs = self.parse_unary(ctx)?;
        loop {
            self.skip_ws();
            let Some((op, prec, len, right_assoc)) = self.peek_bin_op() else {
                break;
            };
            if prec < min_prec {
                break;
            }
            self.pos += len;
            let next_min = if right_assoc { prec } else { prec + 1 };
            let rhs = self.parse_binary(next_min, ctx)?;
            lhs = ctx
                .unit
                .alloc_arith(ArithExpr::Binary { op, lhs, rhs }, self.span);
        }
        Ok(lhs)
    }

    fn peek_bin_op(&self) -> Option<(ArithBinOp, u8, usize, bool)> {
        let rest = &self.input[self.pos..];
        if rest.starts_with(b"||") {
            Some((ArithBinOp::LogOr, 1, 2, false))
        } else if rest.starts_with(b"&&") {
            Some((ArithBinOp::LogAnd, 2, 2, false))
        } else if rest.starts_with(b"|") && !rest.starts_with(b"|=") {
            Some((ArithBinOp::BitOr, 3, 1, false))
        } else if rest.starts_with(b"^") && !rest.starts_with(b"^=") {
            Some((ArithBinOp::BitXor, 4, 1, false))
        } else if rest.starts_with(b"&") && !rest.starts_with(b"&=") {
            Some((ArithBinOp::BitAnd, 5, 1, false))
        } else if rest.starts_with(b"==") {
            Some((ArithBinOp::Eq, 6, 2, false))
        } else if rest.starts_with(b"!=") {
            Some((ArithBinOp::Ne, 6, 2, false))
        } else if rest.starts_with(b"<=") {
            Some((ArithBinOp::Le, 7, 2, false))
        } else if rest.starts_with(b">=") {
            Some((ArithBinOp::Ge, 7, 2, false))
        } else if rest.starts_with(b"<<") && !rest.starts_with(b"<<=") {
            Some((ArithBinOp::Shl, 8, 2, false))
        } else if rest.starts_with(b">>") && !rest.starts_with(b">>=") {
            Some((ArithBinOp::Shr, 8, 2, false))
        } else if rest.starts_with(b"<") {
            Some((ArithBinOp::Lt, 7, 1, false))
        } else if rest.starts_with(b">") {
            Some((ArithBinOp::Gt, 7, 1, false))
        } else if rest.starts_with(b"+") && !rest.starts_with(b"+=") && !rest.starts_with(b"++") {
            Some((ArithBinOp::Add, 9, 1, false))
        } else if rest.starts_with(b"-") && !rest.starts_with(b"-=") && !rest.starts_with(b"--") {
            Some((ArithBinOp::Sub, 9, 1, false))
        } else if rest.starts_with(b"**") {
            Some((ArithBinOp::Pow, 11, 2, true))
        } else if rest.starts_with(b"*") && !rest.starts_with(b"*=") {
            Some((ArithBinOp::Mul, 10, 1, false))
        } else if rest.starts_with(b"/") && !rest.starts_with(b"/=") {
            Some((ArithBinOp::Div, 10, 1, false))
        } else if rest.starts_with(b"%") && !rest.starts_with(b"%=") {
            Some((ArithBinOp::Rem, 10, 1, false))
        } else {
            None
        }
    }

    fn parse_unary(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        self.skip_ws();
        if self.starts_with(b"++") {
            self.pos += 2;
            let operand = self.parse_postfix(ctx)?;
            let (var, index) = extract_lvalue(ctx, operand, self.span)?;
            return Ok(ctx
                .unit
                .alloc_arith(ArithExpr::PreInc { var, index }, self.span));
        }
        if self.starts_with(b"--") {
            self.pos += 2;
            let operand = self.parse_postfix(ctx)?;
            let (var, index) = extract_lvalue(ctx, operand, self.span)?;
            return Ok(ctx
                .unit
                .alloc_arith(ArithExpr::PreDec { var, index }, self.span));
        }
        let unary_op = match self.peek() {
            Some(b'+') => Some(ArithUnaryOp::Plus),
            Some(b'-') => Some(ArithUnaryOp::Neg),
            Some(b'~') => Some(ArithUnaryOp::BitNot),
            Some(b'!') => Some(ArithUnaryOp::LogNot),
            _ => None,
        };
        if let Some(op) = unary_op {
            self.pos += 1;
            let expr = self.parse_unary(ctx)?;
            return Ok(ctx
                .unit
                .alloc_arith(ArithExpr::Unary { op, expr }, self.span));
        }
        self.parse_postfix(ctx)
    }

    fn parse_postfix(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        let expr = self.parse_primary(ctx)?;
        self.skip_ws();
        if self.starts_with(b"++") {
            self.pos += 2;
            let (var, index) = extract_lvalue(ctx, expr, self.span)?;
            return Ok(ctx
                .unit
                .alloc_arith(ArithExpr::PostInc { var, index }, self.span));
        }
        if self.starts_with(b"--") {
            self.pos += 2;
            let (var, index) = extract_lvalue(ctx, expr, self.span)?;
            return Ok(ctx
                .unit
                .alloc_arith(ArithExpr::PostDec { var, index }, self.span));
        }
        Ok(expr)
    }

    fn parse_primary(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(Diagnostic::new(
                self.span,
                "unexpected end of arithmetic expression",
            ));
        };
        if b == b'(' {
            self.pos += 1;
            let inner = self.parse_comma(ctx)?;
            self.skip_ws();
            if self.peek() != Some(b')') {
                return Err(Diagnostic::new(
                    self.span,
                    "expected ')' in arithmetic expression",
                ));
            }
            self.pos += 1;
            return Ok(inner);
        }
        if b.is_ascii_digit()
            || (b == b'.' && self.input.get(self.pos + 1).is_some_and(u8::is_ascii_digit))
        {
            return self.parse_number(ctx);
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = self.pos;
            while self
                .input
                .get(self.pos)
                .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_')
            {
                self.pos += 1;
            }
            let sym = ctx.interner.intern(&self.input[start..self.pos]);
            self.skip_ws();
            if self.peek() == Some(b'[') {
                self.pos += 1;
                let index = self.parse_comma(ctx)?;
                self.skip_ws();
                if self.peek() != Some(b']') {
                    return Err(Diagnostic::new(
                        self.span,
                        "expected ']' closing array subscript in arithmetic expression",
                    ));
                }
                self.pos += 1;
                return Ok(ctx
                    .unit
                    .alloc_arith(ArithExpr::Subscript { var: sym, index }, self.span));
            }
            return Ok(ctx.unit.alloc_arith(ArithExpr::Var(sym), self.span));
        }
        if b == b'$' || b == b'`' || b == b'\'' || b == b'"' {
            let start = self.pos;
            self.scan_embedded_word();
            let raw = &self.input[start..self.pos];
            let word = parse_word_expr(raw, self.span, ctx)?;
            let word_id = ctx.unit.alloc_word(word, self.span);
            return Ok(ctx.unit.alloc_arith(ArithExpr::Word(word_id), self.span));
        }
        Err(Diagnostic::new(
            self.span,
            format!(
                "unexpected character '{}' in arithmetic expression",
                b as char
            ),
        ))
    }

    fn parse_number(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        let start = self.pos;
        if self.starts_with(b"0x") || self.starts_with(b"0X") {
            self.pos += 2;
            let digits_start = self.pos;
            while self
                .input
                .get(self.pos)
                .is_some_and(|&c| c.is_ascii_hexdigit() || c == b'_')
            {
                self.pos += 1;
            }
            let cleaned = strip_underscores(&self.input[digits_start..self.pos]);
            let val = i64::from_str_radix(&cleaned, 16)
                .map_err(|_| Diagnostic::new(self.span, "invalid hex integer literal"))?;
            return Ok(ctx.unit.alloc_arith(ArithExpr::Int(val), self.span));
        }
        while self
            .input
            .get(self.pos)
            .is_some_and(|&c| c.is_ascii_digit() || c == b'_')
        {
            self.pos += 1;
        }
        if self.peek() == Some(b'#') {
            let base_str = strip_underscores(&self.input[start..self.pos]);
            let base: u32 = base_str
                .parse()
                .map_err(|_| Diagnostic::new(self.span, "invalid arithmetic radix base"))?;
            if !(2..=36).contains(&base) {
                return Err(Diagnostic::new(
                    self.span,
                    "arithmetic radix base must be in 2..=36",
                ));
            }
            self.pos += 1;
            let digits_start = self.pos;
            while self
                .input
                .get(self.pos)
                .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_')
            {
                self.pos += 1;
            }
            let cleaned = strip_underscores(&self.input[digits_start..self.pos]);
            let val = i64::from_str_radix(&cleaned, base)
                .map_err(|_| Diagnostic::new(self.span, "invalid base#num integer literal"))?;
            return Ok(ctx.unit.alloc_arith(ArithExpr::Int(val), self.span));
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            while self
                .input
                .get(self.pos)
                .is_some_and(|&c| c.is_ascii_digit() || c == b'_')
            {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self
                .input
                .get(self.pos)
                .is_some_and(|&c| c.is_ascii_digit() || c == b'_')
            {
                self.pos += 1;
            }
        }
        let cleaned = strip_underscores(&self.input[start..self.pos]);
        if is_float {
            let val: f64 = cleaned
                .parse()
                .map_err(|_| Diagnostic::new(self.span, "invalid floating-point literal"))?;
            return Ok(ctx.unit.alloc_arith(ArithExpr::Float(val), self.span));
        }
        if cleaned.len() > 1 && cleaned.starts_with('0') {
            let val = i64::from_str_radix(&cleaned[1..], 8)
                .map_err(|_| Diagnostic::new(self.span, "invalid octal integer literal"))?;
            return Ok(ctx.unit.alloc_arith(ArithExpr::Int(val), self.span));
        }
        let val: i64 = cleaned
            .parse()
            .map_err(|_| Diagnostic::new(self.span, "invalid decimal integer literal"))?;
        Ok(ctx.unit.alloc_arith(ArithExpr::Int(val), self.span))
    }

    fn scan_embedded_word(&mut self) {
        if self.starts_with(b"${") {
            self.pos += 2;
            let mut depth = 1usize;
            while self.pos < self.input.len() && depth > 0 {
                match self.input[self.pos] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    b'\\' => self.pos += 1,
                    _ => {}
                }
                self.pos += 1;
            }
        } else if self.starts_with(b"$(") {
            self.pos += 2;
            let mut depth = 1usize;
            while self.pos < self.input.len() && depth > 0 {
                match self.input[self.pos] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    b'\\' => self.pos += 1,
                    _ => {}
                }
                self.pos += 1;
            }
        } else if self.peek() == Some(b'$') {
            self.pos += 1;
            if self
                .peek()
                .is_some_and(|c| matches!(c, b'?' | b'$' | b'!' | b'#' | b'@' | b'*' | b'-'))
            {
                self.pos += 1;
            } else {
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    self.pos += 1;
                }
            }
        } else if let Some(quote @ (b'\'' | b'"' | b'`')) = self.peek() {
            self.pos += 1;
            while self.pos < self.input.len() {
                let b = self.input[self.pos];
                self.pos += 1;
                if b == b'\\' && quote != b'\'' {
                    self.pos = (self.pos + 1).min(self.input.len());
                } else if b == quote {
                    break;
                }
            }
        }
    }
}

fn extract_lvalue(
    ctx: &WordCtx<'_, '_>,
    id: ArithId,
    span: Span,
) -> Result<(Symbol, Option<ArithId>), Diagnostic> {
    match ctx.unit.arith(id) {
        Some((ArithExpr::Var(sym), _)) => Ok((*sym, None)),
        Some((ArithExpr::Subscript { var, index }, _)) => Ok((*var, Some(*index))),
        _ => Err(Diagnostic::new(
            span,
            "arithmetic assignment or increment requires a variable lvalue",
        )),
    }
}

fn strip_underscores(bytes: &[u8]) -> String {
    bytes
        .iter()
        .copied()
        .filter(|&b| b != b'_')
        .map(char::from)
        .collect()
}
