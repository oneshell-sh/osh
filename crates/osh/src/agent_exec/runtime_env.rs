//! Per-turn environment/CWD helpers and sorted symbol listing for `osh mcp` workers.

use osh_core::{NulFreeBytes, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{Value, VarFlags, VarSlot};
use osh_sys::{FsOps, UnixWorld};

use super::runtime::EnvOverride;
use crate::session::ShellSession;

pub(crate) fn sorted_function_names(session: &ShellSession<UnixWorld>) -> Vec<String> {
    let mut names: Vec<String> = session
        .state
        .core
        .functions
        .iter()
        .filter_map(|(&sym, _)| {
            session
                .state
                .core
                .interner
                .try_resolve(sym)
                .map(|b| String::from_utf8_lossy(b).into_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

pub(crate) fn sorted_alias_names(session: &ShellSession<UnixWorld>) -> Vec<String> {
    let aliases = &session.state.core.aliases;
    let mut names: Vec<String> = aliases
        .normal
        .keys()
        .chain(aliases.global.keys())
        .chain(aliases.suffix.keys())
        .filter_map(|&sym| {
            session
                .state
                .core
                .interner
                .try_resolve(sym)
                .map(|b| String::from_utf8_lossy(b).into_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

pub(crate) fn apply_temp_env(
    session: &mut ShellSession<UnixWorld>,
    overrides: &[EnvOverride<'_>],
) -> Result<Vec<(Symbol, Option<VarSlot>)>, String> {
    let mut saved = Vec::with_capacity(overrides.len());
    let opts = session.state.core.options;
    for (k, v) in overrides {
        if k.is_empty() || k.contains('=') {
            restore_temp_env(session, saved);
            return Err(format!("invalid env key '{k}'"));
        }
        let sym = session.state.intern(k.as_bytes());
        let prev = session.state.core.scopes.get(sym).cloned();
        saved.push((sym, prev));
        let _ = session.state.core.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(v.as_ref())),
            AssignScope::Export,
            &opts,
        );
    }
    Ok(saved)
}

pub(crate) fn restore_temp_env(
    session: &mut ShellSession<UnixWorld>,
    saved: Vec<(Symbol, Option<VarSlot>)>,
) {
    let opts = session.state.core.options;
    for (sym, prev) in saved.into_iter().rev() {
        let _ = session.state.core.scopes.unset_var(sym);
        if let Some(slot) = prev
            && let Some(val) = slot.value
        {
            let scope = if slot.flags.contains(VarFlags::EXPORT) {
                AssignScope::Export
            } else {
                AssignScope::Global
            };
            let _ = session.state.core.scopes.set_var(sym, val, scope, &opts);
        }
    }
}

pub(crate) fn set_shell_pwd(session: &mut ShellSession<UnixWorld>, dir: &str) {
    let sym = session.state.intern(b"PWD");
    let opts = session.state.core.options;
    let _ = session.state.core.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(dir)),
        AssignScope::Export,
        &opts,
    );
}

pub(crate) fn restore_saved_cwd(
    session: &mut ShellSession<UnixWorld>,
    prev: &str,
    cwd_cache: &mut (u64, String),
) {
    if let Ok(nfb) = NulFreeBytes::new(prev.as_bytes())
        && session.world.chdir(&nfb).is_ok()
    {
        set_shell_pwd(session, prev);
        cwd_cache.0 = session.world.cwd_epoch();
        cwd_cache.1 = prev.to_owned();
    }
}
