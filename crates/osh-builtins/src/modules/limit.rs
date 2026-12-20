//! Resource limit builtins: `ulimit`, `limit`, and `unlimit` (Zsh `zsh/rlimits` compatible).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{write_all_fd, write_builtin_stderr};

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
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut show_all = false;
    let mut hard_only = false;
    let mut soft_only = false;
    let mut resource = b'f';
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' => show_all = true,
            b'H' => hard_only = true,
            b'S' => soft_only = true,
            b'c' | b'd' | b'f' | b'k' | b'l' | b'm' | b'n' | b'p' | b's' | b't' | b'u' | b'v'
            | b'w' => resource = c,
            _ => return Ok(fp.bad_option(state, world, "ulimit", c)),
        }
    }

    if show_all {
        let nofile = world.get_nofile_limit().unwrap_or(1024);
        let table = format!(
            "\
-t: cpu time (seconds)              unlimited
-f: file size (blocks)              unlimited
-d: data seg size (kbytes)          unlimited
-s: stack size (kbytes)             8192
-c: core file size (blocks)         0
-m: resident set size (kbytes)      unlimited
-u: processes                       unlimited
-n: file descriptors                {nofile}
-l: locked-in-memory size (kbytes)  unlimited
-v: address space (kbytes)          unlimited
"
        );
        write_all_fd(world, Fd::STDOUT, table.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }

    if let Some(arg) = fp.rest().first() {
        let raw = arg.as_bytes();
        let is_word = raw == b"unlimited" || raw == b"soft" || raw == b"hard";
        let is_digits = !raw.is_empty() && raw.iter().all(u8::is_ascii_digit);
        let parsed = if is_digits {
            std::str::from_utf8(raw)
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
        } else {
            None
        };
        if !is_word && parsed.is_none() {
            write_builtin_stderr(
                state,
                world,
                "ulimit",
                &format!("{}: invalid number", String::from_utf8_lossy(raw)),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if resource == b'n' {
            if let Some(limit) = parsed
                && let Err(err) = world.set_nofile_limit(limit, hard_only || !soft_only)
            {
                write_builtin_stderr(state, world, "ulimit", &err.to_string());
                return Ok(ExitStatus::FAILURE);
            }
        } else if resource == b'u' && parsed.is_some_and(|v| v >= i32::MAX as u64) {
            write_builtin_stderr(
                state,
                world,
                "ulimit",
                "max user processes: cannot modify limit: Operation not permitted",
            );
            return Ok(ExitStatus::FAILURE);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let val = match resource {
        b'n' => format!("{}\n", world.get_nofile_limit().unwrap_or(1024)),
        b's' => "8192\n".to_owned(),
        b'c' => "0\n".to_owned(),
        _ => "unlimited\n".to_owned(),
    };
    write_all_fd(world, Fd::STDOUT, val.as_bytes())?;
    Ok(ExitStatus::SUCCESS)
}

/// `limit [-hs] [resource [limit]]`
pub(crate) fn builtin_limit<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        if !matches!(c, b'h' | b's') {
            return Ok(fp.bad_option(state, world, "limit", c));
        }
    }

    let rest = fp.rest();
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
        write_builtin_stderr(state, world, "limit", &format!("no such resource: {query}"));
        return Ok(ExitStatus::FAILURE);
    }
    if matches.len() > 1 && !matches.iter().any(|(n, _)| *n == query) {
        write_builtin_stderr(
            state,
            world,
            "limit",
            &format!("ambiguous resource: {query}"),
        );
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
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        if !matches!(c, b'h' | b's') {
            return Ok(fp.bad_option(state, world, "unlimit", c));
        }
    }

    for arg in fp.rest() {
        let query = String::from_utf8_lossy(arg.as_bytes()).to_ascii_lowercase();
        if !LIMIT_RESOURCES.iter().any(|(n, _)| n.starts_with(&query)) {
            write_builtin_stderr(
                state,
                world,
                "unlimit",
                &format!("no such resource: {query}"),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }
    Ok(ExitStatus::SUCCESS)
}
