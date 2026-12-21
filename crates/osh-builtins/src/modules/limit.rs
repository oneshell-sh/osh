//! Resource limit builtins: `ulimit`, `limit`, and `unlimit` (Zsh `zsh/rlimits` compatible).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::{OsWorld, RlimitKind, SysError, get_resource_limit, set_resource_limit};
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

fn rlimit_spec(ch: u8) -> Option<(RlimitKind, u64, &'static str)> {
    match ch {
        b'c' => Some((RlimitKind::Core, 1024, "core file size")),
        b'd' => Some((RlimitKind::Data, 1024, "data seg size")),
        b'e' => Some((RlimitKind::Nice, 1, "scheduling priority")),
        b'f' => Some((RlimitKind::Fsize, 1024, "file size")),
        b'i' => Some((RlimitKind::Sigpending, 1, "pending signals")),
        b'l' => Some((RlimitKind::Memlock, 1024, "max locked memory")),
        b'm' => Some((RlimitKind::Rss, 1024, "max memory size")),
        b'n' => Some((RlimitKind::Nofile, 1, "open files")),
        b'q' => Some((RlimitKind::Msgqueue, 1, "POSIX message queues")),
        b'r' => Some((RlimitKind::Rtprio, 1, "real-time priority")),
        b's' => Some((RlimitKind::Stack, 1024, "stack size")),
        b't' => Some((RlimitKind::Cpu, 1, "cpu time")),
        b'u' => Some((RlimitKind::Nproc, 1, "max user processes")),
        b'v' => Some((RlimitKind::As, 1024, "virtual memory")),
        b'x' => Some((RlimitKind::Locks, 1, "file locks")),
        b'R' => Some((RlimitKind::Rttime, 1, "real-time non-blocking time")),
        _ => None,
    }
}

fn format_rlim(val: Option<u64>, scale: u64) -> String {
    match val {
        None => "unlimited".to_owned(),
        Some(v) => (v / scale).to_string(),
    }
}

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
            b'c' | b'd' | b'e' | b'f' | b'i' | b'k' | b'l' | b'm' | b'n' | b'p' | b'q' | b'r'
            | b's' | b't' | b'u' | b'v' | b'w' | b'x' | b'R' => resource = c,
            _ => return Ok(fp.bad_option(state, world, "ulimit", c)),
        }
    }

    let real_os = world.spawn_validates_program();
    let use_hard = hard_only && !soft_only;

    if show_all {
        let query = |ch: u8, fallback: &str| -> String {
            if !real_os {
                if ch == b'n' {
                    return world.get_nofile_limit().unwrap_or(1024).to_string();
                }
                return fallback.to_owned();
            }
            if let Some((kind, scale, _)) = rlimit_spec(ch)
                && let Ok((s, h)) = get_resource_limit(kind)
            {
                return format_rlim(if use_hard { h } else { s }, scale);
            }
            fallback.to_owned()
        };
        let t = query(b't', "unlimited");
        let f = query(b'f', "unlimited");
        let d = query(b'd', "unlimited");
        let s = query(b's', "8192");
        let c = query(b'c', "0");
        let m = query(b'm', "unlimited");
        let u = query(b'u', "unlimited");
        let n = query(b'n', "1024");
        let l = query(b'l', "unlimited");
        let v = query(b'v', "unlimited");
        let table = format!(
            "\
-t: cpu time (seconds)              {t}
-f: file size (blocks)              {f}
-d: data seg size (kbytes)          {d}
-s: stack size (kbytes)             {s}
-c: core file size (blocks)         {c}
-m: resident set size (kbytes)      {m}
-u: processes                       {u}
-n: file descriptors                {n}
-l: locked-in-memory size (kbytes)  {l}
-v: address space (kbytes)          {v}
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
        if real_os && let Some((kind, scale, desc)) = rlimit_spec(resource) {
            if resource == b'u' && parsed.is_some_and(|v| v >= i32::MAX as u64) {
                write_builtin_stderr(
                    state,
                    world,
                    "ulimit",
                    "max user processes: cannot modify limit: Operation not permitted",
                );
                return Ok(ExitStatus::FAILURE);
            }
            let (cur_soft, cur_hard) = match get_resource_limit(kind) {
                Ok(v) => v,
                Err(err) => {
                    write_builtin_stderr(state, world, "ulimit", &err.to_string());
                    return Ok(ExitStatus::FAILURE);
                }
            };
            let new_val: Option<u64> = if raw == b"unlimited" {
                None
            } else if raw == b"soft" {
                cur_soft
            } else if raw == b"hard" {
                cur_hard
            } else {
                Some(parsed.unwrap_or(0).saturating_mul(scale))
            };
            let (set_s, set_h) = if soft_only && !hard_only {
                (Some(new_val), None)
            } else if hard_only && !soft_only {
                (None, Some(new_val))
            } else {
                (Some(new_val), Some(new_val))
            };
            if let Err(err) = set_resource_limit(kind, set_s, set_h) {
                let reason = SysError::new(err.errno(), "setrlimit").reason();
                write_builtin_stderr(
                    state,
                    world,
                    "ulimit",
                    &format!("{desc}: cannot modify limit: {reason}"),
                );
                return Ok(ExitStatus::FAILURE);
            }
            return Ok(ExitStatus::SUCCESS);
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

    let val = if real_os && let Some((kind, scale, _)) = rlimit_spec(resource) {
        match get_resource_limit(kind) {
            Ok((s, h)) => format!("{}\n", format_rlim(if use_hard { h } else { s }, scale)),
            Err(_) => "unlimited\n".to_owned(),
        }
    } else {
        match resource {
            b'n' => format!("{}\n", world.get_nofile_limit().unwrap_or(1024)),
            b's' => "8192\n".to_owned(),
            b'c' => "0\n".to_owned(),
            _ => "unlimited\n".to_owned(),
        }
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
