//! POSIX / Zsh `test` and `[` expression parser and evaluator.

use osh_core::{ExitStatus, NulFreeBytes, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::util::{parse_int_arg, write_builtin_stderr};

/// Evaluates `test` (`bracket = false`) or `[` (`bracket = true`).
pub(crate) fn run_test<W: OsWorld>(
    args: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
    bracket: bool,
) -> Result<ExitStatus, VmError> {
    let expr = if bracket {
        match args.last() {
            Some(last) if last.as_bytes() == b"]" => &args[..args.len() - 1],
            _ => {
                write_builtin_stderr(state, world, "[", "missing ']'");
                return Ok(ExitStatus::MISUSE);
            }
        }
    } else {
        args
    };

    let matched = match expr.len() {
        0 => false,
        1 => !expr[0].is_empty(),
        2 => match eval_two(expr[0].as_bytes(), expr[1].as_bytes(), world) {
            Ok(v) => v,
            Err(msg) => {
                write_builtin_stderr(state, world, if bracket { "[" } else { "test" }, &msg);
                return Ok(ExitStatus::MISUSE);
            }
        },
        3 => match eval_three(
            expr[0].as_bytes(),
            expr[1].as_bytes(),
            expr[2].as_bytes(),
            world,
        ) {
            Ok(v) => v,
            Err(msg) => {
                write_builtin_stderr(state, world, if bracket { "[" } else { "test" }, &msg);
                return Ok(ExitStatus::MISUSE);
            }
        },
        4 if expr[0].as_bytes() == b"!" => {
            match eval_three(
                expr[1].as_bytes(),
                expr[2].as_bytes(),
                expr[3].as_bytes(),
                world,
            ) {
                Ok(v) => !v,
                Err(msg) => {
                    write_builtin_stderr(state, world, if bracket { "[" } else { "test" }, &msg);
                    return Ok(ExitStatus::MISUSE);
                }
            }
        }
        4 if expr[0].as_bytes() == b"(" && expr[3].as_bytes() == b")" => {
            match eval_two(expr[1].as_bytes(), expr[2].as_bytes(), world) {
                Ok(v) => v,
                Err(msg) => {
                    write_builtin_stderr(state, world, if bracket { "[" } else { "test" }, &msg);
                    return Ok(ExitStatus::MISUSE);
                }
            }
        }
        _ => match parse_and_eval(expr, world) {
            Ok(v) => v,
            Err(msg) => {
                write_builtin_stderr(state, world, if bracket { "[" } else { "test" }, &msg);
                return Ok(ExitStatus::MISUSE);
            }
        },
    };

    Ok(if matched {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

fn eval_three<W: OsWorld>(a: &[u8], b: &[u8], c: &[u8], world: &W) -> Result<bool, String> {
    if is_binary_op(b) {
        return eval_binary(a, b, c, world);
    }
    if b == b"-a" {
        return Ok(!a.is_empty() && !c.is_empty());
    }
    if b == b"-o" {
        return Ok(!a.is_empty() || !c.is_empty());
    }
    if a == b"!" {
        return Ok(!eval_two(b, c, world)?);
    }
    if a == b"(" && c == b")" {
        return Ok(!b.is_empty());
    }
    Err("too many arguments".to_owned())
}

fn parse_and_eval<W: OsWorld>(expr: &[SmallBytes], world: &mut W) -> Result<bool, String> {
    let mut parser = TestParser {
        args: expr,
        pos: 0,
        world,
    };
    let val = parser.parse_or()?;
    if parser.pos != expr.len() {
        return Err("too many arguments".to_owned());
    }
    Ok(val)
}

struct TestParser<'a, W: OsWorld> {
    args: &'a [SmallBytes],
    pos: usize,
    world: &'a mut W,
}

impl<W: OsWorld> TestParser<'_, W> {
    fn peek(&self) -> Option<&[u8]> {
        self.args.get(self.pos).map(SmallBytes::as_bytes)
    }

    fn peek_at(&self, offset: usize) -> Option<&[u8]> {
        self.args.get(self.pos + offset).map(SmallBytes::as_bytes)
    }

    fn parse_or(&mut self) -> Result<bool, String> {
        let mut lhs = self.parse_and()?;
        while self.peek() == Some(b"-o") {
            self.pos += 1;
            let rhs = self.parse_and()?;
            lhs = lhs || rhs;
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<bool, String> {
        let mut lhs = self.parse_not()?;
        while self.peek() == Some(b"-a") {
            self.pos += 1;
            let rhs = self.parse_not()?;
            lhs = lhs && rhs;
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<bool, String> {
        if self.peek() == Some(b"!") {
            let next = self.peek_at(1);
            if !matches!(next, None | Some(b"-a" | b"-o" | b")")) && !next.is_some_and(is_binary_op)
            {
                self.pos += 1;
                return Ok(!self.parse_not()?);
            }
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<bool, String> {
        let Some(first) = self.peek().map(<[u8]>::to_vec) else {
            return Err("argument expected".to_owned());
        };
        if first == b"(" {
            self.pos += 1;
            let val = self.parse_or()?;
            if self.peek() != Some(b")") {
                return Err("missing ')'".to_owned());
            }
            self.pos += 1;
            return Ok(val);
        }
        if let Some(op) = self.peek_at(1).map(<[u8]>::to_vec)
            && is_binary_op(&op)
            && let Some(rhs) = self.peek_at(2).map(<[u8]>::to_vec)
        {
            self.pos += 3;
            return eval_binary(&first, &op, &rhs, self.world);
        }
        if is_unary_op(&first)
            && let Some(arg) = self.peek_at(1).map(<[u8]>::to_vec)
        {
            self.pos += 2;
            return eval_unary(&first, &arg, self.world);
        }
        self.pos += 1;
        Ok(!first.is_empty())
    }
}

fn eval_two<W: OsWorld>(a: &[u8], b: &[u8], world: &W) -> Result<bool, String> {
    if a == b"!" {
        return Ok(b.is_empty());
    }
    if is_unary_op(a) {
        return eval_unary(a, b, world);
    }
    Err(format!(
        "unknown unary operator: {}",
        String::from_utf8_lossy(a)
    ))
}

fn is_unary_op(op: &[u8]) -> bool {
    matches!(
        op,
        b"-z"
            | b"-n"
            | b"-e"
            | b"-a"
            | b"-f"
            | b"-d"
            | b"-L"
            | b"-h"
            | b"-s"
            | b"-r"
            | b"-w"
            | b"-x"
            | b"-b"
            | b"-c"
            | b"-p"
            | b"-S"
            | b"-u"
            | b"-g"
            | b"-k"
            | b"-O"
            | b"-G"
            | b"-t"
    )
}

fn is_binary_op(op: &[u8]) -> bool {
    matches!(
        op,
        b"=" | b"=="
            | b"!="
            | b"<"
            | b">"
            | b"-eq"
            | b"-ne"
            | b"-lt"
            | b"-le"
            | b"-gt"
            | b"-ge"
            | b"-nt"
            | b"-ot"
            | b"-ef"
    )
}

fn eval_unary<W: OsWorld>(op: &[u8], arg: &[u8], world: &W) -> Result<bool, String> {
    match op {
        b"-z" => Ok(arg.is_empty()),
        b"-n" => Ok(!arg.is_empty()),
        b"-L" | b"-h" => {
            let Ok(nfb) = NulFreeBytes::new(arg) else {
                return Ok(false);
            };
            Ok(world.lstat(&nfb).is_ok_and(|m| m.is_symlink))
        }
        b"-e" | b"-a" => Ok(stat_path(world, arg).is_some()),
        b"-f" => Ok(stat_path(world, arg).is_some_and(|m| m.is_file)),
        b"-d" => Ok(stat_path(world, arg).is_some_and(|m| m.is_dir)),
        b"-s" => Ok(stat_path(world, arg).is_some_and(|m| m.size > 0)),
        b"-r" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o444) != 0)),
        b"-w" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o222) != 0)),
        b"-x" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o111) != 0)),
        b"-b" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o170000) == 0o060000)),
        b"-c" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o170000) == 0o020000)),
        b"-p" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o170000) == 0o010000)),
        b"-S" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o170000) == 0o140000)),
        b"-u" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o4000) != 0)),
        b"-g" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o2000) != 0)),
        b"-k" => Ok(stat_path(world, arg).is_some_and(|m| (m.mode & 0o1000) != 0)),
        b"-O" | b"-G" => Ok(stat_path(world, arg).is_some()),
        b"-t" => Ok(false),
        _ => Err(format!(
            "unknown unary operator: {}",
            String::from_utf8_lossy(op)
        )),
    }
}

