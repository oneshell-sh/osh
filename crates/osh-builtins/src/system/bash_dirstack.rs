//! Directory stack (`pushd`, `popd`, `dirs`) and `umask` builtins with full Bash 5.3 parity.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_state::{ShellState, logical_cwd};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::{CdOpts, change_directory_as, push_dir_stack};
use crate::flags::FlagParser;
use crate::usage::report_usage;
use crate::util::{get_var_scalar, write_all_fd, write_builtin_stderr};

/// `pushd [-n] [dir | +n | -n]`
pub(crate) fn builtin_pushd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.get(osh_core::OptId::Restricted)
        || state.core.options.get(osh_core::OptId::Restricted)
    {
        write_builtin_stderr(state, world, "pushd", "restricted");
        return Ok(ExitStatus::FAILURE);
    }
    if state.core.options.dialect == DialectId::Bash {
        return bash_pushd(args, state, world, host);
    }
    let cur = logical_cwd(state, world);
    let mut cd_opts = CdOpts {
        physical: state.core.options.get(osh_core::OptId::ChaseLinks),
        ..CdOpts::default()
    };
    let mut args = args;
    if args.first().is_some_and(|a| a.as_bytes() == b"-q") {
        cd_opts.quiet = true;
        args = &args[1..];
    }
    if args.is_empty() {
        if state.core.options.get(osh_core::OptId::PushdToHome) {
            let Some(home) = get_var_scalar(state, b"HOME").filter(|h| !h.is_empty()) else {
                write_builtin_stderr(state, world, "pushd", "HOME not set");
                return Ok(ExitStatus::FAILURE);
            };
            let status = change_directory_as("pushd", &home, cd_opts, state, world, host)?;
            if status.is_success() {
                push_dir_stack(state, cur);
                if !cd_opts.quiet {
                    print_zsh_dirstack(state, world)?;
                }
            }
            return Ok(status);
        }
        let Some(top) = state.session.dir_stack.pop() else {
            write_builtin_stderr(state, world, "pushd", "no other directory");
            return Ok(ExitStatus::FAILURE);
        };
        let status = change_directory_as("pushd", &top, cd_opts, state, world, host)?;
        if status.is_success() {
            push_dir_stack(state, cur);
            if !cd_opts.quiet {
                print_zsh_dirstack(state, world)?;
            }
        } else {
            state.session.dir_stack.push(top);
        }
        return Ok(status);
    }

    let first = args[0].as_bytes();
    if let Some((is_plus, n)) = parse_stack_offset(first) {
        let mut stack = build_stack(&cur, state);
        if n >= stack.len() {
            write_builtin_stderr(state, world, "pushd", "no such entry in dir stack");
            return Ok(ExitStatus::FAILURE);
        }
        let from_left = is_plus ^ state.core.options.get(osh_core::OptId::PushdMinus);
        let pos = if from_left { n } else { stack.len() - 1 - n };
        stack.rotate_left(pos);
        let target = stack[0].clone();
        let status = change_directory_as("pushd", &target, cd_opts, state, world, host)?;
        if status.is_success() {
            state.session.dir_stack.clear();
            for d in stack.into_iter().skip(1).rev() {
                state.session.dir_stack.push(d);
            }
            if !cd_opts.quiet {
                print_zsh_dirstack(state, world)?;
            }
        }
        return Ok(status);
    }

    let status = change_directory_as("pushd", &args[0], cd_opts, state, world, host)?;
    if status.is_success() {
        push_dir_stack(state, cur);
        if !cd_opts.quiet {
            print_zsh_dirstack(state, world)?;
        }
    }
    Ok(status)
}

