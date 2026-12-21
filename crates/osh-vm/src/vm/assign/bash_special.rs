//! Bash-specific dynamic variable assignment semantics (`BASH_ARGV0`, `noassign`, `BASH_XTRACEFD`, `BASH_COMPAT`).

use osh_core::{DialectId, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Returns `true` when `name` is a Bash read-only-ignored (`noassign`) dynamic array variable.
pub(super) fn is_bash_noassign_var(name: &[u8]) -> bool {
    matches!(
        name,
        b"FUNCNAME" | b"GROUPS" | b"BASH_SOURCE" | b"BASH_LINENO" | b"BASH_ARGC" | b"BASH_ARGV"
    )
}

/// Emits Bash's diagnostic when `BASH_XTRACEFD` is assigned a non-numeric or closed FD,
/// or when `BASH_COMPAT` is assigned an out-of-range value.
///
/// Matches GNU Bash 5.3: the assignment still succeeds with exit status 0 and stores the value.
pub(super) fn validate_bash_xtracefd_assign<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    name: &[u8],
    val: &Value,
) {
    if state.core.options.dialect != DialectId::Bash {
        return;
    }
    if name == b"BASH_COMPAT" {
        if let Some(sym) = state.core.interner.lookup(b"BASH_COMPAT")
            && state
                .core
                .scopes
                .get(sym)
                .is_some_and(|s| s.flags.contains(VarFlags::READONLY))
        {
            return;
        }
        let scalar = val.to_scalar_bytes(b' ');
        if let Err(err) = ShellState::parse_bash_compat(scalar.as_bytes()) {
            let msg = format!("BASH_COMPAT: {err}");
            crate::vm::diag::write_diag_stderr(state, world, None, msg.as_bytes());
        }
        return;
    }
    if name != b"BASH_XTRACEFD" {
        return;
    }
    let scalar = val.to_scalar_bytes(b' ');
    if scalar.is_empty() {
        return;
    }
    let raw = scalar.as_bytes();
    let valid = std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .and_then(|n| Fd::new(n).ok())
        .is_some_and(|fd| world.get_cloexec(fd).is_ok());
    if !valid {
        let msg = format!(
            "BASH_XTRACEFD: {}: invalid value for trace file descriptor",
            String::from_utf8_lossy(raw)
        );
        crate::vm::diag::write_diag_stderr(state, world, None, msg.as_bytes());
    }
}

/// Synchronizes Bash side effects after assigning `IGNOREEOF`, `GLOBIGNORE`, or `BASH_COMPAT`.
pub(super) fn sync_bash_ignoreeof(state: &mut ShellState, sym: Symbol, env_prefix: bool) {
    if !env_prefix && state.core.options.dialect == DialectId::Bash {
        match state.core.interner.try_resolve(sym) {
            Some(b"IGNOREEOF") => {
                let _ = state.set_bash_option("ignoreeof", true);
            }
            Some(b"GLOBIGNORE") => {
                let non_empty = state
                    .core
                    .scopes
                    .get(sym)
                    .and_then(|s| s.value.as_ref())
                    .is_some_and(|v| !v.to_scalar_bytes(b' ').is_empty());
                if non_empty {
                    let _ = state.set_bash_shopt("dotglob", true);
                }
            }
            Some(b"BASH_COMPAT") => {
                if let Some(val) = state.core.scopes.get(sym).and_then(|s| s.value.as_ref()) {
                    let scalar = val.to_scalar_bytes(b' ');
                    let _ = state.set_bash_compat_from_str(scalar.as_bytes());
                }
            }
            _ => {}
        }
    }
}

fn resolve_path_for_bash_cmds<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd: &[u8],
) -> Option<NulFreeBytes> {
    if cmd.is_empty() || cmd.contains(&0) {
        return None;
    }
    let path_val = state
        .core
        .interner
        .lookup(b"PATH")
        .and_then(|s| state.core.scopes.get(s))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b':'))
        .unwrap_or_else(|| SmallBytes::from("/usr/local/bin:/usr/bin:/bin"));
    for dir in path_val.as_bytes().split(|&b| b == b':') {
        let mut cand = Vec::with_capacity(dir.len() + 1 + cmd.len());
        if dir.is_empty() {
            cand.push(b'.');
        } else {
            cand.extend_from_slice(dir);
        }
        if !cand.ends_with(b"/") {
            cand.push(b'/');
        }
        cand.extend_from_slice(cmd);
        let Ok(nfb) = NulFreeBytes::new(cand) else {
            continue;
        };
        let is_exec = world
            .stat(&nfb)
            .is_ok_and(|m| m.is_file && ((m.mode & 0o111) != 0 || osh_sys::eaccess_exec(&nfb)));
        if is_exec {
            return Some(nfb);
        }
    }
    None
}

/// Applies `BASH_CMDS[key]=val` (or `+=`), enforcing `set -r` restricted shell rules.
pub(super) fn assign_bash_cmds_entry<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    key: &[u8],
    rhs: &[u8],
    append: bool,
) {
    let ksym = ctx.state.intern(key);
    let next_val = if append {
        let mut buf = ctx
            .state
            .core
            .path_table
            .get(&ksym)
            .map(|p| p.path.as_bytes().to_vec())
            .unwrap_or_default();
        buf.extend_from_slice(rhs);
        SmallBytes::from(buf)
    } else {
        SmallBytes::from_slice(rhs)
    };
    if ctx.state.core.options.get(osh_core::OptId::Restricted) {
        let bytes = next_val.as_bytes();
        if bytes.contains(&b'/') {
            let msg = format!("{}: restricted", String::from_utf8_lossy(bytes));
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            return;
        }
        if let Some(resolved) = resolve_path_for_bash_cmds(ctx.state, ctx.world, bytes) {
            ctx.state
                .core
                .path_table
                .insert(ksym, osh_state::PathEntry::new(resolved));
        } else {
            let msg = format!("{}: not found", String::from_utf8_lossy(bytes));
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        }
        return;
    }
    if let Ok(nfb) = NulFreeBytes::new(next_val.as_bytes().to_vec()) {
        ctx.state
            .core
            .path_table
            .insert(ksym, osh_state::PathEntry::new(nfb));
    }
}

/// Seeds Bash's `$RANDOM` generator when `RANDOM=value` is assigned.
pub(super) fn seed_bash_random(state: &mut ShellState, raw: &[u8]) {
    let trimmed = raw.trim_ascii();
    if let Some(n) = crate::arith::signed_int_constant(trimmed) {
        state.core.rng.bash.seed(n as u32);
    } else if let Ok(s) = std::str::from_utf8(trimmed)
        && let Ok(n) = s.parse::<i64>()
    {
        state.core.rng.bash.seed(n as u32);
    }
}
