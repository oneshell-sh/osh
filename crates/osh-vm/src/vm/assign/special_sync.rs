//! Disk-backed special parameter synchronization helpers (`zsh/mapfile`, `zsh/db/gdbm`).

use std::sync::Arc;

use osh_core::{SmallBytes, Symbol};
use osh_state::zgdbm::{load_db_file, save_db_file};
use osh_state::{Message, ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

fn check_exec_policy_write<W: OsWorld>(
    state: &mut ShellState,
    world: &W,
    path: &[u8],
) -> Result<(), VmError> {
    let Some(pol) = state.core.exec_policy.clone() else {
        return Ok(());
    };
    let cwd = world
        .getcwd()
        .map(|b| String::from_utf8_lossy(b.as_bytes()).into_owned())
        .unwrap_or_default();
    if let Err(reason) = pol.check_write_path(&cwd, path) {
        state.core.last_policy_denied = Some(reason.clone());
        return Err(VmError::Runtime(format!("policy denied: {reason}")));
    }
    Ok(())
}

/// Writes or appends `data` to `path` for `mapfile[path]=data` / `mapfile[path]+=data`.
pub(super) fn write_mapfile_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    path: &[u8],
    data: &[u8],
    append: bool,
) -> Result<(), VmError> {
    check_exec_policy_write(ctx.state, ctx.world, path)?;
    let nfb = osh_core::NulFreeBytes::new(path.to_vec())
        .map_err(|_| VmError::Runtime("mapfile: path contains NUL byte".to_owned()))?;
    let flags = if append {
        osh_sys::OpenFlags::WRITE_APPEND
    } else {
        osh_sys::OpenFlags::WRITE_TRUNC
    };
    let fd = ctx.world.open_fd(&nfb, flags, 0o666).map_err(|e| {
        VmError::Runtime(format!("mapfile: {}: {e}", String::from_utf8_lossy(path)))
    })?;
    let res = osh_sys::write_all_fd(ctx.world, fd, data);
    let _ = ctx.world.close_fd(fd);
    res.map_err(|e| VmError::Runtime(format!("mapfile: {}: {e}", String::from_utf8_lossy(path))))
}

/// Handles subscript writes (`dbase[k]=v` / `dbase[k]+=v`) on `zsh/db/gdbm`-tied hashes.
/// Returns `Ok(true)` if `var` is tied and the write was handled.
pub(super) fn try_write_zgdbm_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var: Symbol,
    key: SmallBytes,
    rhs: SmallBytes,
    append: bool,
) -> Result<bool, VmError> {
    if ctx.state.session.zgdbm.bindings.is_empty() {
        return Ok(false);
    }
    let Some(name) = ctx.state.core.interner.try_resolve(var) else {
        return Ok(false);
    };
    let cur_depth = ctx.state.core.scopes.frames.len().saturating_sub(1);
    let Some(binding) = ctx
        .state
        .session
        .zgdbm
        .find_active(name, cur_depth)
        .cloned()
    else {
        return Ok(false);
    };
    if binding.read_only {
        let name_s = String::from_utf8_lossy(binding.param_name.as_bytes()).into_owned();
        return Err(VmError::Runtime(
            ctx.state.message(Message::Readonly { name: &name_s }),
        ));
    }
    check_exec_policy_write(ctx.state, ctx.world, binding.path.as_bytes())?;
    let mut map = load_db_file(ctx.world, binding.path.as_bytes()).map_err(VmError::Runtime)?;
    if append {
        let entry = map.entry(key).or_default();
        let mut combined = entry.as_bytes().to_vec();
        combined.extend_from_slice(rhs.as_bytes());
        *entry = SmallBytes::from(combined);
    } else {
        map.insert(key, rhs);
    }
    save_db_file(ctx.world, binding.path.as_bytes(), &map).map_err(VmError::Runtime)?;
    let flags = VarFlags::ASSOC
        | VarFlags::SPECIAL
        | if binding.scope_depth > 0 {
            VarFlags::LOCAL
        } else {
            VarFlags::empty()
        };
    ctx.state.core.scopes.set_slot_raw(
        binding.scope_depth,
        var,
        Some(Value::AssocArray(Arc::new(map))),
        flags,
    );
    Ok(true)
}

/// Persists whole-array assignment (`dbase=( ... )`) or append (`dbase+=( ... )`) to a tied DB.
pub(super) fn sync_zgdbm_after_whole_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    var: Symbol,
    append: bool,
) -> Result<(), VmError> {
    if ctx.state.session.zgdbm.bindings.is_empty() {
        return Ok(());
    }
    let Some(name) = ctx.state.core.interner.try_resolve(var) else {
        return Ok(());
    };
    let cur_depth = ctx.state.core.scopes.frames.len().saturating_sub(1);
    let Some(binding) = ctx
        .state
        .session
        .zgdbm
        .find_active(name, cur_depth)
        .cloned()
    else {
        return Ok(());
    };
    if binding.read_only {
        return Ok(());
    }
    let slot_map = ctx
        .state
        .core
        .scopes
        .frames
        .get(binding.scope_depth)
        .and_then(|f| f.find_slot(var).map(|i| &f.slots[i]))
        .and_then(|cell| match cell {
            osh_state::ScopeCell::Slot(s) => s.value.as_ref(),
            _ => None,
        })
        .and_then(|v| match v {
            Value::AssocArray(m) => Some((**m).clone()),
            _ => None,
        });
    let Some(next_map) = slot_map else {
        return Ok(());
    };
    let final_map = if append {
        let mut disk =
            load_db_file(ctx.world, binding.path.as_bytes()).map_err(VmError::Runtime)?;
        disk.extend(next_map);
        disk
    } else {
        next_map
    };
    save_db_file(ctx.world, binding.path.as_bytes(), &final_map).map_err(VmError::Runtime)?;
    let flags = VarFlags::ASSOC
        | VarFlags::SPECIAL
        | if binding.scope_depth > 0 {
            VarFlags::LOCAL
        } else {
            VarFlags::empty()
        };
    ctx.state.core.scopes.set_slot_raw(
        binding.scope_depth,
        var,
        Some(Value::AssocArray(Arc::new(final_map))),
        flags,
    );
    Ok(())
}
