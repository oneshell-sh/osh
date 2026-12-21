//! Evaluation of the `test` and `[` builtins. The grammar lives in [`osh_hir::parse_test`].

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::{TestBinaryOp, TestExpr, TestIntOp, TestParseError, TestToken, parse_test};
use osh_state::{ShellState, eval_file_binary, eval_file_unary, is_nameref};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::write_builtin_stderr;

/// Evaluates `test` (`bracket = false`) or `[` (`bracket = true`).
pub(crate) fn run_test<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    bracket: bool,
) -> Result<ExitStatus, VmError> {
    let name = if bracket { "[" } else { "test" };
    let dialect = state.core.options.dialect;
    let args = if bracket {
        match args.split_last() {
            Some((last, args)) if last.as_bytes() == b"]" => args,
            _ => {
                let msg = if dialect == DialectId::Bash {
                    "missing `]'"
                } else {
                    "missing ']'"
                };
                write_builtin_stderr(state, world, name, msg);
                return Ok(ExitStatus::MISUSE);
            }
        }
    } else {
        args
    };
    let words: Vec<&[u8]> = args.iter().map(SmallBytes::as_bytes).collect();
    let result = if dialect == DialectId::Bash && words.len() > 4 {
        eval_bash_parens(&words, state, world, host).and_then(|reduced| {
            parse_test(&reduced, TestToken::of)
                .map_err(|err| {
                    TestError::Usage(describe_parse_error(err, &reduced, dialect, bracket))
                })
                .and_then(|expr| eval(&expr, state, world, host))
        })
    } else {
        parse_test(&words, TestToken::of)
            .map_err(|err| TestError::Usage(describe_parse_error(err, &words, dialect, bracket)))
            .and_then(|expr| eval(&expr, state, world, host))
    };
    match result {
        Ok(true) => Ok(ExitStatus::SUCCESS),
        Ok(false) => Ok(ExitStatus::FAILURE),
        Err(TestError::Usage(msg)) => {
            write_builtin_stderr(state, world, name, &msg);
            Ok(ExitStatus::MISUSE)
        }
        Err(TestError::Vm(err)) => Err(err),
    }
}

