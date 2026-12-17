//! Compact recursive-descent evaluator for dynamic Zsh arithmetic strings (e.g. `[[ 2+3 -eq 5 ]]`).

use osh_sys::OsWorld;

use crate::arith::parse::{coerce_scalar_to_arith, parse_zsh_number};
use crate::arith::{ArithVal, eval_math_func};
use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates an arbitrary Zsh arithmetic expression string strictly, returning `Err` on syntax error.
pub(super) fn eval_arith_str_strict<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    depth: u8,
) -> Result<ArithVal, VmError> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(ArithVal::Int(0));
    }
    match eval_arith_str(ctx, raw, depth)? {
        Some(v) => Ok(v),
        None => {
            if raw.contains(&b')') {
                Err(VmError::Runtime(
                    "bad math expression: unexpected ')'".to_owned(),
                ))
            } else {
                Err(VmError::Runtime(format!(
                    "bad math expression: {}",
                    String::from_utf8_lossy(raw)
                )))
            }
        }
    }
}

/// Evaluates an arbitrary Zsh arithmetic expression string (operators, parens, vars, math funcs).
/// Returns `Ok(None)` when the string is not syntactically an arithmetic expression.
pub(super) fn eval_arith_str<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    depth: u8,
) -> Result<Option<ArithVal>, VmError> {
    let mut p = StrArithParser {
        raw,
        pos: 0,
        depth,
        syntax_err: false,
    };
    let val = p.parse_comma(ctx)?;
    p.skip_ws();
    if p.syntax_err || p.pos < p.raw.len() {
        return Ok(None);
    }
    Ok(Some(val))
}

struct StrArithParser<'a> {
    raw: &'a [u8],
    pos: usize,
    depth: u8,
    syntax_err: bool,
}

