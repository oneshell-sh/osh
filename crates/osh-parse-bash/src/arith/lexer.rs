//! Tokens of a Bash arithmetic expression.

use osh_hir::{ArithAssignOp, ArithBinOp};

/// A token. An operand's value is kept by the parser.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum Token {
    End,
    /// A number, or an expansion that stands for one.
    Number,
    /// A variable or an array element.
    Variable,
    Binary(ArithBinOp),
    Assign(ArithAssignOp),
    Not,
    BitNot,
    Question,
    Colon,
    Comma,
    Open,
    Close,
    PreInc,
    PreDec,
    PostInc,
    PostDec,
}

impl Token {
    /// Returns `true` if an operand may have ended just before this token was read.
    pub(super) const fn is_operand(self) -> bool {
        matches!(self, Self::Number | Self::Variable)
    }
}

/// Reads the operator at the start of `text`, except for `++` and `--`, whose meaning depends on
/// their surroundings. Returns its length too.
pub(super) fn operator(text: &[u8]) -> Option<(Token, usize)> {
    use ArithAssignOp as A;
    use ArithBinOp as B;
    use Token::{Assign, Binary};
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
        [b'!', ..] => (Token::Not, 1),
        [b'~', ..] => (Token::BitNot, 1),
        [b'?', ..] => (Token::Question, 1),
        [b':', ..] => (Token::Colon, 1),
        [b',', ..] => (Token::Comma, 1),
        [b'(', ..] => (Token::Open, 1),
        [b')', ..] => (Token::Close, 1),
        _ => return None,
    })
}

/// How tightly a binary operator binds. Only `**` groups to the right.
pub(super) const fn precedence(op: ArithBinOp) -> u8 {
    match op {
        ArithBinOp::LogOr => 1,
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