/// Matches GNU Bash 5.3 `test.c:term()`: when `(` encloses 1..=4 arguments up to its matching
/// `)`, evaluate that subexpression with the POSIX 1..=4-argument rules before outer parsing.
fn eval_bash_parens<'a, W: OsWorld>(
    words: &[&'a [u8]],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<Vec<&'a [u8]>, TestError> {
    let mut out = Vec::with_capacity(words.len());
    let mut i = 0usize;
    while i < words.len() {
        let tok = TestToken::of(words[i]);
        let at_primary = i == 0
            || matches!(
                TestToken::of(words[i - 1]),
                TestToken::Not | TestToken::And | TestToken::Or | TestToken::Open
            );
        if tok == TestToken::Open && at_primary {
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < words.len() {
                match TestToken::of(words[j]) {
                    TestToken::Open => depth += 1,
                    TestToken::Close => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            let nargs = j.saturating_sub(i + 1);
            if j < words.len() && (1..=4).contains(&nargs) {
                let inner = &words[i + 1..j];
                let expr = parse_test(inner, TestToken::of).map_err(|err| {
                    TestError::Usage(describe_parse_error(err, inner, DialectId::Bash, false))
                })?;
                let val = eval(&expr, state, world, host)?;
                out.push(if val { b"1".as_slice() } else { b"".as_slice() });
                i = j + 1;
                continue;
            }
        }
        out.push(words[i]);
        i += 1;
    }
    Ok(out)
}

enum TestError {
    /// Reported by the builtin, which then returns status 2.
    Usage(String),
    Vm(VmError),
}

fn describe_parse_error(
    err: TestParseError<&[u8]>,
    words: &[&[u8]],
    dialect: DialectId,
    bracket: bool,
) -> String {
    let bash = dialect == DialectId::Bash;
    match err {
        TestParseError::UnknownUnary(op) if bash => {
            format!("{}: unary operator expected", String::from_utf8_lossy(op))
        }
        TestParseError::UnknownUnary(op) => {
            format!("unknown unary operator: {}", String::from_utf8_lossy(op))
        }
        TestParseError::TooManyArguments
            if bash
                && words.len() == 3
                && TestToken::of(words[0]) != TestToken::Not
                && !(TestToken::of(words[0]) == TestToken::Open
                    && TestToken::of(words[2]) == TestToken::Close) =>
        {
            format!(
                "{}: binary operator expected",
                String::from_utf8_lossy(words[1])
            )
        }
        TestParseError::TooManyArguments
            if bash
                && words.len() > 4
                && let Some(&last) = words.last()
                && matches!(
                    TestToken::of(last),
                    TestToken::Binary(_) | TestToken::Unary(_)
                ) =>
        {
            format!(
                "syntax error: `{}' unexpected",
                String::from_utf8_lossy(last)
            )
        }
        TestParseError::TooManyArguments | TestParseError::Dynamic => {
            "too many arguments".to_owned()
        }
        TestParseError::ArgumentExpected => "argument expected".to_owned(),
        TestParseError::MissingParen if bash && bracket => "`)' expected, found ]".to_owned(),
        TestParseError::MissingParen if bash => "`)' expected".to_owned(),
        TestParseError::MissingParen => "missing ')'".to_owned(),
    }
}

fn eval<W: OsWorld>(
    expr: &TestExpr<&[u8]>,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, TestError> {
    let dialect = state.core.options.dialect;
    Ok(match expr {
        TestExpr::Missing => false,
        TestExpr::NonEmpty(word) => !word.is_empty(),
        TestExpr::Unary { op, arg } => match op {
            b'z' => arg.is_empty(),
            b'n' => !arg.is_empty(),
            b'v' => host.is_set(state, world, arg).map_err(TestError::Vm)?,
            b'R' | b'o' if dialect == DialectId::Zsh => {
                return Err(TestError::Usage(format!(
                    "unknown unary operator: -{}",
                    char::from(*op)
                )));
            }
            b'R' => is_nameref(state, arg),
            b'o' => std::str::from_utf8(arg)
                .ok()
                .and_then(|name| {
                    if dialect == DialectId::Bash {
                        state.get_bash_option(name)
                    } else {
                        state.get_zsh_option(name)
                    }
                })
                .unwrap_or(false),
            b't' if dialect == DialectId::Bash => {
                parse_test_int(arg, dialect).map_err(TestError::Usage)?;
                eval_file_unary(b't', arg, state, world).unwrap_or(false)
            }
            _ => eval_file_unary(*op, arg, state, world).unwrap_or(false),
        },
        TestExpr::Binary { op, lhs, rhs } => {
            eval_binary(*op, lhs, rhs, dialect, world).map_err(TestError::Usage)?
        }
        TestExpr::Not(inner) => !eval(inner, state, world, host)?,
        TestExpr::And(lhs, rhs) | TestExpr::Or(lhs, rhs) => {
            let is_and = matches!(expr, TestExpr::And(..));
            let left = eval(lhs, state, world, host)?;
            // Zsh skips the right side once the result is known; Bash still reports its errors.
            if dialect == DialectId::Zsh && left != is_and {
                return Ok(left);
            }
            let right = eval(rhs, state, world, host)?;
            if is_and { left && right } else { left || right }
        }
    })
}

fn eval_binary<W: OsWorld>(
    op: TestBinaryOp,
    lhs: &[u8],
    rhs: &[u8],
    dialect: DialectId,
    world: &W,
) -> Result<bool, String> {
    Ok(match op {
        TestBinaryOp::TextEq => lhs == rhs,
        TestBinaryOp::TextNe => lhs != rhs,
        TestBinaryOp::TextLt => lhs < rhs,
        TestBinaryOp::TextGt => lhs > rhs,
        TestBinaryOp::Int(op) => {
            let a = parse_test_int(lhs, dialect)?;
            let b = parse_test_int(rhs, dialect)?;
            match op {
                TestIntOp::Eq => a == b,
                TestIntOp::Ne => a != b,
                TestIntOp::Lt => a < b,
                TestIntOp::Le => a <= b,
                TestIntOp::Gt => a > b,
                TestIntOp::Ge => a >= b,
            }
        }
        TestBinaryOp::Newer | TestBinaryOp::Older | TestBinaryOp::SameFile => {
            eval_file_binary(op, lhs, rhs, dialect, world) == Some(true)
        }
    })
}

/// Parses an integer operand, which is always decimal: `010` is ten, and `0x10` is an error.
fn parse_test_int(raw: &[u8], dialect: DialectId) -> Result<i64, String> {
    let zsh = dialect == DialectId::Zsh;
    let text = if zsh {
        raw.trim_ascii_start()
    } else {
        raw.trim_ascii()
    };
    if zsh && text.is_empty() {
        return Ok(0);
    }
    std::str::from_utf8(text)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| {
            if zsh {
                format!(
                    "integer expression expected: {}",
                    String::from_utf8_lossy(raw)
                )
            } else {
                format!("{}: integer expected", String::from_utf8_lossy(raw))
            }
        })
}
