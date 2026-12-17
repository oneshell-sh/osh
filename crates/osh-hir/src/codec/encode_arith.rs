//! Binary encoder for arithmetic and conditional expressions.

use crate::codec::encode::Encoder;
use crate::word::{ArithAssignOp, ArithBinOp, ArithExpr, ArithUnaryOp, CondExpr};

impl Encoder {
    pub(super) fn write_arith_expr(&mut self, arith: &ArithExpr) {
        match arith {
            ArithExpr::Int(n) => {
                self.write_u8(0);
                self.write_zigzag_i64(*n);
            }
            ArithExpr::Float(f) => {
                self.write_u8(1);
                self.write_u64_le(f.to_bits());
            }
            ArithExpr::Var(sym) => {
                self.write_u8(2);
                self.write_sym(*sym);
            }
            ArithExpr::Subscript { var, index } => {
                self.write_u8(3);
                self.write_sym(*var);
                self.write_arith_id(*index);
            }
            ArithExpr::Word(w) => {
                self.write_u8(4);
                self.write_word_id(*w);
            }
            ArithExpr::Unary { op, expr } => {
                self.write_u8(5);
                self.write_u8(match op {
                    ArithUnaryOp::Plus => 0,
                    ArithUnaryOp::Neg => 1,
                    ArithUnaryOp::BitNot => 2,
                    ArithUnaryOp::LogNot => 3,
                });
                self.write_arith_id(*expr);
            }
            ArithExpr::Binary { op, lhs, rhs } => {
                self.write_u8(6);
                self.write_u8(match op {
                    ArithBinOp::Add => 0,
                    ArithBinOp::Sub => 1,
                    ArithBinOp::Mul => 2,
                    ArithBinOp::Div => 3,
                    ArithBinOp::Rem => 4,
                    ArithBinOp::Pow => 5,
                    ArithBinOp::Shl => 6,
                    ArithBinOp::Shr => 7,
                    ArithBinOp::BitAnd => 8,
                    ArithBinOp::BitXor => 9,
                    ArithBinOp::BitOr => 10,
                    ArithBinOp::Eq => 11,
                    ArithBinOp::Ne => 12,
                    ArithBinOp::Lt => 13,
                    ArithBinOp::Le => 14,
                    ArithBinOp::Gt => 15,
                    ArithBinOp::Ge => 16,
                    ArithBinOp::LogAnd => 17,
                    ArithBinOp::LogOr => 18,
                });
                self.write_arith_id(*lhs);
                self.write_arith_id(*rhs);
            }
            ArithExpr::Assign {
                op,
                target,
                index,
                value,
            } => {
                self.write_u8(7);
                self.write_u8(match op {
                    ArithAssignOp::Assign => 0,
                    ArithAssignOp::AddAssign => 1,
                    ArithAssignOp::SubAssign => 2,
                    ArithAssignOp::MulAssign => 3,
                    ArithAssignOp::DivAssign => 4,
                    ArithAssignOp::RemAssign => 5,
                    ArithAssignOp::ShlAssign => 6,
                    ArithAssignOp::ShrAssign => 7,
                    ArithAssignOp::BitAndAssign => 8,
                    ArithAssignOp::BitXorAssign => 9,
                    ArithAssignOp::BitOrAssign => 10,
                });
                self.write_sym(*target);
                self.write_opt_arith_id(*index);
                self.write_arith_id(*value);
            }
            ArithExpr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                self.write_u8(8);
                self.write_arith_id(*cond);
                self.write_arith_id(*then_expr);
                self.write_arith_id(*else_expr);
            }
            ArithExpr::Comma { lhs, rhs } => {
                self.write_u8(9);
                self.write_arith_id(*lhs);
                self.write_arith_id(*rhs);
            }
            ArithExpr::PreInc { var, index } => {
                self.write_u8(10);
                self.write_sym(*var);
                self.write_opt_arith_id(*index);
            }
            ArithExpr::PreDec { var, index } => {
                self.write_u8(11);
                self.write_sym(*var);
                self.write_opt_arith_id(*index);
            }
            ArithExpr::PostInc { var, index } => {
                self.write_u8(12);
                self.write_sym(*var);
                self.write_opt_arith_id(*index);
            }
            ArithExpr::PostDec { var, index } => {
                self.write_u8(13);
                self.write_sym(*var);
                self.write_opt_arith_id(*index);
            }
            ArithExpr::Call {
                name,
                args,
                raw_args,
            } => {
                self.write_u8(14);
                self.write_sym(*name);
                self.write_var_usize(args.len());
                for &a in args {
                    self.write_arith_id(a);
                }
                match raw_args {
                    None => self.write_u8(0),
                    Some(raw) => {
                        self.write_u8(1);
                        self.write_small_bytes(raw);
                    }
                }
            }
            ArithExpr::CharCode(sym) => {
                self.write_u8(15);
                self.write_sym(*sym);
            }
            ArithExpr::LeadingZeroInt(b) => {
                self.write_u8(16);
                self.write_small_bytes(b);
            }
            ArithExpr::Format {
                base,
                no_radix,
                sep_group,
                expr,
            } => {
                self.write_u8(17);
                match base {
                    None => self.write_u8(0),
                    Some(b) => {
                        self.write_u8(1);
                        self.write_u8(*b);
                    }
                }
                self.write_bool(*no_radix);
                match sep_group {
                    None => self.write_u8(0),
                    Some(g) => {
                        self.write_u8(1);
                        self.write_u8(*g);
                    }
                }
                self.write_arith_id(*expr);
            }
            ArithExpr::Error(msg) => {
                self.write_u8(18);
                self.write_small_bytes(msg);
            }
            ArithExpr::Dynamic(w) => {
                self.write_u8(19);
                self.write_word_id(*w);
            }
        }
    }

    pub(super) fn write_cond_expr(&mut self, cond: &CondExpr) {
        match cond {
            CondExpr::WordNonEmpty(w) => {
                self.write_u8(0);
                self.write_word_id(*w);
            }
            CondExpr::Unary { op, arg } => {
                self.write_u8(1);
                self.write_small_bytes(op);
                self.write_word_id(*arg);
            }
            CondExpr::Binary { op, lhs, rhs } => {
                self.write_u8(2);
                self.write_small_bytes(op);
                self.write_word_id(*lhs);
                self.write_word_id(*rhs);
            }
            CondExpr::Not(c) => {
                self.write_u8(3);
                self.write_cond_id(*c);
            }
            CondExpr::And(a, b) => {
                self.write_u8(4);
                self.write_cond_id(*a);
                self.write_cond_id(*b);
            }
            CondExpr::Or(a, b) => {
                self.write_u8(5);
                self.write_cond_id(*a);
                self.write_cond_id(*b);
            }
        }
    }
}
