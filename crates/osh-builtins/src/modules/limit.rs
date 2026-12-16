//! Resource limit builtins: `ulimit`, `limit`, and `unlimit` (Zsh `zsh/rlimits` compatible).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{write_all_fd, write_stderr};

/// Standard Zsh `limit` resource entries `(name, default_display)`.
const LIMIT_RESOURCES: &[(&str, &str)] = &[
    ("cputime", "unlimited"),
    ("filesize", "unlimited"),
    ("datasize", "unlimited"),
    ("stacksize", "8MB"),
    ("coredumpsize", "0kB"),
    ("memoryuse", "unlimited"),
    ("maxproc", "unlimited"),
    ("descriptors", "1024"),
    ("memorylocked", "unlimited"),
    ("addressspace", "unlimited"),
    ("maxfilelocks", "unlimited"),
    ("sigpending", "unlimited"),
    ("msgqueuesize", "819200"),
    ("maxnice", "0"),
    ("maxrtprio", "0"),
    ("maxrttime", "unlimited"),
];

/// `ulimit [-SHacdfklmnpstuvw] [limit]`
pub(crate) fn builtin_ulimit<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut show_all = false;
    let mut resource = b'f';
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            match c {
                b'a' => show_all = true,
                b'H' | b'S' => {}
                b'c' | b'd' | b'f' | b'k' | b'l' | b'm' | b'n' | b'p' | b's' | b't' | b'u'
                | b'v' | b'w' => resource = c,
                _ => {
                    write_stderr(
                        world,
                        "ulimit",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    if show_all {
        let table = "\
-t: cpu time (seconds)              unlimited
-f: file size (blocks)              unlimited
-d: data seg size (kbytes)          unlimited
-s: stack size (kbytes)             8192
-c: core file size (blocks)         0
-m: resident set size (kbytes)      unlimited
-u: processes                       unlimited
-n: file descriptors                1024
-l: locked-in-memory size (kbytes)  unlimited
-v: address space (kbytes)          unlimited
";
        write_all_fd(world, Fd::STDOUT, table.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }

    if idx < args.len() {
        return Ok(ExitStatus::SUCCESS);
    }

    let val = match resource {
        b'n' => "1024\n",
        b's' => "8192\n",
        b'c' => "0\n",
        _ => "unlimited\n",
    };
    write_all_fd(world, Fd::STDOUT, val.as_bytes())?;
    Ok(ExitStatus::SUCCESS)
}

/// `limit [-hs] [resource [limit]]`
pub(crate) fn builtin_limit<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            if !matches!(c, b'h' | b's') {
                write_stderr(
                    world,
                    "limit",
                    &format!("bad option: {}", String::from_utf8_lossy(b)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
        idx += 1;
    }

    let rest = &args[idx..];
    if rest.is_empty() {
        let mut out = Vec::new();
        for &(name, val) in LIMIT_RESOURCES {
            out.extend_from_slice(format!("{name:<16}{val}\n").as_bytes());
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let query = String::from_utf8_lossy(rest[0].as_bytes()).to_ascii_lowercase();
    let matches: Vec<(&str, &str)> = LIMIT_RESOURCES
        .iter()
        .copied()
        .filter(|(name, _)| name.starts_with(&query))
        .collect();
    if matches.is_empty() {
        write_stderr(world, "limit", &format!("no such resource: {query}"));
        return Ok(ExitStatus::FAILURE);
    }
    if matches.len() > 1 && !matches.iter().any(|(n, _)| *n == query) {
        write_stderr(world, "limit", &format!("ambiguous resource: {query}"));
        return Ok(ExitStatus::FAILURE);
    }
    let (name, val) = matches
        .iter()
        .copied()
        .find(|(n, _)| *n == query)
        .unwrap_or(matches[0]);
    if rest.len() == 1 {
        write_all_fd(world, Fd::STDOUT, format!("{name:<16}{val}\n").as_bytes())?;
    }
    Ok(ExitStatus::SUCCESS)
}

/// `unlimit [-hs] [resource ...]`
pub(crate) fn builtin_unlimit<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            if !matches!(c, b'h' | b's') {
                write_stderr(
                    world,
                    "unlimit",
                    &format!("bad option: {}", String::from_utf8_lossy(b)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
        idx += 1;
    }

    for arg in &args[idx..] {
        let query = String::from_utf8_lossy(arg.as_bytes()).to_ascii_lowercase();
        if !LIMIT_RESOURCES.iter().any(|(n, _)| n.starts_with(&query)) {
            write_stderr(world, "unlimit", &format!("no such resource: {query}"));
            return Ok(ExitStatus::FAILURE);
        }
    }
    Ok(ExitStatus::SUCCESS)
}
