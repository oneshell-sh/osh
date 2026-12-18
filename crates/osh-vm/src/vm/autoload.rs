//! Lazy `$fpath` search and `autoload -Uz` function materialization.

use std::sync::Arc;

use osh_core::{AliasMode, ExitStatus, NulFreeBytes, SmallBytes, Symbol};
use osh_state::{AutoloadSpec, FunctionEntry};
use osh_sys::{FileMeta, OpenFlags, OsWorld};

use crate::error::{ControlFlow, VmError};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Result of resolving an autoloaded function on `$fpath`.
pub(super) enum AutoloadOutcome {
    Loaded(Arc<FunctionEntry>),
    Returned(ExitStatus),
    NotFound,
}

/// Searches `$fpath` for `cmd_name`, loads and defines it via [`crate::EvalHost::eval_bytes`],
/// removes `sym` from `state.autoloads`, and returns the materialized [`FunctionEntry`].
pub(super) fn load_autoloaded_function<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    sym: Symbol,
    cmd_name: &[u8],
    spec: &AutoloadSpec,
) -> Result<AutoloadOutcome, VmError> {
    let found = if let Some(ref explicit) = spec.explicit_path {
        if let Some(pair) = read_single_autoload_file(ctx.world, explicit.as_bytes())? {
            Some(pair)
        } else if spec.resolve_default_fpath {
            let fpath_dirs = resolve_fpath_dirs(ctx);
            read_autoload_file(ctx.world, &fpath_dirs, cmd_name)?
        } else {
            None
        }
    } else {
        let fpath_dirs = resolve_fpath_dirs(ctx);
        read_autoload_file(ctx.world, &fpath_dirs, cmd_name)?
    };
    let Some((raw_found_path, found_meta, file_bytes)) = found else {
        return Ok(AutoloadOutcome::NotFound);
    };
    let found_path = absolutize_path(ctx.world, raw_found_path.as_bytes());

    let sticky_for_load = spec
        .sticky_emulation
        .as_deref()
        .cloned()
        .or_else(|| ctx.vm.autoload_sticky.remove(&sym))
        .or_else(|| ctx.state.active_sticky.as_deref().cloned());
    let saved_sticky = sticky_for_load
        .as_ref()
        .and_then(|s| crate::vm::sticky::enter_sticky_emulation(ctx.state, Some(s)));

    let saved_alias_mode = ctx.state.syntax.alias_mode;
    let saved_comments = ctx.state.syntax.interactive_comments;
    let saved_source_file = ctx.state.current_source_file.clone();
    let saved_lineno = ctx.state.current_lineno;
    if spec.unaliased {
        ctx.state.syntax.alias_mode = AliasMode::Disabled;
    }
    ctx.state.syntax.interactive_comments = true;
    ctx.state.current_source_file = Some(found_path.clone());
    ctx.state
        .eval_context
        .push(SmallBytes::from("loadautofunc"));

    let load_dialect = ctx.state.policy.dialect;
    let ksh_style = spec.ksh_style || ctx.state.hot_opt(osh_state::HotOptions::KSH_AUTOLOAD);
    let is_sole_fn_def = !ksh_style && looks_like_sole_fn_def(cmd_name, &file_bytes);
    let eval_res = if is_sole_fn_def {
        ctx.host.eval_autoload_bytes(
            ctx.state,
            ctx.world,
            load_dialect,
            &found_path,
            found_meta,
            &file_bytes,
            false,
        )
    } else if !ksh_style {
        let wrapped = wrap_zsh_autoload_body(cmd_name, &file_bytes);
        ctx.host.eval_autoload_bytes(
            ctx.state,
            ctx.world,
            load_dialect,
            &found_path,
            found_meta,
            &wrapped,
            true,
        )
    } else {
        let res = ctx.host.eval_autoload_bytes(
            ctx.state,
            ctx.world,
            load_dialect,
            &found_path,
            found_meta,
            &file_bytes,
            false,
        );
        if res.is_ok() && !ctx.state.functions.contains(sym) {
            let wrapped = wrap_zsh_autoload_body(cmd_name, &file_bytes);
            ctx.host.eval_autoload_bytes(
                ctx.state,
                ctx.world,
                load_dialect,
                &found_path,
                found_meta,
                &wrapped,
                true,
            )
        } else {
            res
        }
    };

    ctx.state.eval_context.pop();
    ctx.state.syntax.alias_mode = saved_alias_mode;
    ctx.state.syntax.interactive_comments = saved_comments;
    ctx.state.current_source_file = saved_source_file;
    ctx.state.current_lineno = saved_lineno;
    if let Some(saved) = saved_sticky {
        crate::vm::sticky::leave_sticky_emulation(ctx.state, *saved);
    }
    match eval_res {
        Ok(_) => {}
        Err(VmError::Control(ControlFlow::Return(st))) => {
            ctx.state.last_status = st;
            return Ok(AutoloadOutcome::Returned(st));
        }
        Err(VmError::SyntaxError(msg)) => {
            crate::vm::xtrace::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            ctx.state.last_status = osh_core::ExitStatus::FAILURE;
            return Ok(AutoloadOutcome::Returned(osh_core::ExitStatus::FAILURE));
        }
        Err(err) => return Err(err),
    }

    let _ = ctx
        .state
        .functions_mut()
        .set_source(sym, Some(found_path), 0);
    if let Some(sticky) = sticky_for_load {
        let _ = ctx
            .state
            .functions_mut()
            .set_sticky_emulation(sym, Some(sticky));
    }
    ctx.state.autoloads.remove(sym);

    Ok(match ctx.state.functions.get(sym).cloned() {
        Some(entry) => AutoloadOutcome::Loaded(entry),
        None => AutoloadOutcome::NotFound,
    })
}

