mod helpers;

use osh_core::{SmallBytes, Span, Symbol};
use osh_frontend::Diagnostic;
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, WordExpr, WordPart};
use smallvec::SmallVec;

use crate::arith::helpers::{
    ArithFormatSpec, decode_hash_hash_char, has_exact_only_sub_flag_prefix,
    needs_dynamic_word_expansion, parse_format_prefix_inner, scan_embedded_word_pos,
    strip_underscores, strip_underscores_bytes,
};
use crate::param::{find_matching_bracket, parse_braced_param};
use crate::word::{WordCtx, parse_word_expr};

/// Parses a top-level Zsh `$((...))` / `((...))` expression, deferring math syntax errors
/// into [`ArithExpr::Error`] so they fail at runtime with exit status `1` (matching Zsh).
pub(crate) fn parse_arith_expr_deferred(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    match parse_arith_expr(input, span, ctx) {
        Ok(id) => Ok(id),
        Err(diag) => Ok(ctx
            .unit
            .alloc_arith(ArithExpr::Error(SmallBytes::from(diag.message)), span)),
    }
}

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
    let fmt = p.parse_output_base_prefix();
    p.skip_ws();
    if p.pos >= p.input.len() {
        let zero = ctx.unit.alloc_arith(ArithExpr::Int(0), span);
        return Ok(wrap_format(ctx, fmt, zero, span));
    }
    let body = &p.input[p.pos..];
    if needs_dynamic_word_expansion(body) {
        let word = parse_word_expr(body, span, ctx)?;
        let wid = ctx.unit.alloc_word(word, span);
        let dyn_id = ctx.unit.alloc_arith(ArithExpr::Dynamic(wid), span);
        return Ok(wrap_format(ctx, fmt, dyn_id, span));
    }
    let mut expr = p.parse_comma(ctx)?;
    loop {
        p.skip_ws();
        // Zsh performs word expansion inside `$(( ... ))` before arithmetic parsing, so dynamic
        // expansions like `$(( $_base $1 ))`, `$(( $#dirstack $linepath ))`, or
        // `$(( ${_defbase} ans ))` can expand to operators or radix prefixes at runtime.
        let lhs_is_word = matches!(ctx.unit.arith(expr), Some((ArithExpr::Word(_), _)));
        if p.peek() == Some(b'$') || (lhs_is_word && p.pos < p.input.len()) {
            let rhs = p.parse_comma(ctx)?;
            expr = ctx
                .unit
                .alloc_arith(ArithExpr::Comma { lhs: expr, rhs }, span);
        } else {
            break;
        }
    }
    if p.pos < p.input.len() {
        return Err(Diagnostic::new(
            span,
            format!(
                "unexpected trailing token in arithmetic expression near '{}'",
                String::from_utf8_lossy(&p.input[p.pos..p.input.len().min(p.pos + 16)])
            ),
        ));
    }
    Ok(wrap_format(ctx, fmt, expr, span))
}

