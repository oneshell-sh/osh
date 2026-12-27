//! Descriptor isolation and per-turn environment/CWD helpers for [`super::runtime::AgentRuntime`].

use osh_core::{Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{Value, VarFlags, VarSlot};
use osh_sys::{FdIo, FsOps, UnixWorld};

use super::capture::{open_anon_capture_fd, open_devnull_high};
use super::dup_saved_fd;
use super::runtime::EnvOverride;
use crate::session::ShellSession;

/// High `FD_CLOEXEC` descriptors isolating protocol I/O from shell commands and child processes.
pub(super) struct PersistentFds {
    pub(super) proto_in: Fd,
    pub(super) proto_out: Fd,
    proto_err: Fd,
    pub(super) cap_out: Fd,
    pub(super) cap_err: Fd,
    pub(super) devnull: Fd,
}

impl PersistentFds {
    pub(super) fn open(world: &mut UnixWorld) -> Result<Self, String> {
        let proto_in = dup_saved_fd(world, Fd::STDIN)?;
        let proto_out = dup_saved_fd(world, Fd::STDOUT).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
        })?;
        let proto_err = dup_saved_fd(world, Fd::STDERR).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
        })?;
        let cap_out = open_anon_capture_fd(world).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
            let _ = world.close_fd(proto_err);
        })?;
        let cap_err = open_anon_capture_fd(world).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
            let _ = world.close_fd(proto_err);
            let _ = world.close_fd(cap_out);
        })?;
        let devnull = open_devnull_high(world).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
            let _ = world.close_fd(proto_err);
            let _ = world.close_fd(cap_out);
            let _ = world.close_fd(cap_err);
        })?;
        Ok(Self {
            proto_in,
            proto_out,
            proto_err,
            cap_out,
            cap_err,
            devnull,
        })
    }

    pub(super) fn bind_stdio(&self, world: &mut UnixWorld) {
        let _ = world.dup2(self.devnull, Fd::STDIN);
        let _ = world.dup2(self.cap_out, Fd::STDOUT);
        let _ = world.dup2(self.cap_err, Fd::STDERR);
    }

    pub(super) fn close(self, world: &mut UnixWorld) {
        for fd in [
            self.cap_out,
            self.cap_err,
            self.devnull,
            self.proto_in,
            self.proto_out,
            self.proto_err,
        ] {
            let _ = world.close_fd(fd);
        }
    }
}

pub(super) fn sorted_function_names(session: &ShellSession<UnixWorld>) -> Vec<String> {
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

pub(super) fn sorted_alias_names(session: &ShellSession<UnixWorld>) -> Vec<String> {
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

pub(super) fn apply_temp_env(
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

pub(super) fn restore_temp_env(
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

pub(super) fn set_shell_pwd(session: &mut ShellSession<UnixWorld>, dir: &str) {
    let sym = session.state.intern(b"PWD");
    let opts = session.state.core.options;
    let _ = session.state.core.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(dir)),
        AssignScope::Export,
        &opts,
    );
}

pub(super) fn restore_saved_cwd(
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
