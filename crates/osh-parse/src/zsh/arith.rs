mod helpers;

use crate::Diagnostic;
use crate::arith::{ArithOperator, c_precedence, zsh_precedence};
use osh_core::{SmallBytes, Span, Symbol};
use osh_hir::{
    ArithBinOp, ArithExpr, ArithId, ArithNumberFormat, ArithOutput, ArithUnaryOp, WordExpr,
    WordPart,
};
use smallvec::SmallVec;

use crate::zsh::arith::helpers::{
    decode_hash_hash_expr, encode_leading_zero_int, has_c_prec_sensitive_ops,
    has_exact_only_sub_flag_prefix, needs_dynamic_word_expansion, parse_output_format,
    scan_embedded_word_pos, strip_underscores, trailing_arith_diagnostic,
    unexpected_primary_diagnostic,
};
use crate::zsh::param::parse_braced_param;
use crate::zsh::word::{SCAN, WordCtx, parse_word_expr, parse_word_no_glob};

const MAX_ARITH_NESTING: u16 = 512;
const RECURSION_ERR: &str = "expression recursion level exceeded";

/// Parses a top-level Zsh `$((...))` / `((...))` expression, deferring math syntax errors
/// into [`ArithExpr::Error`] so they fail at runtime with exit status `1` (matching Zsh).
pub(crate) fn parse_arith_expr_deferred(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> ArithId {
    parse_arith_expr(input, span, ctx).unwrap_or_else(|diag| {
        ctx.unit
            .alloc_arith(ArithExpr::Error(SmallBytes::from(diag.message)), span)
    })
}

pub(crate) fn parse_arith_expr(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    parse_arith_expr_mode(input, span, ctx, true)
}

pub(crate) fn parse_arith_expr_mode(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    allow_dynamic: bool,
) -> Result<ArithId, Diagnostic> {
    parse_arith_expr_nested(input, span, ctx, allow_dynamic, 0)
}

fn parse_arith_expr_nested(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    allow_dynamic: bool,
    nesting: u16,
) -> Result<ArithId, Diagnostic> {
    if nesting >= MAX_ARITH_NESTING {
        return Err(Diagnostic::new(span, RECURSION_ERR));
    }
    let parse = |c_precedences, ctx: &mut WordCtx<'_, '_>| {
        let mut p = ArithParser {
            input,
            pos: 0,
            span,
            c_precedences,
            is_posix: ctx.view.options.dialect == osh_core::DialectId::Posix,
            allow_dynamic,
            format: FormatSeen::default(),
            format_error: None,
            nesting,
        };
        let parsed = p.parse_whole(ctx);
        p.format_error
            .map_or(parsed, |msg| Err(Diagnostic::new(span, msg)))
    };
    let zsh_id = parse(false, ctx)?;
    if has_c_prec_sensitive_ops(input)
        && let Ok(c_id) = parse(true, ctx)
    {
        ctx.unit.arith_c_prec.push((zsh_id, c_id));
    }
    Ok(zsh_id)
}

/// The parts of an expression read so far that say how to show numbers.
#[derive(Copy, Clone, Default)]
struct FormatSeen {
    literal_base: Option<u8>,
    output: Option<ArithOutput>,
}

struct ArithParser<'a> {
    input: &'a [u8],
    pos: usize,
    span: Span,
    c_precedences: bool,
    is_posix: bool,
    allow_dynamic: bool,
    format: FormatSeen,
    format_error: Option<String>,
    nesting: u16,
}

impl<'a> ArithParser<'a> {
    fn nested<T>(
        &mut self,
        ctx: &mut WordCtx<'_, '_>,
        parse: impl FnOnce(&mut Self, &mut WordCtx<'_, '_>) -> Result<T, Diagnostic>,
    ) -> Result<T, Diagnostic> {
        if self.nesting >= MAX_ARITH_NESTING {
            return Err(Diagnostic::new(self.span, RECURSION_ERR));
        }
        self.nesting += 1;
        let res = parse(self, ctx);
        self.nesting -= 1;
        res
    }
    fn parse_whole(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        let span = self.span;
        self.skip_ws();
        if self.pos >= self.input.len() {
            let zero = ctx.unit.alloc_arith(ArithExpr::Int(0), span);
            return Ok(self.finish(ctx, zero));
        }
        if self.allow_dynamic && needs_dynamic_word_expansion(&self.input[self.pos..]) {
            // The expanded text is parsed again, with its output format.
            let word = parse_word_no_glob(self.input, span, ctx)?;
            let wid = ctx.unit.alloc_word(word, span);
            return Ok(ctx.unit.alloc_arith(ArithExpr::Dynamic(wid), span));
        }
        let mut expr = self.parse_comma(ctx)?;
        if self.allow_dynamic {
            loop {
                self.skip_ws();
                let lhs_is_word = matches!(ctx.unit.arith(expr), Some((ArithExpr::Word(_), _)));
                if self.peek() == Some(b'$') || (lhs_is_word && self.pos < self.input.len()) {
                    let rhs = self.parse_comma(ctx)?;
                    expr = ctx
                        .unit
                        .alloc_arith(ArithExpr::Comma { lhs: expr, rhs }, span);
                } else {
                    break;
                }
            }
        }
        self.skip_ws();
        if self.pos < self.input.len() {
            return Err(trailing_arith_diagnostic(span, &self.input[self.pos..]));
        }
        Ok(self.finish(ctx, expr))
    }

