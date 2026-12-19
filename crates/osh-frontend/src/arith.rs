//! The operators of arithmetic expressions.

use osh_hir::{ArithAssignOp, ArithBinOp};

/// An operator or a separator, except for `++` and `--`, whose meaning depends on what is
/// around them.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ArithOperator {
    Binary(ArithBinOp),
    Assign(ArithAssignOp),
    Not,
    BitNot,
    Question,
    Colon,
    Comma,
    Open,
    Close,
}

impl ArithOperator {
    /// Reads the operator at the start of `text`. Returns its length too.
    #[must_use]
    pub fn read(text: &[u8], is_zsh: bool) -> Option<(Self, usize)> {
        use ArithAssignOp as A;
        use ArithBinOp as B;
        use ArithOperator::{Assign, Binary};
        if is_zsh {
            match text {
                [b'*', b'*', b'=', ..] => return Some((Assign(A::PowAssign), 3)),
                [b'&', b'&', b'=', ..] => return Some((Assign(A::LogAndAssign), 3)),
                [b'|', b'|', b'=', ..] => return Some((Assign(A::LogOrAssign), 3)),
                [b'^', b'^', b'=', ..] => return Some((Assign(A::LogXorAssign), 3)),
                [b'^', b'^', ..] => return Some((Binary(B::LogXor), 2)),
                _ => {}
            }
        }
        Some(match text {
            [b'<', b'<', b'=', ..] => (Assign(A::ShlAssign), 3),
            [b'>', b'>', b'=', ..] => (Assign(A::ShrAssign), 3),
            [b'=', b'=', ..] => (Binary(B::Eq), 2),
            [b'!', b'=', ..] => (Binary(B::Ne), 2),
            [b'<', b'=', ..] => (Binary(B::Le), 2),
            [b'>', b'=', ..] => (Binary(B::Ge), 2),
            [b'<', b'<', ..] => (Binary(B::Shl), 2),
            [b'>', b'>', ..] => (Binary(B::Shr), 2),
            [b'&', b'&', ..] => (Binary(B::LogAnd), 2),
            [b'|', b'|', ..] => (Binary(B::LogOr), 2),
            [b'*', b'*', ..] => (Binary(B::Pow), 2),
            [b'*', b'=', ..] => (Assign(A::MulAssign), 2),
            [b'/', b'=', ..] => (Assign(A::DivAssign), 2),
            [b'%', b'=', ..] => (Assign(A::RemAssign), 2),
            [b'+', b'=', ..] => (Assign(A::AddAssign), 2),
            [b'-', b'=', ..] => (Assign(A::SubAssign), 2),
            [b'&', b'=', ..] => (Assign(A::BitAndAssign), 2),
            [b'^', b'=', ..] => (Assign(A::BitXorAssign), 2),
            [b'|', b'=', ..] => (Assign(A::BitOrAssign), 2),
            [b'=', ..] => (Assign(A::Assign), 1),
            [b'<', ..] => (Binary(B::Lt), 1),
            [b'>', ..] => (Binary(B::Gt), 1),
            [b'+', ..] => (Binary(B::Add), 1),
            [b'-', ..] => (Binary(B::Sub), 1),
            [b'*', ..] => (Binary(B::Mul), 1),
            [b'/', ..] => (Binary(B::Div), 1),
            [b'%', ..] => (Binary(B::Rem), 1),
            [b'&', ..] => (Binary(B::BitAnd), 1),
            [b'|', ..] => (Binary(B::BitOr), 1),
            [b'^', ..] => (Binary(B::BitXor), 1),
            [b'!', ..] => (Self::Not, 1),
            [b'~', ..] => (Self::BitNot, 1),
            [b'?', ..] => (Self::Question, 1),
            [b':', ..] => (Self::Colon, 1),
            [b',', ..] => (Self::Comma, 1),
            [b'(', ..] => (Self::Open, 1),
            [b')', ..] => (Self::Close, 1),
            _ => return None,
        })
    }
}

/// How tightly a binary operator binds in C, and in Bash. Only `**` groups to the right.
#[must_use]
pub const fn c_precedence(op: ArithBinOp) -> u8 {
    match op {
        ArithBinOp::LogOr | ArithBinOp::LogXor => 1,
        ArithBinOp::LogAnd => 2,
        ArithBinOp::BitOr => 3,
        ArithBinOp::BitXor => 4,
        ArithBinOp::BitAnd => 5,
        ArithBinOp::Eq | ArithBinOp::Ne => 6,
        ArithBinOp::Lt | ArithBinOp::Le | ArithBinOp::Gt | ArithBinOp::Ge => 7,
        ArithBinOp::Shl | ArithBinOp::Shr => 8,
        ArithBinOp::Add | ArithBinOp::Sub => 9,
        ArithBinOp::Mul | ArithBinOp::Div | ArithBinOp::Rem => 10,
        ArithBinOp::Pow => 11,
    }
}

/// How tightly a binary operator binds in Zsh without the option `C_PRECEDENCES`.
#[must_use]
pub const fn zsh_precedence(op: ArithBinOp) -> u8 {
    match op {
        ArithBinOp::LogOr | ArithBinOp::LogXor => 1,
        ArithBinOp::LogAnd => 2,
        ArithBinOp::Eq | ArithBinOp::Ne => 3,
        ArithBinOp::Lt | ArithBinOp::Le | ArithBinOp::Gt | ArithBinOp::Ge => 4,
        ArithBinOp::Add | ArithBinOp::Sub => 5,
        ArithBinOp::Mul | ArithBinOp::Div | ArithBinOp::Rem => 6,
        ArithBinOp::Pow => 7,
        ArithBinOp::BitOr => 8,
        ArithBinOp::BitXor => 9,
        ArithBinOp::BitAnd => 10,
        ArithBinOp::Shl | ArithBinOp::Shr => 11,
    }
}
