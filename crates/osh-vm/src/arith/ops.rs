//! Binary operators on evaluated operands.

use osh_hir::{ArithBinOp, ArithId, HirUnit};

use crate::arith::ArithVal;
use crate::error::VmError;

/// Why an operator has no result.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum ArithFault {
    DivisionByZero,
    NegativeExponent,
    FloatOperand,
}

impl ArithFault {
    /// Reports the fault of operator `id`, with the text the Bash parser kept for it.
    pub(super) fn at(self, unit: &HirUnit, id: ArithId) -> VmError {
        let Some(source) = unit.arith_text(id) else {
            return VmError::Arith(
                match self {
                    Self::DivisionByZero => "division by zero",
                    Self::NegativeExponent => "negative exponent in integer power",
                    Self::FloatOperand => "bitwise operation requires integer operands",
                }
                .to_owned(),
            );
        };
        let message = match self {
            Self::DivisionByZero => "division by 0",
            Self::NegativeExponent => "exponent less than 0",
            Self::FloatOperand => "arithmetic syntax error",
        };
        VmError::Arith(source.describe(message))
    }
}

/// Evaluates operator `id` of `unit` on its operands.
pub(super) fn eval_binary_op(
    unit: &HirUnit,
    id: ArithId,
    op: ArithBinOp,
    lhs: ArithVal,
    rhs: ArithVal,
) -> Result<ArithVal, VmError> {
    match apply_binary_op(op, lhs, rhs) {
        // Zsh, whose parser keeps no text for errors, goes on with floating-point numbers.
        Err(ArithFault::NegativeExponent) if unit.arith_text(id).is_none() => {
            Ok(ArithVal::Float(lhs.to_float().powf(rhs.to_float())))
        }
        result => result.map_err(|fault| fault.at(unit, id)),
    }
}

/// Applies a binary operator to operands that have both been evaluated.
fn apply_binary_op(op: ArithBinOp, lhs: ArithVal, rhs: ArithVal) -> Result<ArithVal, ArithFault> {
    let truth = match op {
        ArithBinOp::LogAnd => Some(lhs.is_truthy() && rhs.is_truthy()),
        ArithBinOp::LogOr => Some(lhs.is_truthy() || rhs.is_truthy()),
        ArithBinOp::LogXor => Some(lhs.is_truthy() != rhs.is_truthy()),
        _ => None,
    };
    if let Some(truth) = truth {
        return Ok(ArithVal::Int(i64::from(truth)));
    }
    if lhs.is_float() || rhs.is_float() {
        let a = lhs.to_float();
        let b = rhs.to_float();
        return match op {
            ArithBinOp::Add => Ok(ArithVal::Float(a + b)),
            ArithBinOp::Sub => Ok(ArithVal::Float(a - b)),
            ArithBinOp::Mul => Ok(ArithVal::Float(a * b)),
            ArithBinOp::Div => Ok(ArithVal::Float(a / b)),
            ArithBinOp::Rem => Ok(ArithVal::Float(a % b)),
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
            | ArithBinOp::BitOr => Err(ArithFault::FloatOperand),
            ArithBinOp::LogAnd | ArithBinOp::LogOr | ArithBinOp::LogXor => {
                unreachable!("logical operators have been handled")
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
                Err(ArithFault::DivisionByZero)
            } else {
                Ok(ArithVal::Int(a.wrapping_div(b)))
            }
        }
        ArithBinOp::Rem => {
            if b == 0 {
                Err(ArithFault::DivisionByZero)
            } else {
                Ok(ArithVal::Int(a.wrapping_rem(b)))
            }
        }
        ArithBinOp::Pow => {
            if b < 0 {
                return Err(ArithFault::NegativeExponent);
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
        ArithBinOp::LogAnd | ArithBinOp::LogOr | ArithBinOp::LogXor => {
            unreachable!("logical operators have been handled")
        }
    }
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
