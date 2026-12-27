//! Zsh `zsh/db/gdbm` module builtins (`ztie`, `zuntie`, `zgdbmpath`).

use std::sync::Arc;

use osh_core::{ExitStatus, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::zgdbm::{ZgdbmBinding, load_db_file, save_db_file};
use osh_state::{GLOBAL_FRAME_IDX, ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::exec_policy_fs::check_write_path;
use crate::flags::FlagParser;
use crate::util::{is_valid_ident, write_builtin_stderr, write_shell_stderr};

fn absolutize<W: OsWorld>(world: &W, raw: &[u8]) -> SmallBytes {
    if raw.starts_with(b"/") {
        return SmallBytes::from_slice(raw);
    }
    let cwd = world
        .getcwd()
        .map_or_else(|_| b"/".to_vec(), |c| c.as_bytes().to_vec());
    let mut out = cwd;
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(raw);
    SmallBytes::from(out)
}

/// Removes all active `zgdbm` bindings when `zsh/db/gdbm` is unloaded.
pub(crate) fn cleanup_zgdbm_on_unload(state: &mut ShellState) {
    let bindings = std::mem::take(&mut state.session.zgdbm.bindings);
    for b in bindings {
        if let Some(sym) = state.core.interner.lookup(b.param_name.as_bytes())
            && b.scope_depth < state.core.scopes.frames.len()
        {
            clear_frame_slot(state, b.scope_depth, sym);
        }
    }
}

fn clear_frame_slot(state: &mut ShellState, frame_idx: usize, sym: osh_core::Symbol) {
    state.core.scopes.frames[frame_idx].remove_slot(sym);
}

/// `ztie -d db/gdbm -f <file> [-r] [-z] <param>`
pub(crate) fn builtin_ztie<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut db_type: Option<SmallBytes> = None;
    let mut db_file: Option<SmallBytes> = None;
    let mut read_only = false;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'd' => {
                let Some(val) = fp.take_arg() else {
                    write_builtin_stderr(state, world, "ztie", "expected argument after -d");
                    return Ok(ExitStatus::FAILURE);
                };
                db_type = Some(SmallBytes::from_slice(val));
            }
            b'f' => {
                let Some(val) = fp.take_arg() else {
                    write_builtin_stderr(state, world, "ztie", "expected argument after -f");
                    return Ok(ExitStatus::FAILURE);
                };
                db_file = Some(SmallBytes::from_slice(val));
            }
            b'r' => read_only = true,
            b'z' => {}
            _ => return Ok(fp.bad_option(state, world, "ztie", c)),
        }
    }
    let rest = fp.rest();
    if db_type.as_ref().map(SmallBytes::as_bytes) != Some(b"db/gdbm") {
        write_builtin_stderr(state, world, "ztie", "unsupported database type");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(file_arg) = db_file else {
        write_builtin_stderr(state, world, "ztie", "missing -f database path");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(param) = rest.first() else {
        write_builtin_stderr(state, world, "ztie", "missing parameter name");
        return Ok(ExitStatus::FAILURE);
    };
    if !is_valid_ident(param.as_bytes()) {
        write_builtin_stderr(state, world, "ztie", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }

    let abs_path = absolutize(world, file_arg.as_bytes());
    if !read_only && let Err(st) = check_write_path(state, world, "ztie", abs_path.as_bytes()) {
        return Ok(st);
    }
    let Ok(nfb) = NulFreeBytes::new(abs_path.as_bytes().to_vec()) else {
        write_builtin_stderr(state, world, "ztie", "database path contains NUL byte");
        return Ok(ExitStatus::FAILURE);
    };

    let map = if world.stat(&nfb).is_ok() {
        match load_db_file(world, abs_path.as_bytes()) {
            Ok(m) => m,
            Err(msg) => {
                write_builtin_stderr(state, world, "ztie", &msg);
                return Ok(ExitStatus::FAILURE);
            }
        }
    } else if read_only {
        write_builtin_stderr(
            state,
            world,
            "ztie",
            &format!(
                "cannot open {} read-only: no such file",
                String::from_utf8_lossy(abs_path.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    } else {
        let empty = FxHashMap::default();
        if let Err(msg) = save_db_file(world, abs_path.as_bytes(), &empty) {
            write_builtin_stderr(state, world, "ztie", &msg);
            return Ok(ExitStatus::FAILURE);
        }
        empty
    };

    let sym = state.intern(param.as_bytes());
    let cur_depth = state.core.scopes.frames.len().saturating_sub(1);
    let has_local_slot = cur_depth > GLOBAL_FRAME_IDX
        && state.core.scopes.frames[cur_depth]
            .find_slot(sym)
            .is_some_and(|idx| {
                matches!(
                    state.core.scopes.frames[cur_depth].slots[idx],
                    ScopeCell::Slot(_)
                )
            });
    let target_depth = if has_local_slot {
        cur_depth
    } else {
        GLOBAL_FRAME_IDX
    };
    let mut flags = VarFlags::ASSOC | VarFlags::SPECIAL;
    if has_local_slot {
        flags.insert(VarFlags::LOCAL);
    }
    if read_only {
        flags.insert(VarFlags::READONLY);
    }
    state.core.scopes.set_slot_raw(
        target_depth,
        sym,
        Some(Value::AssocArray(Arc::new(map))),
        flags,
    );
    state.session.zgdbm.insert(ZgdbmBinding {
        param_name: param.clone(),
        path: abs_path,
        read_only,
        scope_depth: target_depth,
    });
    Ok(ExitStatus::SUCCESS)
}

/// `zuntie [-u] <param ...>`
pub(crate) fn builtin_zuntie<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut allow_ro = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'u' => allow_ro = true,
            _ => return Ok(fp.bad_option(state, world, "zuntie", c)),
        }
    }
    let rest = fp.rest();
    if rest.is_empty() {
        write_builtin_stderr(state, world, "zuntie", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let cur_depth = state.core.scopes.frames.len().saturating_sub(1);
    let mut status = ExitStatus::SUCCESS;
    for param in rest {
        let Some(binding) = state
            .session
            .zgdbm
            .find_active(param.as_bytes(), cur_depth)
            .cloned()
        else {
            write_builtin_stderr(
                state,
                world,
                "zuntie",
                &format!(
                    "parameter {} not tied",
                    String::from_utf8_lossy(param.as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        };
        if binding.read_only && !allow_ro {
            write_shell_stderr(
                state,
                world,
                &format!(
                    "read-only variable: {}",
                    String::from_utf8_lossy(param.as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
        let _ = state
            .session
            .zgdbm
            .remove_active(param.as_bytes(), cur_depth);
        if let Some(sym) = state.core.interner.lookup(param.as_bytes())
            && binding.scope_depth < state.core.scopes.frames.len()
        {
            clear_frame_slot(state, binding.scope_depth, sym);
        }
    }
    Ok(status)
}

/// `zgdbmpath <param>` — sets `REPLY` to the tied file path.
pub(crate) fn builtin_zgdbmpath<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(param) = args.first() else {
        write_builtin_stderr(state, world, "zgdbmpath", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let cur_depth = state.core.scopes.frames.len().saturating_sub(1);
    let Some(path) = state
        .session
        .zgdbm
        .find_active(param.as_bytes(), cur_depth)
        .map(|b| b.path.clone())
    else {
        return Ok(ExitStatus::FAILURE);
    };
    let sym = state.intern_str("REPLY");
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(sym, Value::Scalar(path), AssignScope::Default, &policy)?;
    Ok(ExitStatus::SUCCESS)
}
