//! Grammar of the `test` and `[` commands, shared by every execution tier.
//!
//! Tier-1 parses expanded arguments, so each one has a known [`TestToken`]. Tier-2 parses words
//! before expansion, where `$x` is [`TestToken::Dynamic`]; parsing fails if the structure of the
//! expression depends on such a word.

/// Integer comparison operator (`-eq`, `-lt`, ...).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum TestIntOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Binary primary of a test expression.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum TestBinaryOp {
    TextEq,
    TextNe,
    TextLt,
    TextGt,
    Int(TestIntOp),
    Newer,
    Older,
    SameFile,
}

/// Role an argument can play in a test expression.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum TestToken {
    Not,
    Open,
    Close,
    /// `-a`, which is also the unary "exists" primary.
    And,
    /// `-o`, which is also the unary "option is on" primary.
    Or,
    /// Unary primary, identified by its letter (`b'n'` for `-n`).
    Unary(u8),
    Binary(TestBinaryOp),
    Operand,
    /// A word whose text is unknown until expansion.
    Dynamic,
}

impl TestToken {
    #[must_use]
    pub fn of(text: &[u8]) -> Self {
        use TestBinaryOp as B;
        match text {
            b"!" => Self::Not,
            b"(" => Self::Open,
            b")" => Self::Close,
            b"-a" => Self::And,
            b"-o" => Self::Or,
            b"=" | b"==" => Self::Binary(B::TextEq),
            b"!=" => Self::Binary(B::TextNe),
            b"<" => Self::Binary(B::TextLt),
            b">" => Self::Binary(B::TextGt),
            b"-eq" => Self::Binary(B::Int(TestIntOp::Eq)),
            b"-ne" => Self::Binary(B::Int(TestIntOp::Ne)),
            b"-lt" => Self::Binary(B::Int(TestIntOp::Lt)),
            b"-le" => Self::Binary(B::Int(TestIntOp::Le)),
            b"-gt" => Self::Binary(B::Int(TestIntOp::Gt)),
            b"-ge" => Self::Binary(B::Int(TestIntOp::Ge)),
            b"-nt" => Self::Binary(B::Newer),
            b"-ot" => Self::Binary(B::Older),
            b"-ef" => Self::Binary(B::SameFile),
            [b'-', letter] if b"znefdLhsrwxbcpSugkOGNtvR".contains(letter) => Self::Unary(*letter),
            _ => Self::Operand,
        }
    }
}

/// Parsed test expression over arguments of type `T`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum TestExpr<T> {
    /// `[ ]`, which is false.
    Missing,
    NonEmpty(T),
    Unary {
        op: u8,
        arg: T,
    },
    Binary {
        op: TestBinaryOp,
        lhs: T,
        rhs: T,
    },
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum TestParseError<T> {
    UnknownUnary(T),
    TooManyArguments,
    ArgumentExpected,
    MissingParen,
    /// The structure depends on a [`TestToken::Dynamic`] word.
    Dynamic,
}

/// Parses the arguments of `test`, or those of `[` without the closing `]`.
///
/// Up to four arguments follow the POSIX rules, which depend only on the argument count and the
/// operators. Longer expressions use the traditional `-a` / `-o` / parentheses grammar.
///
/// # Errors
///
/// Returns [`TestParseError`] when the arguments do not form an expression.
pub fn parse_test<T: Copy>(
    args: &[T],
    token: impl Fn(T) -> TestToken,
) -> Result<TestExpr<T>, TestParseError<T>> {
    match *args {
        [] => Ok(TestExpr::Missing),
        [word] => Ok(TestExpr::NonEmpty(word)),
        [a, b] => two(a, b, &token),
        [a, b, c] => three(a, b, c, &token),
        [a, b, c, d] if token(a) == TestToken::Not => {
            Ok(TestExpr::Not(Box::new(three(b, c, d, &token)?)))
        }
        [a, b, c, d] if token(a) == TestToken::Open && token(d) == TestToken::Close => {
            two(b, c, &token)
        }
        _ => {
            let mut parser = Parser {
                args,
                pos: 0,
                token: &token,
            };
            let expr = parser.or()?;
            if parser.pos == args.len() {
                Ok(expr)
            } else {
                Err(TestParseError::TooManyArguments)
            }
        }
    }
}

fn two<T: Copy>(
    a: T,
    b: T,
    token: &impl Fn(T) -> TestToken,
) -> Result<TestExpr<T>, TestParseError<T>> {
    match token(a) {
        TestToken::Not => Ok(TestExpr::Not(Box::new(TestExpr::NonEmpty(b)))),
        TestToken::Unary(op) => Ok(TestExpr::Unary { op, arg: b }),
        TestToken::And => Ok(TestExpr::Unary { op: b'a', arg: b }),
        TestToken::Or => Ok(TestExpr::Unary { op: b'o', arg: b }),
        TestToken::Dynamic => Err(TestParseError::Dynamic),
        _ => Err(TestParseError::UnknownUnary(a)),
    }
}

fn three<T: Copy>(
    a: T,
    b: T,
    c: T,
    token: &impl Fn(T) -> TestToken,
) -> Result<TestExpr<T>, TestParseError<T>> {
    let both = || {
        (
            Box::new(TestExpr::NonEmpty(a)),
            Box::new(TestExpr::NonEmpty(c)),
        )
    };
    match token(b) {
        TestToken::Binary(op) => return Ok(TestExpr::Binary { op, lhs: a, rhs: c }),
        TestToken::And => {
            let (lhs, rhs) = both();
            return Ok(TestExpr::And(lhs, rhs));
        }
        TestToken::Or => {
            let (lhs, rhs) = both();
            return Ok(TestExpr::Or(lhs, rhs));
        }
        TestToken::Dynamic => return Err(TestParseError::Dynamic),
        _ => {}
    }
    match token(a) {
        TestToken::Not => Ok(TestExpr::Not(Box::new(two(b, c, token)?))),
        TestToken::Open if token(c) == TestToken::Close => Ok(TestExpr::NonEmpty(b)),
        TestToken::Dynamic => Err(TestParseError::Dynamic),
        _ => Err(TestParseError::TooManyArguments),
    }
}

