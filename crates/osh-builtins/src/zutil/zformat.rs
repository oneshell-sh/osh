//! `zformat` builtin from `zsh/zutil`.

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{eval_arith_int_arg, is_valid_ident, parse_int_arg, write_builtin_stderr};

/// `zformat -f param format spec...` | `zformat -a array sep spec...`
pub(crate) fn builtin_zformat<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(mode) = args.first().map(SmallBytes::as_bytes) else {
        write_builtin_stderr(state, world, "zformat", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    match mode {
        b"-f" => zformat_format(&args[1..], false, state, world, host),
        b"-F" => zformat_format(&args[1..], true, state, world, host),
        b"-a" => zformat_align(&args[1..], state, world),
        other => {
            write_builtin_stderr(
                state,
                world,
                "zformat",
                &format!("bad option: {}", String::from_utf8_lossy(other)),
            );
            Ok(ExitStatus::FAILURE)
        }
    }
}

fn zformat_format<W: OsWorld>(
    args: &[SmallBytes],
    non_empty_mode: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_builtin_stderr(state, world, "zformat", "not enough arguments for -f");
        return Ok(ExitStatus::FAILURE);
    }
    let param = args[0].as_bytes();
    let is_positional = !param.is_empty() && param.iter().all(u8::is_ascii_digit);
    if !is_positional && !is_valid_ident(param) {
        write_builtin_stderr(state, world, "zformat", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }
    let fmt = args[1].as_bytes();
    let specs: Vec<(u8, &[u8])> = args[2..]
        .iter()
        .filter_map(|s| {
            let b = s.as_bytes();
            let colon = b.iter().position(|&c| c == b':')?;
            (colon == 1).then_some((b[0], &b[2..]))
        })
        .collect();

    let mut out = Vec::with_capacity(fmt.len() + 16);
    if !expand_zformat_slice(fmt, &specs, non_empty_mode, state, world, host, &mut out)? {
        write_builtin_stderr(state, world, "zformat", "malformed format string");
        return Ok(ExitStatus::FAILURE);
    }

    if is_positional {
        let pos = std::str::from_utf8(param)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        if pos == 0 {
            state.arg0 = SmallBytes::from(out);
        } else {
            let mut params = state.scopes.positional_params().to_vec();
            if params.len() < pos {
                osh_state::check_dense_subscript(i64::try_from(pos).unwrap_or(i64::MAX))?;
                params.resize(pos, SmallBytes::empty());
            }
            params[pos - 1] = SmallBytes::from(out);
            state.scopes.set_positional_params(params);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let sym = state.intern(param);
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(out)),
        AssignScope::Default,
        &policy,
    )?;
    Ok(ExitStatus::SUCCESS)
}

fn expand_zformat_slice<W: OsWorld>(
    fmt: &[u8],
    specs: &[(u8, &[u8])],
    non_empty_mode: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    out: &mut Vec<u8>,
) -> Result<bool, VmError> {
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        i += 1;
        if fmt[i] == b'%' {
            out.push(b'%');
            i += 1;
            continue;
        }
        if fmt[i] == b')' {
            out.push(b')');
            i += 1;
            continue;
        }
        let has_minus = if fmt[i] == b'-' {
            i += 1;
            true
        } else {
            false
        };
        let width_start = i;
        while i < fmt.len() && fmt[i].is_ascii_digit() {
            i += 1;
        }
        if i < fmt.len() && fmt[i] == b'(' {
            let pre_num: Option<(bool, u64)> = if i > width_start {
                parse_int_arg(&fmt[width_start..i]).map(|v| (has_minus, v.unsigned_abs()))
            } else {
                None
            };
            i += 1; // consume '('
            let post_neg = if i < fmt.len() && fmt[i] == b'-' {
                i += 1;
                true
            } else {
                false
            };
            let post_digits = i;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                i += 1;
            }
            let (is_neg, abs_num) = if i > post_digits {
                (
                    post_neg,
                    parse_int_arg(&fmt[post_digits..i])
                        .unwrap_or(0)
                        .unsigned_abs(),
                )
            } else {
                pre_num.unwrap_or((false, 0))
            };
            let test_num: i64 = if is_neg {
                -(abs_num as i64)
            } else {
                abs_num as i64
            };
            if i + 1 >= fmt.len() {
                return Ok(false);
            }
            let cond_char = fmt[i];
            let delim = fmt[i + 1];
            i += 2;
            let Some((true_part, false_part, end_idx)) = split_ternary_branches(fmt, i, delim)
            else {
                return Ok(false);
            };
            i = end_idx;
            let spec_val = specs
                .iter()
                .rev()
                .find(|&&(k, _)| k == cond_char)
                .map(|&(_, v)| v);
            let is_true = if non_empty_mode {
                spec_val.is_some_and(|v| {
                    if is_neg {
                        v.len() <= abs_num as usize
                    } else {
                        v.len() > abs_num as usize
                    }
                })
            } else {
                let val_num = match spec_val {
                    Some(raw) if !raw.is_empty() => {
                        eval_arith_int_arg(raw, state, world, host)?.unwrap_or(0)
                    }
                    _ => 0,
                };
                val_num == test_num
            };
            let branch = if is_true { true_part } else { false_part };
            if !expand_zformat_slice(branch, specs, non_empty_mode, state, world, host, out)? {
                return Ok(false);
            }
            continue;
        }
        let min_width: usize = if i > width_start {
            std::str::from_utf8(&fmt[width_start..i])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
        } else {
            0
        };
        let max_width: Option<usize> = if i < fmt.len() && fmt[i] == b'.' {
            i += 1;
            let ms = i;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                i += 1;
            }
            std::str::from_utf8(&fmt[ms..i])
                .ok()
                .and_then(|s| s.parse().ok())
        } else {
            None
        };
        if i >= fmt.len() {
            break;
        }
        let code = fmt[i];
        i += 1;
        let raw_rep = specs
            .iter()
            .rev()
            .find(|&&(k, _)| k == code)
            .map_or(b"".as_slice(), |&(_, v)| v);
        let replacement = match max_width {
            Some(mw) if raw_rep.len() > mw => &raw_rep[..mw],
            _ => raw_rep,
        };
        if min_width > replacement.len() {
            let pad = min_width - replacement.len();
            // Zsh `zformat`: positive min-width pads on the right (left-aligned); `-` pads on the left.
            if has_minus {
                out.resize(out.len() + pad, b' ');
                out.extend_from_slice(replacement);
            } else {
                out.extend_from_slice(replacement);
                out.resize(out.len() + pad, b' ');
            }
        } else {
            out.extend_from_slice(replacement);
        }
    }
    Ok(true)
}

