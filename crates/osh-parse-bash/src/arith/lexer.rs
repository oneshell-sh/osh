//! Tokens of a Bash arithmetic expression.

use osh_frontend::arith::ArithOperator;

/// A token. An operand's value is kept by the parser.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum Token {
    End,
    /// A number, or an expansion that stands for one.
    Number,
    /// A variable or an array element.
    Variable,
    Op(ArithOperator),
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
