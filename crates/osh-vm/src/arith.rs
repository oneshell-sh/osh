//! Full Zsh/POSIX arithmetic expression evaluator (`(( ... ))`, `$(( ... ))`, subscripts).

mod parse;

use osh_core::{SmallBytes, Symbol};
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, HirUnit};
use osh_state::Value;
use osh_sys::OsWorld;

pub(crate) use crate::arith::parse::{coerce_scalar_to_arith, eval_assoc_key};
use crate::arith::parse::{read_subscript_arith, read_var_arith, write_arith_target};
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluated numeric value inside a shell arithmetic expression.
#[derive(Copy, Clone, PartialEq, Debug)]
pub enum ArithVal {
    Int(i64),
    Float(f64),
}

impl ArithVal {
    /// Returns `true` when the value is non-zero.
    #[inline]
    #[must_use]
    pub fn is_truthy(self) -> bool {
        match self {
            Self::Int(n) => n != 0,
            Self::Float(f) => f != 0.0,
        }
    }

    /// Coerces the value to a 64-bit signed integer.
    #[inline]
    #[must_use]
    pub const fn to_int(self) -> i64 {
        match self {
            Self::Int(n) => n,
            Self::Float(f) => f as i64,
        }
    }

    /// Coerces the value to a 64-bit IEEE-754 float.
    #[inline]
    #[must_use]
    pub const fn to_float(self) -> f64 {
        match self {
            Self::Int(n) => n as f64,
            Self::Float(f) => f,
        }
    }

    /// Converts this arithmetic result into a [`Value`].
    #[inline]
    #[must_use]
    pub const fn to_value(self) -> Value {
        match self {
            Self::Int(n) => Value::Integer(n),
            Self::Float(f) => Value::Float(f),
        }
    }

    /// Formats this arithmetic result as shell scalar bytes.
    #[must_use]
    pub fn to_small_bytes(self) -> SmallBytes {
        match self {
            Self::Int(n) => SmallBytes::from(n.to_string()),
            Self::Float(f) => {
                if f.fract() == 0.0 && f.is_finite() && f.abs() < 1e15 {
                    SmallBytes::from(format!("{f:.1}"))
                } else {
                    SmallBytes::from(format!("{f}"))
                }
            }
        }
    }
}

/// Evaluates an [`ArithExpr`] in `unit` using Zsh/POSIX integer and floating-point semantics.
///
/// # Errors
///
/// Returns [`VmError`] on division/remainder by zero, overflow, invalid bitwise float use,
/// readonly variable assignment, or invalid HIR handle.
pub fn eval_arith<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: ArithId,
) -> Result<ArithVal, VmError> {
    let expr = unit
        .arith(id)
        .ok_or_else(|| VmError::Runtime(format!("invalid arith handle {id}")))?
        .0
        .clone();

    match expr {
        ArithExpr::Int(n) => Ok(ArithVal::Int(n)),
        ArithExpr::Float(f) => Ok(ArithVal::Float(f)),
        ArithExpr::Var(sym) => read_var_arith(ctx, sym, 0),
        ArithExpr::Subscript { var, index } => read_subscript_arith(ctx, unit, var, index),
        ArithExpr::Word(word_id) => {
            let expanded = expand_word_scalar(ctx, unit, word_id)?;
            coerce_scalar_to_arith(ctx, expanded.as_bytes(), 0)
        }
        ArithExpr::Unary { op, expr } => eval_unary(ctx, unit, op, expr),
        ArithExpr::Binary { op, lhs, rhs } => eval_binary(ctx, unit, op, lhs, rhs),
        ArithExpr::Assign {
            op,
            target,
            index,
            value,
        } => eval_assign(ctx, unit, op, target, index, value),
        ArithExpr::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            if eval_arith(ctx, unit, cond)?.is_truthy() {
                eval_arith(ctx, unit, then_expr)
            } else {
                eval_arith(ctx, unit, else_expr)
            }
        }
        ArithExpr::Comma { lhs, rhs } => {
            let _ = eval_arith(ctx, unit, lhs)?;
            eval_arith(ctx, unit, rhs)
        }
        ArithExpr::PreInc { var, index } => eval_inc_dec(ctx, unit, var, index, 1, true),
        ArithExpr::PreDec { var, index } => eval_inc_dec(ctx, unit, var, index, -1, true),
        ArithExpr::PostInc { var, index } => eval_inc_dec(ctx, unit, var, index, 1, false),
        ArithExpr::PostDec { var, index } => eval_inc_dec(ctx, unit, var, index, -1, false),
    }
}

