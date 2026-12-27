//! Shared `ExecPolicy` filesystem/network checks for write-capable shell builtins.

use osh_core::ExitStatus;
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::util::write_builtin_stderr;

/// Checks whether a write-capable filesystem operation on `raw_path` is permitted
/// under the active [`osh_state::ExecPolicy`].
///
/// # Errors
///
/// Records `state.core.last_policy_denied`, writes a builtin error line to stderr,
/// and returns [`ExitStatus::FAILURE`] when denied.
pub(crate) fn check_write_path<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    builtin: &str,
    raw_path: &[u8],
) -> Result<(), ExitStatus> {
    let Some(pol) = state.core.exec_policy.clone() else {
        return Ok(());
    };
    let denial = pol.check_network(raw_path).err().or_else(|| {
        let cwd = world
            .getcwd()
            .map(|b| String::from_utf8_lossy(b.as_bytes()).into_owned())
            .unwrap_or_default();
        pol.check_write_redir_resolved(&cwd, &String::from_utf8_lossy(raw_path))
    });
    if let Some(reason) = denial {
        state.core.last_policy_denied = Some(reason.clone());
        write_builtin_stderr(state, world, builtin, &format!("policy denied: {reason}"));
        return Err(ExitStatus::FAILURE);
    }
    Ok(())
}

/// Checks whether a read-only open on `raw_path` is permitted under network policy.
///
/// # Errors
///
/// Records `state.core.last_policy_denied`, writes a builtin error line to stderr,
/// and returns [`ExitStatus::FAILURE`] when denied.
pub(crate) fn check_network_path<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    builtin: &str,
    raw_path: &[u8],
) -> Result<(), ExitStatus> {
    let Some(pol) = state.core.exec_policy.clone() else {
        return Ok(());
    };
    if let Err(reason) = pol.check_network(raw_path) {
        state.core.last_policy_denied = Some(reason.clone());
        write_builtin_stderr(state, world, builtin, &format!("policy denied: {reason}"));
        return Err(ExitStatus::FAILURE);
    }
    Ok(())
}