fn split_ternary_branches(fmt: &[u8], start: usize, delim: u8) -> Option<(&[u8], &[u8], usize)> {
    let mut i = start;
    let mut depth = 0usize;
    let mut sep_pos: Option<usize> = None;
    while i < fmt.len() {
        if fmt[i] == b'%' && i + 1 < fmt.len() {
            let next = fmt[i + 1];
            if next == b'(' {
                depth += 1;
                i += 2;
                continue;
            }
            if next == b')' || next == b'%' || next == delim {
                i += 2;
                continue;
            }
            // Check `%<digits>(` nested ternary
            let mut j = i + 1;
            if j < fmt.len() && fmt[j] == b'-' {
                j += 1;
            }
            while j < fmt.len() && fmt[j].is_ascii_digit() {
                j += 1;
            }
            if j < fmt.len() && fmt[j] == b'(' {
                depth += 1;
                i = j + 1;
                continue;
            }
        }
        if depth == 0 && sep_pos.is_none() && fmt[i] == delim {
            sep_pos = Some(i);
            i += 1;
            continue;
        }
        if fmt[i] == b')' {
            if depth == 0 {
                let sep = sep_pos?;
                return Some((&fmt[start..sep], &fmt[sep + 1..i], i + 1));
            }
            depth -= 1;
        }
        i += 1;
    }
    None
}

fn zformat_align<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_builtin_stderr(state, world, "zformat", "not enough arguments for -a");
        return Ok(ExitStatus::FAILURE);
    }
    let arr_name = args[0].as_bytes();
    if !is_valid_ident(arr_name) {
        write_builtin_stderr(state, world, "zformat", "invalid array name");
        return Ok(ExitStatus::FAILURE);
    }
    let sep = args[1].as_bytes();
    let mut pairs: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::with_capacity(args.len() - 2);
    let mut max_left = 0usize;

    for spec in &args[2..] {
        let (left, right) = split_zformat_spec(spec.as_bytes());
        if right.is_some() {
            max_left = max_left.max(left.len());
        }
        pairs.push((left, right));
    }

    let mut out_arr = Vec::with_capacity(pairs.len());
    for (left, right) in pairs {
        let mut line =
            Vec::with_capacity(max_left + sep.len() + right.as_ref().map_or(0, Vec::len));
        line.extend_from_slice(&left);
        if let Some(r) = right {
            let pad = max_left.saturating_sub(left.len());
            line.resize(line.len() + pad, b' ');
            line.extend_from_slice(sep);
            line.extend_from_slice(&r);
        }
        out_arr.push(SmallBytes::from(line));
    }

    if arr_name == b"argv"
        && state
            .interner
            .lookup(b"argv")
            .and_then(|s| state.scopes.get(s, state.policy.scope_mode))
            .is_none()
    {
        state.scopes.set_positional_params(out_arr);
        return Ok(ExitStatus::SUCCESS);
    }

    let sym = state.intern(arr_name);
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::DenseArray(out_arr),
        AssignScope::Default,
        &policy,
    )?;
    Ok(ExitStatus::SUCCESS)
}

fn split_zformat_spec(raw: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut left = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() && matches!(raw[i + 1], b':' | b'\\') {
            left.push(raw[i + 1]);
            i += 2;
        } else if raw[i] == b':' {
            return (left, Some(raw[i + 1..].to_vec()));
        } else {
            left.push(raw[i]);
            i += 1;
        }
    }
    (left, None)
}
