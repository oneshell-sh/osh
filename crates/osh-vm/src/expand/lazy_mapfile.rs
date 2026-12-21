//! Lazy `zsh/mapfile` I/O and real `zsh/parameter` `dis_*` table helpers.

use osh_core::{NulFreeBytes, SmallBytes};
use osh_state::ShellState;
use osh_sys::{OpenFlags, OsWorld};

use crate::error::VmError;
use crate::expand::lazy_tables::sorted_assoc;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

const MAPFILE_READ_BUF: usize = 8192;

/// Reads all bytes of `path` via `world` for `${mapfile[path]}`.
///
/// Returns [`ParamVal::Unset`] when `path` is empty, contains NUL, cannot be opened, or fails to
/// read.
pub(super) fn read_mapfile_entry<W: OsWorld>(world: &mut W, path: &[u8]) -> ParamVal {
    if path.is_empty() {
        return ParamVal::Unset;
    }
    let Ok(nfb) = NulFreeBytes::new(path.to_vec()) else {
        return ParamVal::Unset;
    };
    let Ok(fd) = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) else {
        return ParamVal::Unset;
    };
    let mut out = Vec::new();
    let mut buf = [0u8; MAPFILE_READ_BUF];
    let ok = loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break true,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.is_interrupted() => {}
            Err(_) => break false,
        }
    };
    let _ = world.close_fd(fd);
    if ok {
        ParamVal::Scalar(SmallBytes::from(out))
    } else {
        ParamVal::Unset
    }
}

/// Returns `true` when `path` exists according to `world.stat` (`${+mapfile[path]}`).
pub(in crate::expand) fn mapfile_entry_exists<W: OsWorld>(world: &W, path: &[u8]) -> bool {
    if path.is_empty() {
        return false;
    }
    NulFreeBytes::new(path.to_vec()).is_ok_and(|nfb| world.stat(&nfb).is_ok())
}

/// Builds the full sorted `$dis_functions` association mapping disabled function names to bodies.
pub(super) fn build_dis_functions_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> Result<ParamVal, VmError> {
    let mut pairs: Vec<(SmallBytes, SmallBytes)> =
        Vec::with_capacity(ctx.state.core.disabled_functions.len());
    for (&k, entry) in &ctx.state.core.disabled_functions {
        let Some(kname) = ctx.state.core.interner.try_resolve(k) else {
            continue;
        };
        let hir = entry
            .try_hir()
            .map_err(|e| VmError::Runtime(format!("corrupt lazy function bytecode: {e}")))?;
        let body = SmallBytes::from(osh_hir::zsh_text::format_zsh_func_body(
            hir,
            entry.root,
            &ctx.state.core.interner,
            b"\t",
        ));
        pairs.push((SmallBytes::from_slice(kname), body));
    }
    Ok(sorted_assoc(pairs))
}

/// Looks up one disabled function body (`${dis_functions[name]}`).
pub(super) fn lookup_dis_function_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    k: &[u8],
) -> Result<ParamVal, VmError> {
    let Some(sym) = ctx.state.core.interner.lookup(k) else {
        return Ok(ParamVal::Unset);
    };
    let Some(entry) = ctx.state.core.disabled_functions.get(&sym) else {
        return Ok(ParamVal::Unset);
    };
    let hir = entry
        .try_hir()
        .map_err(|e| VmError::Runtime(format!("corrupt lazy function bytecode: {e}")))?;
    Ok(ParamVal::Scalar(SmallBytes::from(
        osh_hir::zsh_text::format_zsh_func_body(hir, entry.root, &ctx.state.core.interner, b"\t"),
    )))
}

/// Looks up one disabled alias entry (`${dis_aliases[k]}`, `${dis_galiases[k]}`, `${dis_saliases[k]}`).
pub(super) fn lookup_dis_alias_entry(state: &ShellState, table: &[u8], k: &[u8]) -> ParamVal {
    state
        .core
        .interner
        .lookup(k)
        .and_then(|sym| match table {
            b"dis_aliases" => state.core.disabled_aliases.get(&sym),
            b"dis_galiases" => state.core.disabled_galiases.get(&sym),
            _ => state.core.disabled_saliases.get(&sym),
        })
        .map_or(ParamVal::Unset, |v| ParamVal::Scalar(v.clone()))
}

/// Ensures `zsh/termcap` or `zsh/terminfo` is marked loaded when accessed while enabled.
pub(in crate::expand) fn ensure_term_module_loaded(state: &mut ShellState, name: &[u8]) {
    let mod_name = match name {
        b"termcap" => "zsh/termcap",
        b"terminfo" => "zsh/terminfo",
        _ => return,
    };
    if !state.session.modules.is_loaded(mod_name.as_bytes()) {
        state.session.modules.load(mod_name);
    }
}

/// Builds the sorted `$termcap` or `$terminfo` association respecting current `$TERM`.
pub(super) fn build_term_assoc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    is_terminfo: bool,
) -> ParamVal {
    let name = if is_terminfo {
        b"terminfo".as_slice()
    } else {
        b"termcap".as_slice()
    };
    ensure_term_module_loaded(ctx.state, name);
    let map = if is_terminfo {
        osh_state::terminfo_db::build_terminfo_assoc(ctx.state, ctx.world)
    } else {
        osh_state::terminfo_db::build_termcap_assoc(ctx.state, ctx.world)
    };
    sorted_assoc(map)
}

/// Looks up one capability in `$termcap` or `$terminfo` respecting current `$TERM`.
pub(super) fn lookup_term_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    is_terminfo: bool,
    key: &[u8],
) -> ParamVal {
    let name = if is_terminfo {
        b"terminfo".as_slice()
    } else {
        b"termcap".as_slice()
    };
    ensure_term_module_loaded(ctx.state, name);
    let val = if is_terminfo {
        osh_state::terminfo_db::lookup_terminfo_cap(ctx.state, ctx.world, key)
    } else {
        osh_state::terminfo_db::lookup_termcap_cap(ctx.state, ctx.world, key)
    };
    val.map_or(ParamVal::Unset, ParamVal::Scalar)
}

/// Builds the sorted `$usergroups` association mapping group names to numeric IDs.
pub(super) fn build_usergroups_assoc<W: OsWorld>(world: &W) -> ParamVal {
    sorted_assoc(world.groups().into_iter().filter_map(|gid| {
        let name = world.group_name(gid)?;
        Some((name, SmallBytes::from(gid.to_string())))
    }))
}

/// Builds the `$zsh_scheduled_events` array formatted as `timestamp:flags:command`.
pub(super) fn build_sched_events_array(state: &ShellState) -> ParamVal {
    ParamVal::Array(
        state
            .session
            .sched_events
            .iter()
            .map(|ev| {
                let mut s = format!(
                    "{}:{}:",
                    ev.timestamp,
                    String::from_utf8_lossy(ev.flags.as_bytes())
                );
                s.push_str(&String::from_utf8_lossy(ev.command.as_bytes()));
                SmallBytes::from(s)
            })
            .collect(),
    )
}