fn eval_binary<W: OsWorld>(lhs: &[u8], op: &[u8], rhs: &[u8], world: &W) -> Result<bool, String> {
    match op {
        b"=" | b"==" => Ok(lhs == rhs),
        b"!=" => Ok(lhs != rhs),
        b"<" => Ok(lhs < rhs),
        b">" => Ok(lhs > rhs),
        b"-eq" | b"-ne" | b"-lt" | b"-le" | b"-gt" | b"-ge" => {
            let a = parse_test_int(lhs)?;
            let b = parse_test_int(rhs)?;
            Ok(match op {
                b"-eq" => a == b,
                b"-ne" => a != b,
                b"-lt" => a < b,
                b"-le" => a <= b,
                b"-gt" => a > b,
                b"-ge" => a >= b,
                _ => unreachable!(),
            })
        }
        b"-ef" => {
            Ok(stat_path(world, lhs).is_some() && stat_path(world, rhs).is_some() && lhs == rhs)
        }
        b"-nt" | b"-ot" => Ok(stat_path(world, lhs).is_some() && stat_path(world, rhs).is_some()),
        _ => Err(format!(
            "unknown binary operator: {}",
            String::from_utf8_lossy(op)
        )),
    }
}

fn parse_test_int(raw: &[u8]) -> Result<i64, String> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(0);
    }
    parse_int_arg(raw).ok_or_else(|| {
        format!(
            "integer expression expected: {}",
            String::from_utf8_lossy(raw)
        )
    })
}

fn stat_path<W: OsWorld>(world: &W, path: &[u8]) -> Option<osh_sys::FileMeta> {
    let nfb = NulFreeBytes::new(path).ok()?;
    world.stat(&nfb).ok()
}
