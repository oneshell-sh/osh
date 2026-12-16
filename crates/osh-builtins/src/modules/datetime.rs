//! `zsh/datetime` (`strftime`) builtin and pure-Rust UTC civil calendar conversion.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, write_all_fd, write_stderr};

const MAX_STRFTIME_WIDTH: usize = 256;

const WEEKDAY_SHORT: &[&str] = &["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAY_LONG: &[&str] = &[
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTH_SHORT: &[&str] = &[
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_LONG: &[&str] = &[
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `strftime [-q] [-n] [-r] [-s var] format [epochtime [nanoseconds]]`
pub(crate) fn builtin_strftime<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut reverse = false;
    let mut quiet = false;
    let mut no_newline = false;
    let mut target_var: Option<SmallBytes> = None;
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
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'r' => reverse = true,
                b'q' => quiet = true,
                b'n' => no_newline = true,
                b's' => {
                    let var = if ci + 1 < b.len() {
                        Some(SmallBytes::from_slice(&b[ci + 1..]))
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        Some(next.clone())
                    } else {
                        None
                    };
                    let Some(var) = var else {
                        if !quiet {
                            write_stderr(world, "strftime", "option requires an argument: -s");
                        }
                        return Ok(ExitStatus::FAILURE);
                    };
                    target_var = Some(var);
                    break;
                }
                _ => {
                    if !quiet {
                        write_stderr(
                            world,
                            "strftime",
                            &format!("bad option: {}", String::from_utf8_lossy(b)),
                        );
                    }
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let rest = &args[idx..];
    let Some(fmt) = rest.first() else {
        if !quiet {
            write_stderr(world, "strftime", "not enough arguments");
        }
        return Ok(ExitStatus::FAILURE);
    };

    let result_bytes: Vec<u8> = if reverse {
        let Some(timestr) = rest.get(1) else {
            if !quiet {
                write_stderr(world, "strftime", "missing timestring for -r");
            }
            return Ok(ExitStatus::FAILURE);
        };
        let Some(epoch) = parse_epoch_utc(fmt.as_bytes(), timestr.as_bytes()) else {
            if !quiet {
                write_stderr(world, "strftime", "failed to parse time string");
            }
            return Ok(ExitStatus::FAILURE);
        };
        epoch.to_string().into_bytes()
    } else {
        let (epoch, nsecs) = match rest.get(1) {
            Some(arg) => {
                let s = String::from_utf8_lossy(arg.as_bytes());
                let trimmed = s.trim();
                let int_part = trimmed.split('.').next().unwrap_or("");
                let Ok(ep) = int_part.parse::<i64>() else {
                    if !quiet {
                        write_stderr(world, "strftime", &format!("invalid epoch time: {s}"));
                    }
                    return Ok(ExitStatus::FAILURE);
                };
                let ns = match rest.get(2) {
                    Some(ns_arg) => match parse_nanoseconds(ns_arg.as_bytes()) {
                        Some(v) => v,
                        None => {
                            if !quiet {
                                write_stderr(
                                    world,
                                    "strftime",
                                    &format!(
                                        "invalid nanoseconds: {}",
                                        String::from_utf8_lossy(ns_arg.as_bytes())
                                    ),
                                );
                            }
                            return Ok(ExitStatus::FAILURE);
                        }
                    },
                    None => 0,
                };
                (ep, ns)
            }
            None => world.realtime_now(),
        };
        match format_epoch_utc_bytes(fmt.as_bytes(), epoch, nsecs) {
            Ok(bytes) => bytes,
            Err(msg) => {
                if !quiet {
                    write_stderr(world, "strftime", msg);
                }
                return Ok(ExitStatus::FAILURE);
            }
        }
    };

    if let Some(ref var_name) = target_var {
        if !is_valid_ident(var_name.as_bytes()) {
            if !quiet {
                write_stderr(world, "strftime", "invalid parameter name");
            }
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(var_name.as_bytes());
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(result_bytes)),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        let mut line = result_bytes;
        if !no_newline {
            line.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &line)?;
    }
    Ok(ExitStatus::SUCCESS)
}

fn parse_nanoseconds(raw: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(raw).ok()?.trim();
    if s.is_empty() || s.starts_with('-') || s.starts_with('+') {
        return None;
    }
    let val = s.parse::<u64>().ok()?;
    if val >= 1_000_000_000 {
        return None;
    }
    u32::try_from(val).ok()
}

#[derive(Copy, Clone, Debug)]
struct CivilDateTime {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    wday: u32,
    yday: u32,
}

fn epoch_to_utc(epoch: i64) -> CivilDateTime {
    let days = epoch.div_euclid(86_400);
    let secs_of_day = epoch.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let wday = (days + 4).rem_euclid(7) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if month <= 2 {
        year += 1;
    }

    let jan1_days = days_from_civil(year, 1, 1);
    let yday = (days - jan1_days + 1) as u32;

    CivilDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        wday,
        yday,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[derive(Copy, Clone, Default)]
struct FmtMods {
    no_pad: bool,
    space_pad: bool,
    zero_pad: bool,
    upper: bool,
    swap_case: bool,
    width: Option<usize>,
}

/// Formats `epoch` (Unix seconds) using POSIX/Zsh `strftime` specifiers in UTC.
pub(crate) fn format_epoch_utc(fmt: &[u8], epoch: i64) -> String {
    let bytes = format_epoch_utc_bytes(fmt, epoch, 0).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn format_epoch_utc_bytes(fmt: &[u8], epoch: i64, nsecs: u32) -> Result<Vec<u8>, &'static str> {
    let dt = epoch_to_utc(epoch);
    let mut out = Vec::with_capacity(fmt.len() + 16);
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        i += 1;
        let mut mods = FmtMods::default();
        while i < fmt.len() {
            match fmt[i] {
                b'-' => mods.no_pad = true,
                b'_' => mods.space_pad = true,
                b'0' => mods.zero_pad = true,
                b'^' => mods.upper = true,
                b'#' => mods.swap_case = true,
                _ => break,
            }
            i += 1;
        }
        if i < fmt.len() && fmt[i].is_ascii_digit() {
            let mut w: usize = 0;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                w = w
                    .saturating_mul(10)
                    .saturating_add((fmt[i] - b'0') as usize);
                i += 1;
            }
            if w > MAX_STRFTIME_WIDTH {
                return Err("format width too large");
            }
            mods.width = Some(w);
        }
        if i < fmt.len() && matches!(fmt[i], b'E' | b'O') && i + 1 < fmt.len() {
            i += 1;
        }
        if i >= fmt.len() {
            out.push(b'%');
            break;
        }
        let spec = fmt[i];
        i += 1;

        let piece = format_specifier(spec, dt, epoch, nsecs, mods);
        out.extend_from_slice(piece.as_bytes());
    }
    Ok(out)
}

fn format_specifier(spec: u8, dt: CivilDateTime, epoch: i64, nsecs: u32, mods: FmtMods) -> String {
    let (mut s, is_num) = match spec {
        b'%' => ("%".to_owned(), false),
        b'Y' => (format!("{:04}", dt.year), true),
        b'y' => (format!("{:02}", dt.year.rem_euclid(100)), true),
        b'C' => (format!("{:02}", dt.year.div_euclid(100)), true),
        b'm' => (format_num_default(dt.month, 2, '0', mods), true),
        b'd' => (format_num_default(dt.day, 2, '0', mods), true),
        b'e' => (format_num_default(dt.day, 2, ' ', mods), true),
        b'f' => (dt.day.to_string(), true),
        b'H' => (format_num_default(dt.hour, 2, '0', mods), true),
        b'K' => (dt.hour.to_string(), true),
        b'I' => {
            let h12 = if dt.hour.is_multiple_of(12) {
                12
            } else {
                dt.hour % 12
            };
            (format_num_default(h12, 2, '0', mods), true)
        }
        b'L' => {
            let h12 = if dt.hour.is_multiple_of(12) {
                12
            } else {
                dt.hour % 12
            };
            (h12.to_string(), true)
        }
        b'M' => (format_num_default(dt.minute, 2, '0', mods), true),
        b'S' => (format_num_default(dt.second, 2, '0', mods), true),
        b's' => (epoch.to_string(), true),
        b'F' => (
            format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day),
            false,
        ),
        b'T' | b'X' => (
            format!("{:02}:{:02}:{:02}", dt.hour, dt.minute, dt.second),
            false,
        ),
        b'R' => (format!("{:02}:{:02}", dt.hour, dt.minute), false),
        b'D' | b'x' => (
            format!(
                "{:02}/{:02}/{:02}",
                dt.month,
                dt.day,
                dt.year.rem_euclid(100)
            ),
            false,
        ),
        b'a' => (WEEKDAY_SHORT[dt.wday as usize].to_owned(), false),
        b'A' => (WEEKDAY_LONG[dt.wday as usize].to_owned(), false),
        b'b' | b'h' => (MONTH_SHORT[(dt.month - 1) as usize].to_owned(), false),
        b'B' => (MONTH_LONG[(dt.month - 1) as usize].to_owned(), false),
        b'j' => (format_num_default(dt.yday, 3, '0', mods), true),
        b'u' => (if dt.wday == 0 { 7 } else { dt.wday }.to_string(), true),
        b'w' => (dt.wday.to_string(), true),
        b'p' => (if dt.hour < 12 { "AM" } else { "PM" }.to_owned(), false),
        b'P' => (if dt.hour < 12 { "am" } else { "pm" }.to_owned(), false),
        b'Z' => ("UTC".to_owned(), false),
        b'z' => ("+0000".to_owned(), false),
        b'n' => ("\n".to_owned(), false),
        b't' => ("\t".to_owned(), false),
        b'N' => (format!("{nsecs:09}"), false),
        b'.' => return format_subseconds(nsecs, mods.width),
        other => return format!("%{}", other as char),
    };

    if mods.upper {
        s = s.to_ascii_uppercase();
    } else if mods.swap_case {
        s = if s.chars().all(|c| !c.is_ascii_lowercase()) {
            s.to_ascii_lowercase()
        } else {
            s.to_ascii_uppercase()
        };
    }

    if let Some(width) = mods.width
        && s.len() < width
    {
        let pad_ch = if mods.space_pad || (!is_num && !mods.zero_pad) {
            ' '
        } else {
            '0'
        };
        let mut padded = String::with_capacity(width);
        for _ in 0..(width - s.len()) {
            padded.push(pad_ch);
        }
        padded.push_str(&s);
        return padded;
    }
    s
}

fn format_num_default(val: u32, default_width: usize, default_pad: char, mods: FmtMods) -> String {
    if mods.no_pad {
        return val.to_string();
    }
    let width = mods.width.unwrap_or(default_width);
    let pad = if mods.space_pad {
        ' '
    } else if mods.zero_pad {
        '0'
    } else {
        default_pad
    };
    let raw = val.to_string();
    if raw.len() >= width {
        return raw;
    }
    let mut out = String::with_capacity(width);
    for _ in 0..(width - raw.len()) {
        out.push(pad);
    }
    out.push_str(&raw);
    out
}

fn format_subseconds(nsecs: u32, width: Option<usize>) -> String {
    let digits = width.unwrap_or(3).clamp(1, 9);
    let div = 10u64.pow((9 - digits) as u32);
    let max_val = 10u64.pow(digits as u32) - 1;
    let rounded = ((u64::from(nsecs) + div / 2) / div).min(max_val);
    format!("{rounded:0digits$}")
}

fn parse_epoch_utc(fmt: &[u8], input: &[u8]) -> Option<i64> {
    let mut year: i64 = 1970;
    let mut month: u32 = 1;
    let mut day: u32 = 1;
    let mut hour: u32 = 0;
    let mut minute: u32 = 0;
    let mut second: u32 = 0;
    let mut direct_epoch: Option<i64> = None;

    let mut fi = 0usize;
    let mut ii = 0usize;

    while fi < fmt.len() {
        if fmt[fi] != b'%' || fi + 1 >= fmt.len() {
            if ii >= input.len() || input[ii] != fmt[fi] {
                return None;
            }
            fi += 1;
            ii += 1;
            continue;
        }
        fi += 1;
        match fmt[fi] {
            b'%' => {
                if ii >= input.len() || input[ii] != b'%' {
                    return None;
                }
                ii += 1;
            }
            b'Y' => year = parse_digits_i64(input, &mut ii, 4)?,
            b'y' => {
                let yy = parse_digits_i64(input, &mut ii, 2)?;
                year = if yy >= 69 { 1900 + yy } else { 2000 + yy };
            }
            b'm' => month = parse_digits_u32(input, &mut ii, 2)?,
            b'd' | b'e' => {
                while ii < input.len() && input[ii] == b' ' {
                    ii += 1;
                }
                day = parse_digits_u32(input, &mut ii, 2)?;
            }
            b'H' => hour = parse_digits_u32(input, &mut ii, 2)?,
            b'M' => minute = parse_digits_u32(input, &mut ii, 2)?,
            b'S' => second = parse_digits_u32(input, &mut ii, 2)?,
            b's' => {
                let neg = if ii < input.len() && input[ii] == b'-' {
                    ii += 1;
                    true
                } else {
                    false
                };
                let start = ii;
                while ii < input.len() && input[ii].is_ascii_digit() {
                    ii += 1;
                }
                if ii == start {
                    return None;
                }
                let val: i64 = std::str::from_utf8(&input[start..ii]).ok()?.parse().ok()?;
                direct_epoch = Some(if neg { -val } else { val });
            }
            b'F' => {
                year = parse_digits_i64(input, &mut ii, 4)?;
                if ii >= input.len() || input[ii] != b'-' {
                    return None;
                }
                ii += 1;
                month = parse_digits_u32(input, &mut ii, 2)?;
                if ii >= input.len() || input[ii] != b'-' {
                    return None;
                }
                ii += 1;
                day = parse_digits_u32(input, &mut ii, 2)?;
            }
            b'T' => {
                hour = parse_digits_u32(input, &mut ii, 2)?;
                if ii >= input.len() || input[ii] != b':' {
                    return None;
                }
                ii += 1;
                minute = parse_digits_u32(input, &mut ii, 2)?;
                if ii >= input.len() || input[ii] != b':' {
                    return None;
                }
                ii += 1;
                second = parse_digits_u32(input, &mut ii, 2)?;
            }
            _ => return None,
        }
        fi += 1;
    }

    if let Some(ep) = direct_epoch {
        return Some(ep);
    }
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))
}

fn parse_digits_i64(input: &[u8], pos: &mut usize, max_len: usize) -> Option<i64> {
    let start = *pos;
    let end = (*pos + max_len).min(input.len());
    while *pos < end && input[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == start {
        return None;
    }
    std::str::from_utf8(&input[start..*pos]).ok()?.parse().ok()
}

fn parse_digits_u32(input: &[u8], pos: &mut usize, max_len: usize) -> Option<u32> {
    u32::try_from(parse_digits_i64(input, pos, max_len)?).ok()
}