fn bash_pushd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut no_chdir = false;
    let mut saw_dashdash = false;
    let mut target_arg: Option<&SmallBytes> = None;
    for arg in args {
        let b = arg.as_bytes();
        if !saw_dashdash && b == b"--" {
            saw_dashdash = true;
            continue;
        }
        if !saw_dashdash && b == b"-n" {
            no_chdir = true;
            continue;
        }
        if !saw_dashdash && b.starts_with(b"-") && b.len() > 1 && parse_stack_offset(b).is_none() {
            let s = String::from_utf8_lossy(b);
            write_builtin_stderr(state, world, "pushd", &format!("{s}: invalid number"));
            return Ok(report_usage("pushd", state, world));
        }
        if b.starts_with(b"+") && b.len() > 1 && parse_stack_offset(b).is_none() {
            let s = String::from_utf8_lossy(b);
            write_builtin_stderr(state, world, "pushd", &format!("{s}: invalid number"));
            return Ok(report_usage("pushd", state, world));
        }
        if target_arg.is_none() {
            target_arg = Some(arg);
        }
    }

    let cur = logical_cwd(state, world);
    let cd_opts = CdOpts {
        physical: state.core.options.get(osh_core::OptId::ChaseLinks),
        ..CdOpts::default()
    };

    match target_arg {
        None => {
            let Some(top) = state.session.dir_stack.pop() else {
                write_builtin_stderr(state, world, "pushd", "no other directory");
                return Ok(ExitStatus::FAILURE);
            };
            if no_chdir {
                state.session.dir_stack.push(top);
                return Ok(ExitStatus::SUCCESS);
            } else {
                let status = change_directory_as("pushd", &top, cd_opts, state, world, host)?;
                if !status.is_success() {
                    state.session.dir_stack.push(top);
                    return Ok(status);
                }
                state.session.dir_stack.push(cur);
            }
        }
        Some(arg) => {
            if let Some((is_plus, n)) = parse_stack_offset(arg.as_bytes()) {
                let mut stack = build_stack(&cur, state);
                if n >= stack.len() {
                    let s = String::from_utf8_lossy(arg.as_bytes());
                    write_builtin_stderr(
                        state,
                        world,
                        "pushd",
                        &format!("{s}: directory stack index out of range"),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
                let pos = if is_plus { n } else { stack.len() - 1 - n };
                stack.rotate_left(pos);
                let target = stack[0].clone();
                if !no_chdir {
                    let status =
                        change_directory_as("pushd", &target, cd_opts, state, world, host)?;
                    if !status.is_success() {
                        return Ok(status);
                    }
                }
                state.session.dir_stack.clear();
                for d in stack.into_iter().skip(1).rev() {
                    state.session.dir_stack.push(d);
                }
                if no_chdir {
                    return Ok(ExitStatus::SUCCESS);
                }
            } else if no_chdir {
                state.session.dir_stack.push(arg.clone());
            } else {
                let status = change_directory_as("pushd", arg, cd_opts, state, world, host)?;
                if !status.is_success() {
                    return Ok(status);
                }
                state.session.dir_stack.push(cur);
            }
        }
    }

    print_dirs_output(state, world, false, false, false, None)?;
    Ok(ExitStatus::SUCCESS)
}

/// `popd [-n] [+n | -n]`
pub(crate) fn builtin_popd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.get(osh_core::OptId::Restricted) {
        write_builtin_stderr(state, world, "popd", "restricted");
        return Ok(ExitStatus::FAILURE);
    }
    if state.core.options.dialect == DialectId::Bash {
        return bash_popd(args, state, world, host);
    }
    let mut cd_opts = CdOpts {
        physical: state.core.options.get(osh_core::OptId::ChaseLinks),
        ..CdOpts::default()
    };
    let mut args = args;
    if args.first().is_some_and(|a| a.as_bytes() == b"-q") {
        cd_opts.quiet = true;
        args = &args[1..];
    }
    let status = if let Some(first) = args.first()
        && let Some((is_plus, n)) = parse_stack_offset(first.as_bytes())
    {
        let cur = logical_cwd(state, world);
        let mut stack = build_stack(&cur, state);
        if n >= stack.len() {
            write_builtin_stderr(state, world, "popd", "no such entry in dir stack");
            return Ok(ExitStatus::FAILURE);
        }
        let from_left = is_plus ^ state.core.options.get(osh_core::OptId::PushdMinus);
        let pos = if from_left { n } else { stack.len() - 1 - n };
        if pos == 0 {
            let Some(prev) = state.session.dir_stack.pop() else {
                write_builtin_stderr(state, world, "popd", "directory stack empty");
                return Ok(ExitStatus::FAILURE);
            };
            change_directory_as("popd", &prev, cd_opts, state, world, host)?
        } else {
            stack.remove(pos);
            state.session.dir_stack.clear();
            for d in stack.into_iter().skip(1).rev() {
                state.session.dir_stack.push(d);
            }
            ExitStatus::SUCCESS
        }
    } else {
        let Some(prev) = state.session.dir_stack.pop() else {
            write_builtin_stderr(state, world, "popd", "directory stack empty");
            return Ok(ExitStatus::FAILURE);
        };
        change_directory_as("popd", &prev, cd_opts, state, world, host)?
    };
    if status.is_success() && !cd_opts.quiet {
        print_zsh_dirstack(state, world)?;
    }
    Ok(status)
}