fn wrap_format(
    ctx: &mut WordCtx<'_, '_>,
    fmt: Option<ArithFormatSpec>,
    expr: ArithId,
    span: Span,
) -> ArithId {
    match fmt {
        Some(spec) => ctx.unit.alloc_arith(
            ArithExpr::Format {
                base: spec.base,
                no_radix: spec.no_radix,
                sep_group: spec.sep_group,
                expr,
            },
            span,
        ),
        None => expr,
    }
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

    /// Parses Zsh arithmetic output-base prefix `[#base]`, `[##base]`, `[#_]`, `[#16_4]`.
    fn parse_output_base_prefix(&mut self) -> Option<ArithFormatSpec> {
        self.skip_ws();
        if self.starts_with(b"[#")
            && let Some(end) = find_matching_bracket(self.input, self.pos)
        {
            let inner = &self.input[self.pos + 2..end];
            if let Some(spec) = parse_format_prefix_inner(inner) {
                self.pos = end + 1;
                return Some(spec);
            }
        }
        None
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
            if let Ok((target, index)) = extract_lvalue(ctx, lhs, self.span) {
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
            if matches!(ctx.unit.arith(lhs), Some((ArithExpr::Word(_), _))) {
                return Ok(ctx
                    .unit
                    .alloc_arith(ArithExpr::Comma { lhs, rhs: value }, self.span));
            }
            return Err(Diagnostic::new(
                self.span,
                "arithmetic assignment or increment requires a variable lvalue",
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
        // Zsh default (NO_C_PRECEDENCES): `<<`/`>>` (11) > `&` (10) > `^` (9) > `|` (8) >
        // `**` (7, right) > `*`/`/`/`%` (6) > `+`/`-` (5) > rel (4) > eq (3) > `&&` (2) > `||` (1).
        let rest = &self.input[self.pos..];
        if rest.starts_with(b"||") {
            Some((ArithBinOp::LogOr, 1, 2, false))
        } else if rest.starts_with(b"&&") {
            Some((ArithBinOp::LogAnd, 2, 2, false))
        } else if rest.starts_with(b"==") {
            Some((ArithBinOp::Eq, 3, 2, false))
        } else if rest.starts_with(b"!=") {
            Some((ArithBinOp::Ne, 3, 2, false))
        } else if rest.starts_with(b"<=") {
            Some((ArithBinOp::Le, 4, 2, false))
        } else if rest.starts_with(b">=") {
            Some((ArithBinOp::Ge, 4, 2, false))
        } else if rest.starts_with(b"<<") && !rest.starts_with(b"<<=") {
            Some((ArithBinOp::Shl, 11, 2, false))
        } else if rest.starts_with(b">>") && !rest.starts_with(b">>=") {
            Some((ArithBinOp::Shr, 11, 2, false))
        } else if rest.starts_with(b"<") && !rest.starts_with(b"<<=") {
            Some((ArithBinOp::Lt, 4, 1, false))
        } else if rest.starts_with(b">") && !rest.starts_with(b">>=") {
            Some((ArithBinOp::Gt, 4, 1, false))
        } else if rest.starts_with(b"+") && !rest.starts_with(b"+=") && !rest.starts_with(b"++") {
            Some((ArithBinOp::Add, 5, 1, false))
        } else if rest.starts_with(b"-") && !rest.starts_with(b"-=") && !rest.starts_with(b"--") {
            Some((ArithBinOp::Sub, 5, 1, false))
        } else if rest.starts_with(b"**") {
            Some((ArithBinOp::Pow, 7, 2, true))
        } else if rest.starts_with(b"*") && !rest.starts_with(b"*=") {
            Some((ArithBinOp::Mul, 6, 1, false))
        } else if rest.starts_with(b"/") && !rest.starts_with(b"/=") {
            Some((ArithBinOp::Div, 6, 1, false))
        } else if rest.starts_with(b"%") && !rest.starts_with(b"%=") {
            Some((ArithBinOp::Rem, 6, 1, false))
        } else if rest.starts_with(b"|") && !rest.starts_with(b"|=") {
            Some((ArithBinOp::BitOr, 8, 1, false))
        } else if rest.starts_with(b"^") && !rest.starts_with(b"^=") {
            Some((ArithBinOp::BitXor, 9, 1, false))
        } else if rest.starts_with(b"&") && !rest.starts_with(b"&=") {
            Some((ArithBinOp::BitAnd, 10, 1, false))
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
        if self.starts_with(b"##") {
            self.pos += 2;
            let start = self.pos;
            if matches!(self.peek(), Some(b'$' | b'`' | b'\'' | b'"')) {
                self.scan_embedded_word();
                let word = parse_word_expr(&self.input[start..self.pos], self.span, ctx)?;
                let wid = ctx.unit.alloc_word(word, self.span);
                return Ok(ctx.unit.alloc_arith(ArithExpr::Word(wid), self.span));
            }
            let Some((code, consumed)) = decode_hash_hash_char(&self.input[self.pos..]) else {
                return Err(Diagnostic::new(self.span, "character missing after ##"));
            };
            self.pos += consumed;
            return Ok(ctx.unit.alloc_arith(ArithExpr::Int(code), self.span));
        }
        if self.peek() == Some(b'#') {
            self.pos += 1;
            let ident_start = self.pos;
            if self
                .peek()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            {
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    self.pos += 1;
                }
                let sym = ctx.interner.intern(&self.input[ident_start..self.pos]);
                return Ok(ctx.unit.alloc_arith(ArithExpr::CharCode(sym), self.span));
            }
            let expr = self.parse_unary(ctx)?;
            return Ok(ctx.unit.alloc_arith(
                ArithExpr::Unary {
                    op: ArithUnaryOp::Plus,
                    expr,
                },
                self.span,
            ));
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
        if b == b'.' && self.input.get(self.pos + 1) == Some(&b'$') {
            let start = self.pos;
            self.pos += 1;
            self.scan_embedded_word();
            let word = parse_word_expr(&self.input[start..self.pos], self.span, ctx)?;
            let wid = ctx.unit.alloc_word(word, self.span);
            return Ok(ctx.unit.alloc_arith(ArithExpr::Word(wid), self.span));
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
            if self.peek() == Some(b'(') {
                self.pos += 1;
                let raw_start = self.pos;
                let saved_pos = self.pos;
                let mut call_args: SmallVec<[ArithId; 2]> = SmallVec::new();
                self.skip_ws();
                let mut parsed_ok = true;
                if self.peek() != Some(b')') {
                    loop {
                        match self.parse_assign(ctx) {
                            Ok(arg) => call_args.push(arg),
                            Err(_) => {
                                parsed_ok = false;
                                break;
                            }
                        }
                        self.skip_ws();
                        if self.peek() == Some(b',') {
                            self.pos += 1;
                            continue;
                        }
                        break;
                    }
                }
                if parsed_ok && self.peek() == Some(b')') {
                    let raw_slice = &self.input[raw_start..self.pos];
                    self.pos += 1;
                    return Ok(ctx.unit.alloc_arith(
                        ArithExpr::Call {
                            name: sym,
                            args: call_args,
                            raw_args: Some(SmallBytes::from_slice(raw_slice)),
                        },
                        self.span,
                    ));
                }
                // Fallback for `functions -Ms` raw string math arguments (e.g., `strlen(a, b c)`).
                let Some((raw_slice, next_pos)) =
                    helpers::scan_raw_call_args(self.input, saved_pos)
                else {
                    return Err(Diagnostic::new(
                        self.span,
                        "expected ')' closing math function call",
                    ));
                };
                self.pos = next_pos;
                return Ok(ctx.unit.alloc_arith(
                    ArithExpr::Call {
                        name: sym,
                        args: SmallVec::new(),
                        raw_args: Some(SmallBytes::from_slice(raw_slice)),
                    },
                    self.span,
                ));
            }
            if self.peek() == Some(b'[') {
                let lb = self.pos;
                if let Some(rb) = find_matching_bracket(self.input, lb) {
                    let sub_slice = &self.input[lb + 1..rb];
                    if let Ok(index) = parse_arith_expr(sub_slice, self.span, ctx) {
                        self.pos = rb + 1;
                        return Ok(ctx
                            .unit
                            .alloc_arith(ArithExpr::Subscript { var: sym, index }, self.span));
                    }
                    if has_exact_only_sub_flag_prefix(sub_slice) {
                        let word = parse_word_expr(sub_slice, self.span, ctx)?;
                        let word_id = ctx.unit.alloc_word(word, self.span);
                        let index = ctx.unit.alloc_arith(ArithExpr::Word(word_id), self.span);
                        self.pos = rb + 1;
                        return Ok(ctx
                            .unit
                            .alloc_arith(ArithExpr::Subscript { var: sym, index }, self.span));
                    }
                    // Zsh subscript flags or pattern subscript like `words[(ib.i.)-m|--match]`.
                    let param = parse_braced_param(&self.input[start..=rb], self.span, ctx)?;
                    let mut parts = SmallVec::new();
                    parts.push(WordPart::Param(Box::new(param)));
                    let word_id = ctx.unit.alloc_word(
                        WordExpr {
                            parts,
                            concat_override: None,
                        },
                        self.span,
                    );
                    self.pos = rb + 1;
                    return Ok(ctx.unit.alloc_arith(ArithExpr::Word(word_id), self.span));
                }
                return Err(Diagnostic::new(
                    self.span,
                    "expected ']' closing array subscript in arithmetic expression",
                ));
            }
            return Ok(ctx.unit.alloc_arith(ArithExpr::Var(sym), self.span));
        }
        if b == b'?' {
            self.pos += 1;
            let word = parse_word_expr(b"$?", self.span, ctx)?;
            let word_id = ctx.unit.alloc_word(word, self.span);
            return Ok(ctx.unit.alloc_arith(ArithExpr::Word(word_id), self.span));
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
        if self.starts_with(b"0b") || self.starts_with(b"0B") {
            self.pos += 2;
            let digits_start = self.pos;
            while self
                .input
                .get(self.pos)
                .is_some_and(|&c| matches!(c, b'0' | b'1' | b'_'))
            {
                self.pos += 1;
            }
            if self.peek().is_some_and(|c| c.is_ascii_alphanumeric()) {
                return Err(Diagnostic::new(self.span, "invalid binary integer literal"));
            }
            let cleaned = strip_underscores(&self.input[digits_start..self.pos]);
            let val = i64::from_str_radix(&cleaned, 2)
                .map_err(|_| Diagnostic::new(self.span, "invalid binary integer literal"))?;
            return Ok(ctx.unit.alloc_arith(ArithExpr::Int(val), self.span));
        }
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
            if matches!(self.peek(), Some(b'$' | b'`' | b'\'' | b'"')) {
                self.scan_embedded_word();
                let word = parse_word_expr(&self.input[start..self.pos], self.span, ctx)?;
                let wid = ctx.unit.alloc_word(word, self.span);
                return Ok(ctx.unit.alloc_arith(ArithExpr::Word(wid), self.span));
            }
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
            return Ok(ctx.unit.alloc_arith(
                ArithExpr::LeadingZeroInt(strip_underscores_bytes(&self.input[start..self.pos])),
                self.span,
            ));
        }
        let val: i64 = cleaned
            .parse()
            .map_err(|_| Diagnostic::new(self.span, "invalid decimal integer literal"))?;
        Ok(ctx.unit.alloc_arith(ArithExpr::Int(val), self.span))
    }

    fn scan_embedded_word(&mut self) {
        self.pos = scan_embedded_word_pos(self.input, self.pos);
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