struct Parser<'a, T, F> {
    args: &'a [T],
    pos: usize,
    token: &'a F,
}

impl<T: Copy, F: Fn(T) -> TestToken> Parser<'_, T, F> {
    fn peek(&self, offset: usize) -> Result<Option<TestToken>, TestParseError<T>> {
        match self
            .args
            .get(self.pos + offset)
            .map(|&arg| (self.token)(arg))
        {
            Some(TestToken::Dynamic) => Err(TestParseError::Dynamic),
            token => Ok(token),
        }
    }

    fn or(&mut self) -> Result<TestExpr<T>, TestParseError<T>> {
        let mut lhs = self.and()?;
        while self.peek(0)? == Some(TestToken::Or) {
            self.pos += 1;
            lhs = TestExpr::Or(Box::new(lhs), Box::new(self.and()?));
        }
        Ok(lhs)
    }

    fn and(&mut self) -> Result<TestExpr<T>, TestParseError<T>> {
        let mut lhs = self.not()?;
        while self.peek(0)? == Some(TestToken::And) {
            self.pos += 1;
            lhs = TestExpr::And(Box::new(lhs), Box::new(self.not()?));
        }
        Ok(lhs)
    }

    fn not(&mut self) -> Result<TestExpr<T>, TestParseError<T>> {
        if self.peek(0)? == Some(TestToken::Not)
            && !matches!(
                self.peek(1)?,
                None | Some(
                    TestToken::And | TestToken::Or | TestToken::Close | TestToken::Binary(_)
                )
            )
        {
            self.pos += 1;
            return Ok(TestExpr::Not(Box::new(self.not()?)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<TestExpr<T>, TestParseError<T>> {
        let first = self.peek(0)?.ok_or(TestParseError::ArgumentExpected)?;
        let word = self.args[self.pos];
        if first == TestToken::Open {
            self.pos += 1;
            let inner = self.or()?;
            if self.peek(0)? != Some(TestToken::Close) {
                return Err(TestParseError::MissingParen);
            }
            self.pos += 1;
            return Ok(inner);
        }
        if let Some(TestToken::Binary(op)) = self.peek(1)?
            && let Some(&rhs) = self.args.get(self.pos + 2)
        {
            self.pos += 3;
            return Ok(TestExpr::Binary { op, lhs: word, rhs });
        }
        let unary = match first {
            TestToken::Unary(op) => Some(op),
            TestToken::And => Some(b'a'),
            _ => None,
        };
        if let Some(op) = unary
            && let Some(&arg) = self.args.get(self.pos + 1)
        {
            self.pos += 2;
            return Ok(TestExpr::Unary { op, arg });
        }
        self.pos += 1;
        Ok(TestExpr::NonEmpty(word))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses space-separated arguments, where `$x` is dynamic.
    fn parse(src: &str) -> Result<TestExpr<&str>, TestParseError<&str>> {
        let args: Vec<&str> = src.split_whitespace().collect();
        parse_test(&args, |arg| {
            if arg.starts_with('$') {
                TestToken::Dynamic
            } else {
                TestToken::of(arg.as_bytes())
            }
        })
    }

    #[test]
    fn argument_count_decides_the_structure() {
        assert_eq!(parse(""), Ok(TestExpr::Missing));
        assert_eq!(parse("!"), Ok(TestExpr::NonEmpty("!")));
        assert_eq!(
            parse("! = !"),
            Ok(TestExpr::Binary {
                op: TestBinaryOp::TextEq,
                lhs: "!",
                rhs: "!"
            })
        );
        assert_eq!(parse("( -n )"), Ok(TestExpr::NonEmpty("-n")));
        assert_eq!(parse("a b"), Err(TestParseError::UnknownUnary("a")));
        assert_eq!(parse("a b c"), Err(TestParseError::TooManyArguments));
    }

    #[test]
    fn dynamic_operands_parse_only_where_the_structure_is_fixed() {
        assert_eq!(
            parse("$i -lt $n"),
            Ok(TestExpr::Binary {
                op: TestBinaryOp::Int(TestIntOp::Lt),
                lhs: "$i",
                rhs: "$n"
            })
        );
        assert_eq!(
            parse("! $i = x"),
            Ok(TestExpr::Not(Box::new(TestExpr::Binary {
                op: TestBinaryOp::TextEq,
                lhs: "$i",
                rhs: "x"
            })))
        );
        for src in ["$a $b", "$a $op $b", "$a -lt 1 -a $b -lt 2", "$not a = b"] {
            assert_eq!(parse(src), Err(TestParseError::Dynamic), "{src}");
        }
    }

    #[test]
    fn long_expressions_bind_and_before_or() {
        let word = |w| Box::new(TestExpr::NonEmpty(w));
        assert_eq!(
            parse("a -o b -a c"),
            Ok(TestExpr::Or(
                word("a"),
                Box::new(TestExpr::And(word("b"), word("c")))
            ))
        );
        assert_eq!(parse("( a -o b"), Err(TestParseError::MissingParen));
    }
}