impl<'a> StrArithParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.raw.len() && self.raw[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.raw.get(self.pos).copied()
    }

    fn eat(&mut self, expected: &[u8]) -> bool {
        self.skip_ws();
        if self.raw[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            true
        } else {
            false
        }
    }

    fn parse_comma<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut val = self.parse_ternary(ctx)?;
        while self.eat(b",") {
            val = self.parse_ternary(ctx)?;
        }
        Ok(val)
    }

    fn parse_ternary<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let cond = self.parse_log_or(ctx)?;
        if self.eat(b"?") {
            let then_v = self.parse_comma(ctx)?;
            let _ = self.eat(b":");
            let else_v = self.parse_ternary(ctx)?;
            Ok(if cond.is_truthy() { then_v } else { else_v })
        } else {
            Ok(cond)
        }
    }

    fn parse_log_or<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_log_and(ctx)?;
        while self.eat(b"||") {
            let rhs = self.parse_log_and(ctx)?;
            lhs = ArithVal::Int(i64::from(lhs.is_truthy() || rhs.is_truthy()));
        }
        Ok(lhs)
    }

    fn parse_log_and<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_bit_or(ctx)?;
        while self.eat(b"&&") {
            let rhs = self.parse_bit_or(ctx)?;
            lhs = ArithVal::Int(i64::from(lhs.is_truthy() && rhs.is_truthy()));
        }
        Ok(lhs)
    }

    fn parse_bit_or<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_bit_xor(ctx)?;
        loop {
            self.skip_ws();
            if self.raw[self.pos..].starts_with(b"|") && !self.raw[self.pos..].starts_with(b"||") {
                self.pos += 1;
                let rhs = self.parse_bit_xor(ctx)?;
                lhs = ArithVal::Int(lhs.to_int() | rhs.to_int());
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_bit_xor<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_bit_and(ctx)?;
        while self.eat(b"^") {
            let rhs = self.parse_bit_and(ctx)?;
            lhs = ArithVal::Int(lhs.to_int() ^ rhs.to_int());
        }
        Ok(lhs)
    }

    fn parse_bit_and<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_eq(ctx)?;
        loop {
            self.skip_ws();
            if self.raw[self.pos..].starts_with(b"&") && !self.raw[self.pos..].starts_with(b"&&") {
                self.pos += 1;
                let rhs = self.parse_eq(ctx)?;
                lhs = ArithVal::Int(lhs.to_int() & rhs.to_int());
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_eq<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_rel(ctx)?;
        loop {
            if self.eat(b"==") {
                let rhs = self.parse_rel(ctx)?;
                lhs = ArithVal::Int(i64::from(cmp_eq(lhs, rhs)));
            } else if self.eat(b"!=") {
                let rhs = self.parse_rel(ctx)?;
                lhs = ArithVal::Int(i64::from(!cmp_eq(lhs, rhs)));
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_rel<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_shift(ctx)?;
        loop {
            if self.eat(b"<=") {
                let rhs = self.parse_shift(ctx)?;
                lhs = ArithVal::Int(i64::from(lhs.to_float() <= rhs.to_float()));
            } else if self.eat(b">=") {
                let rhs = self.parse_shift(ctx)?;
                lhs = ArithVal::Int(i64::from(lhs.to_float() >= rhs.to_float()));
            } else {
                self.skip_ws();
                if self.raw[self.pos..].starts_with(b"<")
                    && !self.raw[self.pos..].starts_with(b"<<")
                {
                    self.pos += 1;
                    let rhs = self.parse_shift(ctx)?;
                    lhs = ArithVal::Int(i64::from(lhs.to_float() < rhs.to_float()));
                } else if self.raw[self.pos..].starts_with(b">")
                    && !self.raw[self.pos..].starts_with(b">>")
                {
                    self.pos += 1;
                    let rhs = self.parse_shift(ctx)?;
                    lhs = ArithVal::Int(i64::from(lhs.to_float() > rhs.to_float()));
                } else {
                    break;
                }
            }
        }
        Ok(lhs)
    }

    fn parse_shift<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_add(ctx)?;
        loop {
            if self.eat(b"<<") {
                let rhs = self.parse_add(ctx)?;
                lhs = ArithVal::Int(lhs.to_int().wrapping_shl((rhs.to_int() & 63) as u32));
            } else if self.eat(b">>") {
                let rhs = self.parse_add(ctx)?;
                lhs = ArithVal::Int(lhs.to_int().wrapping_shr((rhs.to_int() & 63) as u32));
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_add<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_mul(ctx)?;
        loop {
            if self.eat(b"+") {
                let rhs = self.parse_mul(ctx)?;
                lhs = add_vals(lhs, rhs);
            } else if self.eat(b"-") {
                let rhs = self.parse_mul(ctx)?;
                lhs = sub_vals(lhs, rhs);
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_mul<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let mut lhs = self.parse_pow(ctx)?;
        loop {
            self.skip_ws();
            if self.raw[self.pos..].starts_with(b"*") && !self.raw[self.pos..].starts_with(b"**") {
                self.pos += 1;
                let rhs = self.parse_pow(ctx)?;
                lhs = mul_vals(lhs, rhs);
            } else if self.eat(b"/") {
                let rhs = self.parse_pow(ctx)?;
                if self.syntax_err {
                    return Ok(ArithVal::Int(0));
                }
                lhs = div_vals(lhs, rhs)?;
            } else if self.eat(b"%") {
                let rhs = self.parse_pow(ctx)?;
                if self.syntax_err {
                    return Ok(ArithVal::Int(0));
                }
                lhs = rem_vals(lhs, rhs)?;
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_pow<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let base = self.parse_unary(ctx)?;
        if self.eat(b"**") {
            let exp = self.parse_pow(ctx)?;
            if matches!(base, ArithVal::Float(_)) || matches!(exp, ArithVal::Float(_)) {
                Ok(ArithVal::Float(base.to_float().powf(exp.to_float())))
            } else {
                let e = exp.to_int();
                if e < 0 {
                    return Err(VmError::Runtime(
                        "negative exponent in integer power".to_owned(),
                    ));
                }
                Ok(ArithVal::Int(pow_wrapping(base.to_int(), e as u64)))
            }
        } else {
            Ok(base)
        }
    }

    fn parse_unary<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        match self.peek() {
            Some(b'+') => {
                self.pos += 1;
                self.parse_unary(ctx)
            }
            Some(b'-') => {
                self.pos += 1;
                let v = self.parse_unary(ctx)?;
                Ok(if v.is_float() {
                    ArithVal::Float(-v.to_float())
                } else {
                    ArithVal::Int(v.to_int().wrapping_neg())
                })
            }
            Some(b'!') => {
                self.pos += 1;
                let v = self.parse_unary(ctx)?;
                Ok(ArithVal::Int(i64::from(!v.is_truthy())))
            }
            Some(b'~') => {
                self.pos += 1;
                let v = self.parse_unary(ctx)?;
                Ok(ArithVal::Int(!v.to_int()))
            }
            _ => self.parse_primary(ctx),
        }
    }

    fn parse_primary<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        ctx: &mut ExecCtx<'_, W, B>,
    ) -> Result<ArithVal, VmError> {
        let Some(b) = self.peek() else {
            self.syntax_err = true;
            return Ok(ArithVal::Int(0));
        };
        if b == b'(' {
            self.pos += 1;
            let val = self.parse_comma(ctx)?;
            let _ = self.eat(b")");
            return Ok(val);
        }
        if b.is_ascii_digit() || b == b'.' {
            let start = self.pos;
            while self.pos < self.raw.len()
                && (self.raw[self.pos].is_ascii_alphanumeric()
                    || matches!(self.raw[self.pos], b'_' | b'.' | b'#'))
            {
                if matches!(self.raw[self.pos], b'e' | b'E')
                    && matches!(self.raw.get(self.pos + 1), Some(b'+' | b'-'))
                    && !self.raw[start..self.pos].contains(&b'#')
                    && !self.raw[start..self.pos].starts_with(b"0x")
                    && !self.raw[start..self.pos].starts_with(b"0X")
                {
                    self.pos += 2;
                    continue;
                }
                self.pos += 1;
            }
            let num = parse_zsh_number(&self.raw[start..self.pos]).unwrap_or(ArithVal::Int(0));
            return Ok(if ctx.state.hot_opt(osh_state::HotOptions::FORCE_FLOAT) {
                ArithVal::Float(num.to_float())
            } else {
                num
            });
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = self.pos;
            while self.pos < self.raw.len()
                && (self.raw[self.pos].is_ascii_alphanumeric() || self.raw[self.pos] == b'_')
            {
                self.pos += 1;
            }
            let ident = &self.raw[start..self.pos];
            if self.eat(b"(") {
                if ident == b"rand48" {
                    let arg_start = self.pos;
                    let mut paren_depth = 1usize;
                    while self.pos < self.raw.len() && paren_depth > 0 {
                        match self.raw[self.pos] {
                            b'(' => paren_depth += 1,
                            b')' => paren_depth -= 1,
                            _ => {}
                        }
                        if paren_depth > 0 {
                            self.pos += 1;
                        }
                    }
                    if paren_depth != 0 {
                        self.syntax_err = true;
                        return Ok(ArithVal::Int(0));
                    }
                    let raw_arg = &self.raw[arg_start..self.pos];
                    self.pos += 1;
                    if !ctx.state.modules.is_loaded(b"zsh/mathfunc") {
                        return Err(VmError::Runtime("unknown function: rand48".to_owned()));
                    }
                    return crate::arith::eval_rand48(ctx, raw_arg);
                }
                let mut args = Vec::new();
                if self.peek() != Some(b')') {
                    loop {
                        args.push(self.parse_ternary(ctx)?);
                        if !self.eat(b",") {
                            break;
                        }
                    }
                }
                if !self.eat(b")") {
                    self.syntax_err = true;
                    return Ok(ArithVal::Int(0));
                }
                if !ctx.state.modules.is_loaded(b"zsh/mathfunc") {
                    return Err(VmError::Runtime(format!(
                        "unknown function: {}",
                        String::from_utf8_lossy(ident)
                    )));
                }
                return eval_math_func(ident, &args);
            }
            return coerce_scalar_to_arith(ctx, ident, self.depth + 1);
        }
        self.syntax_err = true;
        Ok(ArithVal::Int(0))
    }
}

fn cmp_eq(a: ArithVal, b: ArithVal) -> bool {
    if matches!(a, ArithVal::Float(_)) || matches!(b, ArithVal::Float(_)) {
        a.to_float() == b.to_float()
    } else {
        a.to_int() == b.to_int()
    }
}

fn add_vals(a: ArithVal, b: ArithVal) -> ArithVal {
    if matches!(a, ArithVal::Float(_)) || matches!(b, ArithVal::Float(_)) {
        ArithVal::Float(a.to_float() + b.to_float())
    } else {
        ArithVal::Int(a.to_int().wrapping_add(b.to_int()))
    }
}

fn sub_vals(a: ArithVal, b: ArithVal) -> ArithVal {
    if matches!(a, ArithVal::Float(_)) || matches!(b, ArithVal::Float(_)) {
        ArithVal::Float(a.to_float() - b.to_float())
    } else {
        ArithVal::Int(a.to_int().wrapping_sub(b.to_int()))
    }
}

fn mul_vals(a: ArithVal, b: ArithVal) -> ArithVal {
    if matches!(a, ArithVal::Float(_)) || matches!(b, ArithVal::Float(_)) {
        ArithVal::Float(a.to_float() * b.to_float())
    } else {
        ArithVal::Int(a.to_int().wrapping_mul(b.to_int()))
    }
}

fn div_vals(a: ArithVal, b: ArithVal) -> Result<ArithVal, VmError> {
    if a.is_float() || b.is_float() {
        Ok(ArithVal::Float(a.to_float() / b.to_float()))
    } else {
        let bv = b.to_int();
        if bv == 0 {
            Err(VmError::Runtime("division by zero".to_owned()))
        } else {
            Ok(ArithVal::Int(a.to_int().wrapping_div(bv)))
        }
    }
}

fn rem_vals(a: ArithVal, b: ArithVal) -> Result<ArithVal, VmError> {
    if a.is_float() || b.is_float() {
        Ok(ArithVal::Float(a.to_float() % b.to_float()))
    } else {
        let bv = b.to_int();
        if bv == 0 {
            Err(VmError::Runtime("division by zero".to_owned()))
        } else {
            Ok(ArithVal::Int(a.to_int().wrapping_rem(bv)))
        }
    }
}

fn pow_wrapping(mut base: i64, mut exp: u64) -> i64 {
    let mut acc: i64 = 1;
    while exp > 0 {
        if (exp & 1) != 0 {
            acc = acc.wrapping_mul(base);
        }
        exp >>= 1;
        if exp > 0 {
            base = base.wrapping_mul(base);
        }
    }
    acc
}
