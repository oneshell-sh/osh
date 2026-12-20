//! Bash-specific dynamic variable assignment semantics (`BASH_ARGV0`, `noassign`, `BASH_XTRACEFD`).

use osh_core::{DialectId, Fd};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;

/// Returns `true` when `name` is a Bash read-only-ignored (`noassign`) dynamic array variable.
pub(super) fn is_bash_noassign_var(name: &[u8]) -> bool {
    matches!(
        name,
        b"FUNCNAME" | b"GROUPS" | b"BASH_SOURCE" | b"BASH_LINENO" | b"BASH_ARGC" | b"BASH_ARGV"
    )
}

/// Emits Bash's diagnostic when `BASH_XTRACEFD` is assigned a non-numeric or closed FD.
///
/// Matches GNU Bash 5.3: the assignment still succeeds with exit status 0 and stores the value.
pub(super) fn validate_bash_xtracefd_assign<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    name: &[u8],
    val: &Value,
) {
    if state.policy.dialect != DialectId::Bash || name != b"BASH_XTRACEFD" {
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

/// Seeds Bash's `$RANDOM` generator when `RANDOM=value` is assigned.
pub(super) fn seed_bash_random(state: &mut ShellState, raw: &[u8]) {
    let trimmed = raw.trim_ascii();
    if let Some(n) = crate::arith::signed_int_constant(trimmed) {
        state.scopes.bash_rng.seed(n as u32);
    } else if let Ok(s) = std::str::from_utf8(trimmed)
        && let Ok(n) = s.parse::<i64>()
    {
        state.scopes.bash_rng.seed(n as u32);
    }
}