fn bash_popd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut no_chdir = false;
    let mut saw_dashdash = false;
    let mut offset: Option<(bool, usize, &SmallBytes)> = None;
    for arg in args {
        let b = arg.as_bytes();
        if !saw_dashdash && b == b"--" {
            saw_dashdash = true;
            continue;
        }
        if saw_dashdash {
            break;
        }
        if !saw_dashdash && b == b"-n" {
            no_chdir = true;
            continue;
        }
        if let Some((is_plus, n)) = parse_stack_offset(b) {
            offset = Some((is_plus, n, arg));
            continue;
        }
        let s = String::from_utf8_lossy(b);
        if !saw_dashdash && (b.starts_with(b"-") || b.starts_with(b"+")) {
            write_builtin_stderr(state, world, "popd", &format!("{s}: invalid number"));
        } else {
            write_builtin_stderr(state, world, "popd", &format!("{s}: invalid argument"));
        }
        return Ok(report_usage("popd", state, world));
    }

    let total = 1 + state.session.dir_stack.len();
    let idx = match offset {
        None => 0,
        Some((is_plus, n, raw)) => {
            if n >= total {
                let s = String::from_utf8_lossy(raw.as_bytes());
                write_builtin_stderr(
                    state,
                    world,
                    "popd",
                    &format!("{s}: directory stack index out of range"),
                );
                return Ok(ExitStatus::FAILURE);
            }
            if is_plus { n } else { total - 1 - n }
        }
    };

    if idx == 0 {
        let Some(prev) = state.session.dir_stack.pop() else {
            write_builtin_stderr(state, world, "popd", "directory stack empty");
            return Ok(ExitStatus::FAILURE);
        };
        if !no_chdir {
            let cd_opts = CdOpts {
                physical: state.core.options.get(osh_core::OptId::ChaseLinks),
                ..CdOpts::default()
            };
            let status = change_directory_as("popd", &prev, cd_opts, state, world, host)?;
            if !status.is_success() {
                state.session.dir_stack.push(prev);
                return Ok(status);
            }
        }
    } else {
        let vec_idx = state.session.dir_stack.len() - idx;
        state.session.dir_stack.remove(vec_idx);
    }

    print_dirs_output(state, world, false, false, false, None)?;
    Ok(ExitStatus::SUCCESS)
}

/// `dirs [-clpv] [+n] [-n]`
pub(crate) fn builtin_dirs<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let mut numbered = false;
    let mut per_line = false;
    let mut long_paths = false;
    let mut clear = false;
    let mut offset: Option<(bool, usize)> = None;
    let mut saw_dashdash = false;

    for arg in args {
        let b = arg.as_bytes();
        if !saw_dashdash && b == b"--" {
            saw_dashdash = true;
            continue;
        }
        if let Some((is_plus, n)) = parse_stack_offset(b) {
            offset = Some((is_plus, n));
            continue;
        }
        if !saw_dashdash
            && b.starts_with(b"-")
            && b.len() > 1
            && b[1..]
                .iter()
                .all(|c| matches!(c, b'c' | b'l' | b'p' | b'v'))
        {
            for &c in &b[1..] {
                match c {
                    b'v' => {
                        numbered = true;
                        per_line = true;
                    }
                    b'p' => per_line = true,
                    b'l' => long_paths = true,
                    b'c' => clear = true,
                    _ => {}
                }
            }
            continue;
        }
        if is_bash {
            let s = String::from_utf8_lossy(b);
            if b.starts_with(b"-") || b.starts_with(b"+") {
                write_builtin_stderr(state, world, "dirs", &format!("{s}: invalid number"));
            } else {
                write_builtin_stderr(state, world, "dirs", &format!("{s}: invalid option"));
            }
            return Ok(report_usage("dirs", state, world));
        }
    }

    if clear {
        state.session.dir_stack.clear();
        return Ok(ExitStatus::SUCCESS);
    }

    if is_bash && let Some((is_plus, n)) = offset {
        let total = 1 + state.session.dir_stack.len();
        if n >= total {
            write_builtin_stderr(
                state,
                world,
                "dirs",
                &format!("{n}: directory stack index out of range"),
            );
            return Ok(ExitStatus::FAILURE);
        }
        let idx = if is_plus { n } else { total - 1 - n };
        print_dirs_output(state, world, numbered, per_line, long_paths, Some(idx))?;
        return Ok(ExitStatus::SUCCESS);
    }

    print_dirs_output(state, world, numbered, per_line, long_paths, None)?;
    Ok(ExitStatus::SUCCESS)
}