fn eval_unary<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: ArithUnaryOp,
    expr: ArithId,
) -> Result<ArithVal, VmError> {
    let v = eval_arith(ctx, unit, expr)?;
    match op {
        ArithUnaryOp::Plus => Ok(v),
        ArithUnaryOp::Neg => Ok(match v {
            ArithVal::Int(n) => ArithVal::Int(n.wrapping_neg()),
            ArithVal::Float(f) => ArithVal::Float(-f),
        }),
        ArithUnaryOp::BitNot => match v {
            ArithVal::Int(n) => Ok(ArithVal::Int(!n)),
            ArithVal::Float(_) => Err(VmError::Runtime(
                "bitwise complement requires integer operand".to_owned(),
            )),
        },
        ArithUnaryOp::LogNot => Ok(ArithVal::Int(i64::from(!v.is_truthy()))),
    }
}

fn eval_binary<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: ArithBinOp,
    lhs_id: ArithId,
    rhs_id: ArithId,
) -> Result<ArithVal, VmError> {
    match op {
        ArithBinOp::LogAnd => {
            let l = eval_arith(ctx, unit, lhs_id)?;
            if !l.is_truthy() {
                return Ok(ArithVal::Int(0));
            }
            let r = eval_arith(ctx, unit, rhs_id)?;
            return Ok(ArithVal::Int(i64::from(r.is_truthy())));
        }
        ArithBinOp::LogOr => {
            let l = eval_arith(ctx, unit, lhs_id)?;
            if l.is_truthy() {
                return Ok(ArithVal::Int(1));
            }
            let r = eval_arith(ctx, unit, rhs_id)?;
            return Ok(ArithVal::Int(i64::from(r.is_truthy())));
        }
        _ => {}
    }

    let lhs = eval_arith(ctx, unit, lhs_id)?;
    let rhs = eval_arith(ctx, unit, rhs_id)?;
    apply_binary_op(op, lhs, rhs)
}

fn apply_binary_op(op: ArithBinOp, lhs: ArithVal, rhs: ArithVal) -> Result<ArithVal, VmError> {
    if matches!(lhs, ArithVal::Float(_)) || matches!(rhs, ArithVal::Float(_)) {
        let a = lhs.to_float();
        let b = rhs.to_float();
        return match op {
            ArithBinOp::Add => Ok(ArithVal::Float(a + b)),
            ArithBinOp::Sub => Ok(ArithVal::Float(a - b)),
            ArithBinOp::Mul => Ok(ArithVal::Float(a * b)),
            ArithBinOp::Div => {
                if b == 0.0 {
                    Err(VmError::Runtime("division by zero".to_owned()))
                } else {
                    Ok(ArithVal::Float(a / b))
                }
            }
            ArithBinOp::Rem => {
                if b == 0.0 {
                    Err(VmError::Runtime("division by zero".to_owned()))
                } else {
                    Ok(ArithVal::Float(a % b))
                }
            }
            ArithBinOp::Pow => Ok(ArithVal::Float(a.powf(b))),
            ArithBinOp::Eq => Ok(ArithVal::Int(i64::from(a == b))),
            ArithBinOp::Ne => Ok(ArithVal::Int(i64::from(a != b))),
            ArithBinOp::Lt => Ok(ArithVal::Int(i64::from(a < b))),
            ArithBinOp::Le => Ok(ArithVal::Int(i64::from(a <= b))),
            ArithBinOp::Gt => Ok(ArithVal::Int(i64::from(a > b))),
            ArithBinOp::Ge => Ok(ArithVal::Int(i64::from(a >= b))),
            ArithBinOp::Shl
            | ArithBinOp::Shr
            | ArithBinOp::BitAnd
            | ArithBinOp::BitXor
            | ArithBinOp::BitOr => Err(VmError::Runtime(
                "bitwise operation requires integer operands".to_owned(),
            )),
            ArithBinOp::LogAnd | ArithBinOp::LogOr => {
                unreachable!("short-circuit logical ops handled earlier")
            }
        };
    }

    let a = lhs.to_int();
    let b = rhs.to_int();
    match op {
        ArithBinOp::Add => Ok(ArithVal::Int(a.wrapping_add(b))),
        ArithBinOp::Sub => Ok(ArithVal::Int(a.wrapping_sub(b))),
        ArithBinOp::Mul => Ok(ArithVal::Int(a.wrapping_mul(b))),
        ArithBinOp::Div => {
            if b == 0 {
                Err(VmError::Runtime("division by zero".to_owned()))
            } else {
                a.checked_div(b)
                    .map(ArithVal::Int)
                    .ok_or_else(|| VmError::Runtime("integer overflow in division".to_owned()))
            }
        }
        ArithBinOp::Rem => {
            if b == 0 {
                Err(VmError::Runtime("division by zero".to_owned()))
            } else {
                a.checked_rem(b)
                    .map(ArithVal::Int)
                    .ok_or_else(|| VmError::Runtime("integer overflow in remainder".to_owned()))
            }
        }
        ArithBinOp::Pow => {
            if b < 0 {
                return Err(VmError::Runtime(
                    "negative exponent in integer power".to_owned(),
                ));
            }
            Ok(ArithVal::Int(int_pow_wrapping(a, b as u64)))
        }
        ArithBinOp::Shl => Ok(ArithVal::Int(a.wrapping_shl((b & 63) as u32))),
        ArithBinOp::Shr => Ok(ArithVal::Int(a.wrapping_shr((b & 63) as u32))),
        ArithBinOp::BitAnd => Ok(ArithVal::Int(a & b)),
        ArithBinOp::BitXor => Ok(ArithVal::Int(a ^ b)),
        ArithBinOp::BitOr => Ok(ArithVal::Int(a | b)),
        ArithBinOp::Eq => Ok(ArithVal::Int(i64::from(a == b))),
        ArithBinOp::Ne => Ok(ArithVal::Int(i64::from(a != b))),
        ArithBinOp::Lt => Ok(ArithVal::Int(i64::from(a < b))),
        ArithBinOp::Le => Ok(ArithVal::Int(i64::from(a <= b))),
        ArithBinOp::Gt => Ok(ArithVal::Int(i64::from(a > b))),
        ArithBinOp::Ge => Ok(ArithVal::Int(i64::from(a >= b))),
        ArithBinOp::LogAnd | ArithBinOp::LogOr => {
            unreachable!("short-circuit logical ops handled earlier")
        }
    }
}

