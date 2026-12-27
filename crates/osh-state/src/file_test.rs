//! File, terminal, and nameref primaries shared by `[[ ... ]]` and the `test` / `[` builtins.

use osh_core::{DialectId, Fd, NulFreeBytes};
use osh_hir::TestBinaryOp;
use osh_sys::{FileMeta, OsWorld};

use crate::fd_ops::check_user_fd;
use crate::shell_state::ShellState;

fn stat_path<W: OsWorld>(world: &W, raw: &[u8], follow: bool) -> Option<FileMeta> {
    let path = NulFreeBytes::new(raw).ok()?;
    if follow {
        world.stat(&path).ok()
    } else {
        world.lstat(&path).ok()
    }
}

/// Evaluates the unary primary `-op arg`, or returns `None` when `op` does not test a file or
/// terminal.
pub fn eval_file_unary<W: OsWorld>(
    op: u8,
    arg: &[u8],
    state: &ShellState,
    world: &W,
) -> Option<bool> {
    let stat = || stat_path(world, arg, true);
    let has_mode = |bits: u32| stat().is_some_and(|m| (m.mode & bits) != 0);
    let has_type = |kind: u32| stat().is_some_and(|m| (m.mode & 0o170_000) == kind);
    Some(match op {
        b'e' | b'a' => stat().is_some(),
        b'f' => stat().is_some_and(|m| m.is_file),
        b'd' => stat().is_some_and(|m| m.is_dir),
        b'L' | b'h' => stat_path(world, arg, false).is_some_and(|m| m.is_symlink),
        b's' => stat().is_some_and(|m| m.size > 0),
        b'r' => has_mode(0o444),
        b'w' => has_mode(0o222),
        b'x' => has_mode(0o111),
        b'u' => has_mode(0o4000),
        b'g' => has_mode(0o2000),
        b'k' => has_mode(0o1000),
        b'b' => has_type(0o060_000),
        b'c' => has_type(0o020_000),
        b'p' => has_type(0o010_000),
        b'S' => has_type(0o140_000),
        b'O' => stat().is_some_and(|m| m.uid == world.euid()),
        b'G' => stat().is_some_and(|m| m.gid == world.egid()),
        b'N' => stat().is_some_and(|m| {
            if state.core.options.dialect == DialectId::Zsh {
                (m.mtime_sec, m.mtime_nsec) >= (m.atime_sec, m.atime_nsec)
            } else {
                (m.mtime_sec, m.mtime_nsec) > (m.atime_sec, m.atime_nsec)
            }
        }),
        b't' => std::str::from_utf8(arg)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .and_then(|fd| Fd::new(fd).ok())
            .is_some_and(|fd| check_user_fd(state, fd) && world.isatty(fd)),
        _ => return None,
    })
}

/// Evaluates `lhs -nt rhs`, `-ot`, or `-ef`, or returns `None` for other operators.
pub fn eval_file_binary<W: OsWorld>(
    op: TestBinaryOp,
    lhs: &[u8],
    rhs: &[u8],
    dialect: DialectId,
    world: &W,
) -> Option<bool> {
    let newer = |a: &[u8], b: &[u8]| match (stat_path(world, a, true), stat_path(world, b, true)) {
        (Some(a), Some(b)) => (a.mtime_sec, a.mtime_nsec) > (b.mtime_sec, b.mtime_nsec),
        (Some(_), None) => dialect.caps().posix_bash_compat,
        _ => false,
    };
    Some(match op {
        TestBinaryOp::Newer => newer(lhs, rhs),
        TestBinaryOp::Older => newer(rhs, lhs),
        TestBinaryOp::SameFile => {
            matches!(
                (stat_path(world, lhs, true), stat_path(world, rhs, true)),
                (Some(a), Some(b)) if a.dev == b.dev && a.ino == b.ino
            )
        }
        _ => return None,
    })
}

/// `-R name`: whether `name` is a Bash nameref.
#[must_use]
pub fn is_nameref(state: &ShellState, raw: &[u8]) -> bool {
    if raw.is_empty() {
        return false;
    }
    let Some(sym) = state.core.interner.lookup(raw) else {
        return false;
    };
    state.core.scopes.lookup_nameref_direct(sym).is_some()
}