/// Attempts to resolve and build a [`osh_sys::SpawnSpec`] for a script with a slashless `#!` shebang.
pub(super) fn build_slashless_shebang_spec<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    spec: &osh_sys::SpawnSpec,
    pgid: Option<osh_core::Pgid>,
) -> Option<osh_sys::SpawnSpec> {
    let (interp, opt_arg) = read_slashless_shebang(ctx.world, &spec.program)?;
    let resolved = crate::vm::exec::resolve_command_path(ctx, &interp)?;
    let mut new_argv = Vec::with_capacity(spec.argv.len() + 2);
    new_argv.push(resolved.clone());
    if let Some(arg) = opt_arg {
        new_argv.push(NulFreeBytes::new(arg).ok()?);
    }
    new_argv.push(spec.program.clone());
    new_argv.extend(spec.argv.iter().skip(1).cloned());
    Some(crate::vm::exec::build_external_spawn_spec(
        ctx.state,
        resolved,
        new_argv,
        Vec::new(),
        Vec::new(),
        pgid,
    ))
}

/// Parses a slashless `#!<interp>[ <arg>]` shebang line from an executable script (max 128 bytes).
pub(super) fn read_slashless_shebang<W: OsWorld>(
    world: &mut W,
    program: &NulFreeBytes,
) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let fd = world.open_fd(program, OpenFlags::READ_ONLY, 0).ok()?;
    let mut buf = [0u8; 128];
    let n = world.read_fd(fd, &mut buf).unwrap_or(0);
    let _ = world.close_fd(fd);
    let rest = buf[..n].strip_prefix(b"#!")?;
    let nl_pos = rest.iter().position(|&b| b == b'\n');
    if nl_pos.is_none() && n == buf.len() {
        return None;
    }
    let line = rest[..nl_pos.unwrap_or(rest.len())]
        .strip_suffix(b"\r")
        .unwrap_or(&rest[..nl_pos.unwrap_or(rest.len())]);
    let trimmed = line
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t'))
        .map_or(&[][..], |s| &line[s..]);
    let split = trimmed
        .iter()
        .position(|b| matches!(b, b' ' | b'\t'))
        .unwrap_or(trimmed.len());
    let interp = &trimmed[..split];
    if interp.is_empty() || interp.contains(&b'/') {
        return None;
    }
    let opt_arg = trimmed[split..].trim_ascii();
    Some((
        interp.to_vec(),
        (!opt_arg.is_empty()).then(|| opt_arg.to_vec()),
    ))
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
) -> Result<Option<(SmallBytes, FileMeta, Vec<u8>)>, VmError> {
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
        let Ok(meta) = world.stat(&nfb) else {
            continue;
        };
        if !meta.is_file {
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
        return Ok(Some((
            SmallBytes::from_slice(nfb.as_bytes()),
            meta,
            content,
        )));
    }
    Ok(None)
}

fn read_single_autoload_file<W: OsWorld>(
    world: &mut W,
    path: &[u8],
) -> Result<Option<(SmallBytes, FileMeta, Vec<u8>)>, VmError> {
    if path.is_empty() || path.contains(&0) {
        return Ok(None);
    }
    let Ok(nfb) = NulFreeBytes::new(path) else {
        return Ok(None);
    };
    let Ok(meta) = world.stat(&nfb) else {
        return Ok(None);
    };
    if !meta.is_file {
        return Ok(None);
    }
    let Ok(fd) = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) else {
        return Ok(None);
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
    Ok(Some((
        SmallBytes::from_slice(nfb.as_bytes()),
        meta,
        content,
    )))
}

fn absolutize_path<W: OsWorld>(world: &W, raw: &[u8]) -> SmallBytes {
    let full = if raw.starts_with(b"/") {
        raw.to_vec()
    } else {
        let mut cwd = world
            .getcwd()
            .map(|c| c.as_bytes().to_vec())
            .unwrap_or_else(|_| b"/".to_vec());
        if !cwd.ends_with(b"/") {
            cwd.push(b'/');
        }
        cwd.extend_from_slice(raw);
        cwd
    };
    let mut comps: Vec<&[u8]> = Vec::new();
    for seg in full.split(|&b| b == b'/') {
        match seg {
            b"" | b"." => {}
            b".." => {
                comps.pop();
            }
            other => comps.push(other),
        }
    }
    let mut out = Vec::new();
    if comps.is_empty() {
        out.push(b'/');
    } else {
        for c in comps {
            out.push(b'/');
            out.extend_from_slice(c);
        }
    }
    SmallBytes::from(out)
}

fn looks_like_sole_fn_def(cmd_name: &[u8], body: &[u8]) -> bool {
    let trimmed = body
        .iter()
        .position(|&b| !b.is_ascii_whitespace())
        .map_or(&b""[..], |s| &body[s..]);
    let trimmed = trimmed
        .iter()
        .rposition(|&b| !b.is_ascii_whitespace())
        .map_or(&b""[..], |e| &trimmed[..=e]);
    if !trimmed.ends_with(b"}") {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix(cmd_name) {
        let rest = rest
            .iter()
            .position(|&b| !b.is_ascii_whitespace())
            .map_or(&b""[..], |s| &rest[s..]);
        if rest.starts_with(b"()") {
            return true;
        }
    }
    false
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
