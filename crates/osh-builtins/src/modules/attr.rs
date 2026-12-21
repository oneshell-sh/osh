//! Zsh `zsh/attr` module builtins (`zgetattr`, `zsetattr`, `zdelattr`, `zlistattr`).

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, write_all_fd, write_builtin_stderr};

fn parse_h_flag<'a, W: OsWorld>(
    cmd: &str,
    args: &'a [SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<(bool, &'a [SmallBytes]), ExitStatus> {
    let mut fp = FlagParser::new(args);
    let mut follow_symlinks = true;
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'h' => follow_symlinks = false,
            _ => return Err(fp.bad_option(state, world, cmd, c)),
        }
    }
    Ok((follow_symlinks, fp.rest()))
}

fn to_nfb<W: OsWorld>(
    cmd: &str,
    raw: &[u8],
    state: &ShellState,
    world: &mut W,
) -> Option<NulFreeBytes> {
    match NulFreeBytes::new(raw.to_vec()) {
        Ok(n) => Some(n),
        Err(_) => {
            write_builtin_stderr(state, world, cmd, "argument contains NUL byte");
            None
        }
    }
}

/// `zgetattr [-h] filename attribute [parameter]`
pub(crate) fn builtin_zgetattr<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let (follow, rest) = match parse_h_flag("zgetattr", args, state, world) {
        Ok(v) => v,
        Err(rc) => return Ok(rc),
    };
    if rest.len() < 2 {
        write_builtin_stderr(state, world, "zgetattr", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    if rest.len() > 3 {
        write_builtin_stderr(state, world, "zgetattr", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(path) = to_nfb("zgetattr", rest[0].as_bytes(), state, world) else {
        return Ok(ExitStatus::FAILURE);
    };
    let Some(attr) = to_nfb("zgetattr", rest[1].as_bytes(), state, world) else {
        return Ok(ExitStatus::FAILURE);
    };
    let val = match world.get_xattr(&path, &attr, follow) {
        Ok(bytes) => bytes,
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "zgetattr",
                &format!(
                    "{}: {}",
                    String::from_utf8_lossy(rest[0].as_bytes()),
                    err.to_io_error()
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
    };
    if let Some(param) = rest.get(2) {
        if !is_valid_ident(param.as_bytes()) {
            write_builtin_stderr(state, world, "zgetattr", "invalid parameter name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(param.as_bytes());
        let policy = state.core.options;
        state.core.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(val)),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        let mut out = val;
        out.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zsetattr [-h] filename attribute value`
pub(crate) fn builtin_zsetattr<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let (follow, rest) = match parse_h_flag("zsetattr", args, state, world) {
        Ok(v) => v,
        Err(rc) => return Ok(rc),
    };
    if rest.len() < 3 {
        write_builtin_stderr(state, world, "zsetattr", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    if rest.len() > 3 {
        write_builtin_stderr(state, world, "zsetattr", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(path) = to_nfb("zsetattr", rest[0].as_bytes(), state, world) else {
        return Ok(ExitStatus::FAILURE);
    };
    let Some(attr) = to_nfb("zsetattr", rest[1].as_bytes(), state, world) else {
        return Ok(ExitStatus::FAILURE);
    };
    if let Err(err) = world.set_xattr(&path, &attr, rest[2].as_bytes(), follow) {
        write_builtin_stderr(
            state,
            world,
            "zsetattr",
            &format!(
                "{}: {}",
                String::from_utf8_lossy(rest[0].as_bytes()),
                err.to_io_error()
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zdelattr [-h] filename attribute ...`
pub(crate) fn builtin_zdelattr<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let (follow, rest) = match parse_h_flag("zdelattr", args, state, world) {
        Ok(v) => v,
        Err(rc) => return Ok(rc),
    };
    if rest.len() < 2 {
        write_builtin_stderr(state, world, "zdelattr", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(path) = to_nfb("zdelattr", rest[0].as_bytes(), state, world) else {
        return Ok(ExitStatus::FAILURE);
    };
    let mut status = ExitStatus::SUCCESS;
    for raw_attr in &rest[1..] {
        let Some(attr) = to_nfb("zdelattr", raw_attr.as_bytes(), state, world) else {
            return Ok(ExitStatus::FAILURE);
        };
        if let Err(err) = world.remove_xattr(&path, &attr, follow) {
            write_builtin_stderr(
                state,
                world,
                "zdelattr",
                &format!(
                    "{}: {}",
                    String::from_utf8_lossy(rest[0].as_bytes()),
                    err.to_io_error()
                ),
            );
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zlistattr [-h] filename [parameter]`
pub(crate) fn builtin_zlistattr<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let (follow, rest) = match parse_h_flag("zlistattr", args, state, world) {
        Ok(v) => v,
        Err(rc) => return Ok(rc),
    };
    if rest.is_empty() {
        write_builtin_stderr(state, world, "zlistattr", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    if rest.len() > 2 {
        write_builtin_stderr(state, world, "zlistattr", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(path) = to_nfb("zlistattr", rest[0].as_bytes(), state, world) else {
        return Ok(ExitStatus::FAILURE);
    };
    let attrs = match world.list_xattr(&path, follow) {
        Ok(list) => list,
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "zlistattr",
                &format!(
                    "{}: {}",
                    String::from_utf8_lossy(rest[0].as_bytes()),
                    err.to_io_error()
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
    };
    if let Some(param) = rest.get(1) {
        if !is_valid_ident(param.as_bytes()) {
            write_builtin_stderr(state, world, "zlistattr", "invalid parameter name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(param.as_bytes());
        let policy = state.core.options;
        state
            .core
            .scopes
            .set_var(sym, Value::DenseArray(attrs), AssignScope::Default, &policy)?;
    } else {
        let mut out = Vec::new();
        for attr in &attrs {
            out.extend_from_slice(attr.as_bytes());
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(ExitStatus::SUCCESS)
}