fn eval_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: ArithAssignOp,
    target: Symbol,
    index: Option<ArithId>,
    value_id: ArithId,
) -> Result<ArithVal, VmError> {
    let rhs = eval_arith(ctx, unit, value_id)?;
    let result = match op {
        ArithAssignOp::Assign => rhs,
        other => {
            let cur = match index {
                Some(idx_id) => read_subscript_arith(ctx, unit, target, idx_id)?,
                None => read_var_arith(ctx, target, 0)?,
            };
            let bin = match other {
                ArithAssignOp::AddAssign => ArithBinOp::Add,
                ArithAssignOp::SubAssign => ArithBinOp::Sub,
                ArithAssignOp::MulAssign => ArithBinOp::Mul,
                ArithAssignOp::DivAssign => ArithBinOp::Div,
                ArithAssignOp::RemAssign => ArithBinOp::Rem,
                ArithAssignOp::ShlAssign => ArithBinOp::Shl,
                ArithAssignOp::ShrAssign => ArithBinOp::Shr,
                ArithAssignOp::BitAndAssign => ArithBinOp::BitAnd,
                ArithAssignOp::BitXorAssign => ArithBinOp::BitXor,
                ArithAssignOp::BitOrAssign => ArithBinOp::BitOr,
                ArithAssignOp::Assign => unreachable!(),
            };
            apply_binary_op(bin, cur, rhs)?
        }
    };
    write_arith_target(ctx, unit, target, index, result)
}

fn eval_inc_dec<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: Option<ArithId>,
    delta: i64,
    is_pre: bool,
) -> Result<ArithVal, VmError> {
    let cur = match index {
        Some(idx_id) => read_subscript_arith(ctx, unit, var, idx_id)?,
        None => read_var_arith(ctx, var, 0)?,
    };
    let next = match cur {
        ArithVal::Int(n) => ArithVal::Int(n.wrapping_add(delta)),
        ArithVal::Float(f) => ArithVal::Float(f + delta as f64),
    };
    let stored = write_arith_target(ctx, unit, var, index, next)?;
    Ok(if is_pre { stored } else { cur })
}

fn int_pow_wrapping(mut base: i64, mut exp: u64) -> i64 {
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