pub(super) fn parse_stack_offset(b: &[u8]) -> Option<(bool, usize)> {
    if b.len() >= 2 && (b[0] == b'+' || b[0] == b'-') && b[1..].iter().all(u8::is_ascii_digit) {
        let n = std::str::from_utf8(&b[1..]).ok()?.parse::<usize>().ok()?;
        Some((b[0] == b'+', n))
    } else {
        None
    }
}

pub(super) fn build_stack(cur: &SmallBytes, state: &ShellState) -> Vec<SmallBytes> {
    let mut stack = Vec::with_capacity(1 + state.session.dir_stack.len());
    stack.push(cur.clone());
    for d in state.session.dir_stack.iter().rev() {
        stack.push(d.clone());
    }
    stack
}

fn print_zsh_dirstack<W: OsWorld>(state: &ShellState, world: &mut W) -> Result<(), VmError> {
    if !state.core.interactive || state.core.options.get(osh_core::OptId::PushdSilent) {
        return Ok(());
    }
    print_dirs_output(state, world, false, false, false, None)
}

fn print_dirs_output<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    numbered: bool,
    per_line: bool,
    long_paths: bool,
    single_idx: Option<usize>,
) -> Result<(), VmError> {
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let cur = logical_cwd(state, world);
    let home = (!long_paths)
        .then(|| get_var_scalar(state, b"HOME"))
        .flatten()
        .filter(|h| !h.is_empty() && h.as_bytes() != b"/");
    let mut all: Vec<&[u8]> = vec![cur.as_bytes()];
    for d in state.session.dir_stack.iter().rev() {
        all.push(d.as_bytes());
    }
    let mut out = Vec::new();
    let indices: Vec<usize> = match single_idx {
        Some(idx) => vec![idx],
        None => (0..all.len()).collect(),
    };
    for (pos, &idx) in indices.iter().enumerate() {
        let d = all[idx];
        if numbered {
            if is_bash {
                out.extend_from_slice(format!("{idx:2}  ").as_bytes());
            } else {
                out.extend_from_slice(format!("{idx}\t").as_bytes());
            }
        } else if pos > 0 {
            out.push(if per_line { b'\n' } else { b' ' });
        }
        if let Some(ref h) = home
            && let Some(rest) = d.strip_prefix(h.as_bytes())
            && (rest.is_empty() || rest.starts_with(b"/"))
        {
            out.push(b'~');
            out.extend_from_slice(rest);
        } else {
            out.extend_from_slice(d);
        }
        if numbered {
            out.push(b'\n');
        }
    }
    if !numbered {
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(())
}

/// `umask [-p] [-S] [mask]`
pub(crate) fn builtin_umask<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let mut symbolic = false;
    let mut print_reusable = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'S' => symbolic = true,
            b'p' if is_bash => print_reusable = true,
            _ if is_bash => return Ok(fp.bad_option(state, world, "umask", c)),
            _ => {}
        }
    }
    let rest = fp.rest();
    if rest.is_empty() {
        let mask = world.umask(None);
        let mut line = String::new();
        if print_reusable {
            line.push_str("umask ");
            if symbolic {
                line.push_str("-S ");
            }
        }
        if symbolic {
            line.push_str(&format_umask_symbolic(mask));
        } else if state.core.options.dialect == DialectId::Zsh {
            line.push_str(&format!("{mask:03o}\n"));
        } else {
            line.push_str(&format!("{mask:04o}\n"));
        }
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }

    let raw = String::from_utf8_lossy(rest[0].as_bytes());
    let trimmed = raw.trim();
    if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        if let Ok(oct) = u32::from_str_radix(trimmed, 8)
            && oct <= 0o777
        {
            let _ = world.umask(Some(oct));
            return Ok(ExitStatus::SUCCESS);
        }
        let msg = if is_bash {
            format!("{trimmed}: octal number out of range")
        } else {
            format!("invalid mask: {raw}")
        };
        write_builtin_stderr(state, world, "umask", &msg);
        return Ok(ExitStatus::FAILURE);
    }
    match apply_symbolic_umask(world.umask(None), &raw) {
        Ok(new_mask) => {
            let _ = world.umask(Some(new_mask));
            Ok(ExitStatus::SUCCESS)
        }
        Err(msg) => {
            let err_msg = if is_bash {
                msg
            } else {
                format!("invalid mask: {raw}")
            };
            write_builtin_stderr(state, world, "umask", &err_msg);
            Ok(ExitStatus::FAILURE)
        }
    }
}