    /// Applies the output format to the value of the whole expression.
    fn finish(&self, ctx: &mut WordCtx<'_, '_>, expr: ArithId) -> ArithId {
        self.note_format(ctx, expr);
        match self.format.output {
            Some(output) => ctx
                .unit
                .alloc_arith(ArithExpr::Format { output, expr }, self.span),
            None => expr,
        }
    }

    /// Records the number format that applies when node `id` is evaluated.
    fn note_format(&self, ctx: &mut WordCtx<'_, '_>, id: ArithId) {
        let FormatSeen {
            literal_base,
            output,
        } = self.format;
        if literal_base.is_none() && output.is_none() {
            return;
        }
        let formats = &mut ctx.unit.arith_formats;
        if let Err(at) = formats.binary_search_by_key(&id, |f| f.id) {
            formats.insert(
                at,
                ArithNumberFormat {
                    id,
                    literal_base,
                    output,
                },
            );
        }
    }

    fn alloc_store(&self, ctx: &mut WordCtx<'_, '_>, expr: ArithExpr) -> ArithId {
        let id = ctx.unit.alloc_arith(expr, self.span);
        self.note_format(ctx, id);
        id
    }

    /// Skips blanks and output formats (`[#16]`), which Zsh takes anywhere between two tokens.
    fn skip_ws(&mut self) {
        loop {
            let rest = &self.input[self.pos..];
            self.pos += rest
                .iter()
                .take_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .count();
            if !self.starts_with(b"[#") {
                return;
            }
            let Some(end) = SCAN.find_matching_bracket(self.input, self.pos) else {
                return;
            };
            match parse_output_format(&self.input[self.pos + 2..end]) {
                Ok(output) => self.format.output = Some(output),
                Err(message) => {
                    self.format_error.get_or_insert(message);
                }
            }
            self.pos = end + 1;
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
        if let Some((ArithOperator::Assign(op), len)) = self.peek_operator() {
            self.pos += len;
            let value = self.nested(ctx, Self::parse_assign)?;
            if let Ok((target, index)) = extract_lvalue(ctx, lhs, self.span) {
                let store = ArithExpr::Assign {
                    op,
                    target,
                    index,
                    value,
                };
                return Ok(self.alloc_store(ctx, store));
            }
            if matches!(ctx.unit.arith(lhs), Some((ArithExpr::Word(_), _))) {
                return Ok(ctx
                    .unit
                    .alloc_arith(ArithExpr::Comma { lhs, rhs: value }, self.span));
            }
            return Err(Diagnostic::new(self.span, "lvalue required"));
        }
        Ok(lhs)
    }

    /// Returns the operator here and its length, except for `++` and `--`.
    fn peek_operator(&self) -> Option<(ArithOperator, usize)> {
        let rest = &self.input[self.pos..];
        if matches!(rest, [b'+', b'+', ..] | [b'-', b'-', ..]) {
            return None;
        }
        ArithOperator::read(rest, true)
    }

    fn parse_ternary(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        let cond = self.parse_binary(1, ctx)?;
        self.skip_ws();
        if self.peek() == Some(b'?') {
            self.pos += 1;
            let then_expr = self.nested(ctx, Self::parse_comma)?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(Diagnostic::new(self.span, "':' expected"));
            }
            self.pos += 1;
            let else_expr = self.nested(ctx, Self::parse_ternary)?;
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
            let Some((ArithOperator::Binary(op), len)) = self.peek_operator() else {
                break;
            };
            let precedence = if self.c_precedences {
                c_precedence(op)
            } else {
                zsh_precedence(op)
            };
            if precedence < min_prec {
                break;
            }
            self.pos += len;
            let next_min = precedence + u8::from(op != ArithBinOp::Pow);
            let rhs = self.nested(ctx, |p, c| p.parse_binary(next_min, c))?;
            lhs = ctx
                .unit
                .alloc_arith(ArithExpr::Binary { op, lhs, rhs }, self.span);
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        self.skip_ws();
        if self.starts_with(b"++") {
            self.pos += 2;
            let operand = self.parse_postfix(ctx)?;
            let (var, index) = extract_lvalue(ctx, operand, self.span)?;
            return Ok(self.alloc_store(ctx, ArithExpr::PreInc { var, index }));
        }
        if self.starts_with(b"--") {
            self.pos += 2;
            let operand = self.parse_postfix(ctx)?;
            let (var, index) = extract_lvalue(ctx, operand, self.span)?;
            return Ok(self.alloc_store(ctx, ArithExpr::PreDec { var, index }));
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
            let Some((expr, consumed)) = decode_hash_hash_expr(&self.input[self.pos..]) else {
                return Err(Diagnostic::new(self.span, "character missing after ##"));
            };
            self.pos += consumed;
            return Ok(ctx.unit.alloc_arith(expr, self.span));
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
            let expr = self.nested(ctx, Self::parse_unary)?;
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
            let expr = self.nested(ctx, Self::parse_unary)?;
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
            return Ok(self.alloc_store(ctx, ArithExpr::PostInc { var, index }));
        }
        if self.starts_with(b"--") {
            self.pos += 2;
            let (var, index) = extract_lvalue(ctx, expr, self.span)?;
            return Ok(self.alloc_store(ctx, ArithExpr::PostDec { var, index }));
        }
        Ok(expr)
    }

    fn parse_primary(&mut self, ctx: &mut WordCtx<'_, '_>) -> Result<ArithId, Diagnostic> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(Diagnostic::new(
                self.span,
                "operand expected at end of string",
            ));
        };
        if b == b'(' {
            self.pos += 1;
            let inner = self.nested(ctx, Self::parse_comma)?;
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
            let ident = &self.input[start..self.pos];
            // `a[#b]` is a subscript.
            if self.peek() != Some(b'[') {
                self.skip_ws();
            }
            if ctx.view.options.dialect == osh_core::DialectId::Zsh
                && self.peek() == Some(b'[')
                && (ident.eq_ignore_ascii_case(b"inf") || ident.eq_ignore_ascii_case(b"nan"))
            {
                return Err(Diagnostic::new(self.span, "bad base syntax"));
            }
            let sym = ctx.interner.intern(ident);
            if self.peek() == Some(b'(') {
                self.pos += 1;
                let raw_start = self.pos;
                let saved_pos = self.pos;
                let mut call_args: SmallVec<[ArithId; 2]> = SmallVec::new();
                // Zsh evaluates the arguments as expressions of their own.
                let format = std::mem::take(&mut self.format);
                self.skip_ws();
                let mut parsed_ok = true;
                if self.peek() != Some(b')') {
                    loop {
                        match self.nested(ctx, Self::parse_assign) {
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
                self.format = format;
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
                if let Some(rb) = SCAN.find_matching_bracket(self.input, lb) {
                    let sub_slice = &self.input[lb + 1..rb];
                    match self.nested(ctx, |p, c| {
                        parse_arith_expr_nested(sub_slice, p.span, c, true, p.nesting)
                    }) {
                        Ok(index) => {
                            self.pos = rb + 1;
                            return Ok(ctx
                                .unit
                                .alloc_arith(ArithExpr::Subscript { var: sym, index }, self.span));
                        }
                        Err(diag) if diag.message == RECURSION_ERR => return Err(diag),
                        Err(_) => {}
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
        if self.allow_dynamic && matches!(b, b'$' | b'`' | b'\'' | b'"') {
            let start = self.pos;
            self.scan_embedded_word();
            let raw = &self.input[start..self.pos];
            let word = parse_word_expr(raw, self.span, ctx)?;
            let word_id = ctx.unit.alloc_word(word, self.span);
            return Ok(ctx.unit.alloc_arith(ArithExpr::Word(word_id), self.span));
        }
        Err(unexpected_primary_diagnostic(
            self.span,
            &self.input[self.pos..],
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
            let cleaned = strip_underscores(&self.input[digits_start..self.pos]);
            let val = if cleaned.is_empty() {
                0
            } else {
                i64::from_str_radix(&cleaned, 2)
                    .map_err(|_| Diagnostic::new(self.span, "invalid binary integer literal"))?
            };
            self.format.literal_base = Some(2);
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
            let val = if cleaned.is_empty() {
                0
            } else {
                i64::from_str_radix(&cleaned, 16)
                    .map_err(|_| Diagnostic::new(self.span, "invalid hex integer literal"))?
            };
            self.format.literal_base = Some(16);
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
                    format!("invalid base (must be 2 to 36 inclusive): {base}"),
                ));
            }
            self.pos += 1;
            self.format.literal_base = u8::try_from(base).ok();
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
                .is_some_and(|&c| c == b'_' || (c as char).is_digit(base))
            {
                self.pos += 1;
            }
            let cleaned = strip_underscores(&self.input[digits_start..self.pos]);
            let val = if cleaned.is_empty() {
                0
            } else {
                i64::from_str_radix(&cleaned, base)
                    .map_err(|_| Diagnostic::new(self.span, "invalid base#num integer literal"))?
            };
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
                ArithExpr::LeadingZeroInt(encode_leading_zero_int(self.input, start, self.pos)),
                self.span,
            ));
        }
        let val = cleaned
            .parse::<i64>()
            .map_err(|_| Diagnostic::new(self.span, "invalid decimal integer literal"))?;
        Ok(ctx.unit.alloc_arith(ArithExpr::Int(val), self.span))
    }

    fn scan_embedded_word(&mut self) {
        self.pos = scan_embedded_word_pos(self.input, self.pos, self.is_posix);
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
        _ => Err(Diagnostic::new(span, "lvalue required")),
    }
}
