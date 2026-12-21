//! In-process `zsh/terminfo` (`echoti`, `$terminfo`) and `zsh/termcap` (`echotc`, `$termcap`).
//!
//! Delegates terminfo/termcap DB loading to `osh_state::terminfo_db` and implements a compact
//! stack-based `tparm` evaluator (`%p`, `%{n}`, `%d`, `%i`, `%?/%t/%e/%;`, arithmetic/comparisons).
//! Zero external subprocesses (`tput`), implemented in pure safe Rust.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_state::terminfo_db::{CapVal, load_term_db};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::util::{write_all_fd, write_builtin_stderr};

/// Builds the `$terminfo` associative array for `zmodload zsh/terminfo`.
pub(crate) fn build_terminfo_assoc<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
) -> FxHashMap<SmallBytes, SmallBytes> {
    osh_state::terminfo_db::build_terminfo_assoc(state, world)
}

/// Builds the `$termcap` associative array for `zmodload zsh/termcap`.
pub(crate) fn build_termcap_assoc<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
) -> FxHashMap<SmallBytes, SmallBytes> {
    osh_state::terminfo_db::build_termcap_assoc(state, world)
}

/// `echoti <cap> [args...]` (`zsh/terminfo`).
pub(crate) fn builtin_echoti<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_echo_cap("echoti", true, args, state, world)
}

/// `echotc <cap> [args...]` (`zsh/termcap`).
pub(crate) fn builtin_echotc<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_echo_cap("echotc", false, args, state, world)
}

fn run_echo_cap<W: OsWorld>(
    cmd: &str,
    is_terminfo: bool,
    args: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(cap) = args.first() else {
        write_builtin_stderr(state, world, cmd, "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let db = load_term_db(state, world);
    let table = if is_terminfo { &db.ti } else { &db.tc };
    let Some(val) = table.get(cap) else {
        let cap_s = String::from_utf8_lossy(cap.as_bytes());
        write_builtin_stderr(
            state,
            world,
            cmd,
            &format!("no such terminfo capability: {cap_s}"),
        );
        return Ok(ExitStatus::FAILURE);
    };
    match val {
        CapVal::Bool(b) => Ok(if *b {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        }),
        CapVal::Num(n) => {
            let line = format!("{n}\n");
            write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
            Ok(ExitStatus::SUCCESS)
        }
        CapVal::Str(fmt) => {
            let params: Vec<i64> = args[1..]
                .iter()
                .map(|a| {
                    std::str::from_utf8(a.as_bytes())
                        .ok()
                        .and_then(|s| s.trim().parse::<i64>().ok())
                        .unwrap_or(0)
                })
                .collect();
            let expanded = eval_tparm(fmt.as_bytes(), &params);
            write_all_fd(world, Fd::STDOUT, &expanded)?;
            Ok(ExitStatus::SUCCESS)
        }
    }
}

/// Evaluates standard terminfo `tparm` parameter format strings (`%p1..%p9`, `%{n}`, `%d`, `%c`,
/// `%i`, `%%`, arithmetic `+ - * /`, comparisons `< > =`, and `%? ... %t ... %e ... %;`).
fn eval_tparm(fmt: &[u8], raw_params: &[i64]) -> Vec<u8> {
    if !fmt.contains(&b'%') {
        return fmt.to_vec();
    }
    let mut params = [0i64; 9];
    for (idx, &v) in raw_params.iter().take(9).enumerate() {
        params[idx] = v;
    }
    let mut stack: Vec<i64> = Vec::with_capacity(8);
    let mut out = Vec::with_capacity(fmt.len() + 8);
    let mut i = 0usize;
    let mut emitting = true;
    let mut branch_taken = false;

    while i < fmt.len() {
        if fmt[i] != b'%' {
            if emitting {
                out.push(fmt[i]);
            }
            i += 1;
            continue;
        }
        i += 1;
        let Some(&op) = fmt.get(i) else {
            break;
        };
        i += 1;
        match op {
            b'%' => {
                if emitting {
                    out.push(b'%');
                }
            }
            b'i' => {
                params[0] += 1;
                params[1] += 1;
            }
            b'p' => {
                if let Some(&d) = fmt.get(i)
                    && (b'1'..=b'9').contains(&d)
                {
                    i += 1;
                    stack.push(params[(d - b'1') as usize]);
                }
            }
            b'{' => {
                let start = i;
                while i < fmt.len() && fmt[i] != b'}' {
                    i += 1;
                }
                let n = std::str::from_utf8(&fmt[start..i])
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                if i < fmt.len() {
                    i += 1;
                }
                stack.push(n);
            }
            b'd' => {
                let v = stack.pop().unwrap_or(0);
                if emitting {
                    out.extend_from_slice(v.to_string().as_bytes());
                }
            }
            b'c' => {
                let v = stack.pop().unwrap_or(0);
                if emitting {
                    out.push((v & 0xff) as u8);
                }
            }
            b'+' | b'-' | b'*' | b'/' | b'<' | b'>' | b'=' => {
                let b = stack.pop().unwrap_or(0);
                let a = stack.pop().unwrap_or(0);
                let res = match op {
                    b'+' => a.wrapping_add(b),
                    b'-' => a.wrapping_sub(b),
                    b'*' => a.wrapping_mul(b),
                    b'/' => a.checked_div(b).unwrap_or(0),
                    b'<' => i64::from(a < b),
                    b'>' => i64::from(a > b),
                    b'=' => i64::from(a == b),
                    _ => 0,
                };
                stack.push(res);
            }
            b'?' => {
                branch_taken = false;
            }
            b't' => {
                let cond = stack.pop().unwrap_or(0) != 0;
                if !branch_taken && cond {
                    emitting = true;
                    branch_taken = true;
                } else {
                    emitting = false;
                }
            }
            b'e' => {
                emitting = !branch_taken;
            }
            b';' => {
                emitting = true;
                branch_taken = false;
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tparm_expands_setaf_and_cup() {
        let setaf = b"\x1b[%?%p1%{8}%<%t3%p1%d%e%p1%{16}%<%t9%p1%{8}%-%d%e38;5;%p1%d%;m";
        assert_eq!(eval_tparm(setaf, &[1]), b"\x1b[31m");
        assert_eq!(eval_tparm(setaf, &[10]), b"\x1b[92m");
        assert_eq!(eval_tparm(setaf, &[208]), b"\x1b[38;5;208m");

        let cup = b"\x1b[%i%p1%d;%p2%dH";
        assert_eq!(eval_tparm(cup, &[0, 0]), b"\x1b[1;1H");
        assert_eq!(eval_tparm(cup, &[4, 9]), b"\x1b[5;10H");
    }

    #[test]
    fn fallback_db_matches_term_capabilities() {
        let xterm = osh_state::terminfo_db::builtin_fallback_db(b"xterm-256color");
        assert!(matches!(
            xterm.ti.get(b"colors".as_slice()),
            Some(CapVal::Num(256))
        ));
        assert!(matches!(
            xterm.tc.get(b"Co".as_slice()),
            Some(CapVal::Num(256))
        ));
        assert!(matches!(
            xterm.ti.get(b"civis".as_slice()),
            Some(CapVal::Str(s)) if s.as_bytes() == b"\x1b[?25l"
        ));

        let dumb = osh_state::terminfo_db::builtin_fallback_db(b"dumb");
        assert!(!dumb.ti.contains_key(b"colors".as_slice()));
        assert!(!dumb.ti.contains_key(b"civis".as_slice()));
    }
}
