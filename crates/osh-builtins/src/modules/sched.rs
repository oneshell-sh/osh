//! Zsh `zsh/sched` module builtin (`sched`).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{SchedEvent, ShellState};
use osh_sys::{OsWorld, local_civil_time};
use osh_vm::{EvalHost, VmError};

use crate::util::{write_all_fd, write_builtin_stderr};

const DOW_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MON_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `sched [-o] [+hh:mm[:ss] | +mm | hh:mm[:ss][am|pm]] command [arg ...]`
/// `sched -<n>`
/// `sched`
pub(crate) fn builtin_sched<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.session.modules.load("zsh/sched");
    if args.is_empty() {
        let mut out = Vec::new();
        for (i, ev) in state.session.sched_events.iter().enumerate() {
            let (dow, mon, day, hour, min, sec) = match local_civil_time(ev.timestamp) {
                Some(ct) => (
                    DOW_NAMES[(ct.wday as usize) % 7],
                    MON_NAMES[(ct.month.saturating_sub(1) as usize) % 12],
                    ct.day,
                    ct.hour,
                    ct.min,
                    ct.sec,
                ),
                None => ("Thu", "Jan", 1, 0, 0, 0),
            };
            let prefix = format!(
                "{:>3} {dow} {mon} {:>2} {:02}:{:02}:{:02} ",
                i + 1,
                day,
                hour,
                min,
                sec
            );
            out.extend_from_slice(prefix.as_bytes());
            out.extend_from_slice(ev.command.as_bytes());
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if args.len() == 1
        && let Some(digits) = args[0].as_bytes().strip_prefix(b"-")
        && !digits.is_empty()
        && digits.iter().all(u8::is_ascii_digit)
    {
        let idx = std::str::from_utf8(digits)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        if idx == 0 || idx > state.session.sched_events.len() {
            write_builtin_stderr(state, world, "sched", "not that many entries");
            return Ok(ExitStatus::FAILURE);
        }
        state.session.sched_events.remove(idx - 1);
        return Ok(ExitStatus::SUCCESS);
    }

    let mut rest = args;
    let mut flags = SmallBytes::empty();
    if let Some(first) = rest.first() {
        match first.as_bytes() {
            b"-o" => {
                flags = SmallBytes::from("-o");
                rest = &rest[1..];
            }
            b"--" => rest = &rest[1..],
            _ => {}
        }
    }
    let Some((time_spec, cmd_words)) = rest.split_first() else {
        write_builtin_stderr(state, world, "sched", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    if cmd_words.is_empty() {
        write_builtin_stderr(state, world, "sched", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }

    let now = world.realtime_now().0;
    let Some(timestamp) = parse_sched_time(time_spec.as_bytes(), now) else {
        write_builtin_stderr(state, world, "sched", "bad time specifier");
        return Ok(ExitStatus::FAILURE);
    };

    let mut cmd = Vec::new();
    for (i, word) in cmd_words.iter().enumerate() {
        if i > 0 {
            cmd.push(b' ');
        }
        cmd.extend_from_slice(word.as_bytes());
    }
    let event = SchedEvent {
        timestamp,
        flags,
        command: SmallBytes::from(cmd),
    };
    let pos = state
        .session
        .sched_events
        .partition_point(|e| e.timestamp <= timestamp);
    state.session.sched_events.insert(pos, event);
    Ok(ExitStatus::SUCCESS)
}

fn parse_uint(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<i64>().ok()
}

fn parse_sched_time(spec: &[u8], now: i64) -> Option<i64> {
    if let Some(rel) = spec.strip_prefix(b"+") {
        let parts: Vec<&[u8]> = rel.split(|&b| b == b':').collect();
        let delta = match parts.as_slice() {
            [mm] => parse_uint(mm)?.checked_mul(60)?,
            [hh, mm] => {
                let h = parse_uint(hh)?;
                let m = parse_uint(mm)?;
                if m >= 60 {
                    return None;
                }
                h.checked_mul(3600)?.checked_add(m.checked_mul(60)?)?
            }
            [hh, mm, ss] => {
                let h = parse_uint(hh)?;
                let m = parse_uint(mm)?;
                let s = parse_uint(ss)?;
                if m >= 60 || s >= 60 {
                    return None;
                }
                h.checked_mul(3600)?
                    .checked_add(m.checked_mul(60)?)?
                    .checked_add(s)?
            }
            _ => return None,
        };
        return now.checked_add(delta);
    }

    let (body, ampm) = if spec.len() >= 2 && spec[spec.len() - 2..].eq_ignore_ascii_case(b"am") {
        (&spec[..spec.len() - 2], Some(false))
    } else if spec.len() >= 2 && spec[spec.len() - 2..].eq_ignore_ascii_case(b"pm") {
        (&spec[..spec.len() - 2], Some(true))
    } else {
        (spec, None)
    };
    let parts: Vec<&[u8]> = body.split(|&b| b == b':').collect();
    let (mut h, m, s) = match parts.as_slice() {
        [hh, mm] => (parse_uint(hh)?, parse_uint(mm)?, 0),
        [hh, mm, ss] => (parse_uint(hh)?, parse_uint(mm)?, parse_uint(ss)?),
        _ => return None,
    };
    if m >= 60 || s >= 60 {
        return None;
    }
    match ampm {
        Some(false) => {
            if !(1..=12).contains(&h) {
                return None;
            }
            if h == 12 {
                h = 0;
            }
        }
        Some(true) => {
            if !(1..=12).contains(&h) {
                return None;
            }
            if h < 12 {
                h += 12;
            }
        }
        None => {
            if h >= 24 {
                return None;
            }
        }
    }
    let ct = local_civil_time(now)?;
    let cur_secs = i64::from(ct.hour) * 3600 + i64::from(ct.min) * 60 + i64::from(ct.sec);
    let target_secs = h * 3600 + m * 60 + s;
    let mut target = now - cur_secs + target_secs;
    if target <= now {
        target += 86_400;
    }
    Some(target)
}