fn format_umask_symbolic(mask: u32) -> String {
    let perms = (!mask) & 0o777;
    let fmt_tri = |shift: u32| -> String {
        let bits = (perms >> shift) & 0o7;
        [(4, 'r'), (2, 'w'), (1, 'x')]
            .into_iter()
            .filter_map(|(b, ch)| ((bits & b) != 0).then_some(ch))
            .collect()
    };
    format!("u={},g={},o={}\n", fmt_tri(6), fmt_tri(3), fmt_tri(0))
}

fn apply_symbolic_umask(cur_mask: u32, spec: &str) -> Result<u32, String> {
    let mut perms = (!cur_mask) & 0o777;
    for clause in spec.split(',') {
        let bytes = clause.as_bytes();
        let mut i = 0;
        let mut who = 0u32;
        while i < bytes.len() {
            match bytes[i] {
                b'u' => who |= 0o700,
                b'g' => who |= 0o070,
                b'o' => who |= 0o007,
                b'a' => who |= 0o777,
                _ => break,
            }
            i += 1;
        }
        if who == 0 {
            who = 0o777;
        }
        if i >= bytes.len() {
            return Err("invalid symbolic mode operator".to_owned());
        }
        if !matches!(bytes[i], b'+' | b'-' | b'=') {
            return Err(format!(
                "`{}': invalid symbolic mode operator",
                bytes[i] as char
            ));
        }
        while i < bytes.len() {
            let op = bytes[i];
            if !matches!(op, b'+' | b'-' | b'=') {
                return Err(format!("`{}': invalid symbolic mode operator", op as char));
            }
            i += 1;
            let mut bits = 0u32;
            while i < bytes.len() && !matches!(bytes[i], b'+' | b'-' | b'=') {
                match bytes[i] {
                    b'r' => bits |= 0o444,
                    b'w' => bits |= 0o222,
                    b'x' => bits |= 0o111,
                    b'X' => {
                        if (perms & 0o111) != 0 {
                            bits |= 0o111;
                        }
                    }
                    b'u' => {
                        let u = (perms >> 6) & 0o7;
                        bits |= (u << 6) | (u << 3) | u;
                    }
                    b'g' => {
                        let g = (perms >> 3) & 0o7;
                        bits |= (g << 6) | (g << 3) | g;
                    }
                    b'o' => {
                        let o = perms & 0o7;
                        bits |= (o << 6) | (o << 3) | o;
                    }
                    other => {
                        return Err(format!(
                            "`{}': invalid symbolic mode character",
                            other as char
                        ));
                    }
                }
                i += 1;
            }
            let masked = bits & who;
            match op {
                b'+' => perms |= masked,
                b'-' => perms &= !masked,
                b'=' => perms = (perms & !who) | masked,
                _ => {}
            }
        }
    }
    Ok((!perms) & 0o777)
}
