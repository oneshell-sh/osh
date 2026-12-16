//! Lazy `$fpath` search and `autoload -Uz` function materialization.

use std::sync::Arc;

use osh_core::{AliasMode, DialectId, NulFreeBytes, SmallBytes, Symbol};
use osh_state::{AutoloadSpec, FunctionEntry};
use osh_sys::{OpenFlags, OsWorld};

use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Result of resolving an autoloaded function on `$fpath`.
pub(super) enum AutoloadOutcome {
    Loaded(Arc<FunctionEntry>),
    NotFound,
}

/// Searches `$fpath` for `cmd_name`, loads and defines it via [`crate::EvalHost::eval_bytes`],
/// removes `sym` from `state.autoloads`, and returns the materialized [`FunctionEntry`].
pub(super) fn load_autoloaded_function<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    cmd_name: &[u8],
    spec: AutoloadSpec,
) -> Result<AutoloadOutcome, VmError> {
    let fpath_dirs = resolve_fpath_dirs(ctx);
    let Some((found_path, file_bytes)) = read_autoload_file(ctx.world, &fpath_dirs, cmd_name)?
    else {
        return Ok(AutoloadOutcome::NotFound);
    };

    let saved_alias_mode = ctx.state.syntax.alias_mode;
    let saved_source_file = ctx.state.current_source_file.clone();
    if spec.unaliased {
        ctx.state.syntax.alias_mode = AliasMode::Disabled;
    }
    ctx.state.current_source_file = Some(found_path.clone());

    let needs_wrap = !spec.ksh_style && !defines_self_function(&file_bytes, cmd_name);
    let eval_res = if needs_wrap {
        let wrapped = wrap_zsh_autoload_body(cmd_name, &file_bytes);
        ctx.host
            .eval_bytes(ctx.state, ctx.world, DialectId::Zsh, &wrapped)
    } else {
        let res = ctx
            .host
            .eval_bytes(ctx.state, ctx.world, DialectId::Zsh, &file_bytes);
        if res.is_ok() && !ctx.state.functions.contains(sym) {
            let wrapped = wrap_zsh_autoload_body(cmd_name, &file_bytes);
            ctx.host
                .eval_bytes(ctx.state, ctx.world, DialectId::Zsh, &wrapped)
        } else {
            res
        }
    };

    ctx.state.syntax.alias_mode = saved_alias_mode;
    ctx.state.current_source_file = saved_source_file;
    eval_res?;

    let _ = ctx
        .state
        .functions_mut()
        .set_source(sym, Some(found_path), 1);
    ctx.state.autoloads.remove(sym);

    Ok(match ctx.state.functions.get(sym).cloned() {
        Some(entry) => AutoloadOutcome::Loaded(entry),
        None => AutoloadOutcome::NotFound,
    })
}

fn resolve_fpath_dirs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Vec<SmallBytes> {
    let mode = ctx.state.policy.scope_mode;
    if let Some(sym) = ctx.state.interner.lookup(b"fpath")
        && let Some(slot) = ctx.state.scopes.get(sym, mode)
        && let Some(ref val) = slot.value
    {
        let elems = val.as_slice_elements();
        if !elems.is_empty() {
            return elems;
        }
    }
    if let Some(sym) = ctx.state.interner.lookup(b"FPATH")
        && let Some(slot) = ctx.state.scopes.get(sym, mode)
        && let Some(ref val) = slot.value
    {
        let raw = val.to_scalar_bytes(b':');
        let elems: Vec<SmallBytes> = raw
            .as_bytes()
            .split(|&b| b == b':')
            .filter(|s| !s.is_empty())
            .map(SmallBytes::from_slice)
            .collect();
        if !elems.is_empty() {
            return elems;
        }
    }
    if ctx.state.fpath.is_empty() {
        ctx.state.init_default_fpath();
    }
    ctx.state.fpath.clone()
}

fn read_autoload_file<W: OsWorld>(
    world: &mut W,
    fpath_dirs: &[SmallBytes],
    cmd_name: &[u8],
) -> Result<Option<(SmallBytes, Vec<u8>)>, VmError> {
    if cmd_name.is_empty() || cmd_name.contains(&0) {
        return Ok(None);
    }
    for dir in fpath_dirs {
        let dir_bytes = dir.as_bytes();
        if dir_bytes.is_empty() {
            continue;
        }
        let mut candidate = Vec::with_capacity(dir_bytes.len() + 1 + cmd_name.len());
        candidate.extend_from_slice(dir_bytes);
        if !candidate.ends_with(b"/") {
            candidate.push(b'/');
        }
        candidate.extend_from_slice(cmd_name);
        let Ok(nfb) = NulFreeBytes::new(candidate) else {
            continue;
        };
        if !world.stat(&nfb).is_ok_and(|m| m.is_file) {
            continue;
        }
        let Ok(fd) = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) else {
            continue;
        };
        let mut content = Vec::new();
        let mut buf = [0u8; 4096];
        let mut read_err = None;
        loop {
            match world.read_fd(fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => content.extend_from_slice(&buf[..n]),
                Err(err) if err.is_interrupted() => continue,
                Err(err) => {
                    read_err = Some(err);
                    break;
                }
            }
        }
        let _ = world.close_fd(fd);
        if let Some(err) = read_err {
            return Err(VmError::Sys(err));
        }
        return Ok(Some((SmallBytes::from_slice(nfb.as_bytes()), content)));
    }
    Ok(None)
}

fn wrap_zsh_autoload_body(cmd_name: &[u8], body: &[u8]) -> Vec<u8> {
    let mut wrapped = Vec::with_capacity(cmd_name.len() + body.len() + 16);
    wrapped.extend_from_slice(b"function ");
    wrapped.extend_from_slice(cmd_name);
    wrapped.extend_from_slice(b" {\n");
    wrapped.extend_from_slice(body);
    if !body.ends_with(b"\n") {
        wrapped.push(b'\n');
    }
    wrapped.extend_from_slice(b"}\n");
    wrapped
}

fn defines_self_function(body: &[u8], cmd_name: &[u8]) -> bool {
    for line in body.split(|&b| b == b'\n') {
        let trimmed = trim_leading_ws(line);
        if trimmed.is_empty() || trimmed.starts_with(b"#") {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(cmd_name) {
            let after = trim_leading_ws(rest);
            if after.starts_with(b"()") {
                return true;
            }
        }
        if let Some(rest) = trimmed.strip_prefix(b"function")
            && rest.first().is_some_and(|&b| b == b' ' || b == b'\t')
        {
            let after_kw = trim_leading_ws(rest);
            if let Some(after_name) = after_kw.strip_prefix(cmd_name)
                && after_name
                    .first()
                    .is_none_or(|&b| matches!(b, b' ' | b'\t' | b'(' | b'{' | b'\r'))
            {
                return true;
            }
        }
    }
    false
}

fn trim_leading_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first == b' ' || first == b'\t' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    bytes
}
