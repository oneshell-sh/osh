//! `zsh/datetime` (`strftime`) builtin and pure-Rust UTC civil calendar conversion.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, write_all_fd, write_stderr};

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

/// `strftime [-q] [-r] [-s var] format [epochtime]`
pub(crate) fn builtin_strftime<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut reverse = false;
    let mut quiet = false;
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
                b'n' => {}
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

    let result = if reverse {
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
        epoch.to_string()
    } else {
        let epoch = match rest.get(1) {
            Some(arg) => {
                let s = String::from_utf8_lossy(arg.as_bytes());
                let int_part = s.trim().split('.').next().unwrap_or("");
                match int_part.parse::<i64>() {
                    Ok(v) => v,
                    Err(_) => {
                        if !quiet {
                            write_stderr(world, "strftime", &format!("invalid epoch time: {s}"));
                        }
                        return Ok(ExitStatus::FAILURE);
                    }
                }
            }
            None => world.realtime_now().0,
        };
        format_epoch_utc(fmt.as_bytes(), epoch)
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
            Value::Scalar(SmallBytes::from(result)),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        let mut line = result.into_bytes();
        line.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &line)?;
    }
    Ok(ExitStatus::SUCCESS)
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

/// Formats `epoch` (Unix seconds) using POSIX/Zsh `strftime` specifiers in UTC.
pub(crate) fn format_epoch_utc(fmt: &[u8], epoch: i64) -> String {
    let dt = epoch_to_utc(epoch);
    let mut out = String::with_capacity(fmt.len() + 16);
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i] as char);
            i += 1;
            continue;
        }
        i += 1;
        if matches!(fmt[i], b'-' | b'_' | b'0') && i + 1 < fmt.len() {
            i += 1;
        }
        match fmt[i] {
            b'%' => out.push('%'),
            b'Y' => out.push_str(&format!("{:04}", dt.year)),
            b'y' => out.push_str(&format!("{:02}", dt.year.rem_euclid(100))),
            b'C' => out.push_str(&format!("{:02}", dt.year.div_euclid(100))),
            b'm' => out.push_str(&format!("{:02}", dt.month)),
            b'd' => out.push_str(&format!("{:02}", dt.day)),
            b'e' => out.push_str(&format!("{:2}", dt.day)),
            b'H' => out.push_str(&format!("{:02}", dt.hour)),
            b'I' => {
                let h12 = match dt.hour % 12 {
                    0 => 12,
                    h => h,
                };
                out.push_str(&format!("{h12:02}"));
            }
            b'M' => out.push_str(&format!("{:02}", dt.minute)),
            b'S' => out.push_str(&format!("{:02}", dt.second)),
            b's' => out.push_str(&epoch.to_string()),
            b'F' => out.push_str(&format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day)),
            b'T' => out.push_str(&format!("{:02}:{:02}:{:02}", dt.hour, dt.minute, dt.second)),
            b'R' => out.push_str(&format!("{:02}:{:02}", dt.hour, dt.minute)),
            b'D' => out.push_str(&format!(
                "{:02}/{:02}/{:02}",
                dt.month,
                dt.day,
                dt.year.rem_euclid(100)
            )),
            b'a' => out.push_str(WEEKDAY_SHORT[dt.wday as usize]),
            b'A' => out.push_str(WEEKDAY_LONG[dt.wday as usize]),
            b'b' | b'h' => out.push_str(MONTH_SHORT[(dt.month - 1) as usize]),
            b'B' => out.push_str(MONTH_LONG[(dt.month - 1) as usize]),
            b'j' => out.push_str(&format!("{:03}", dt.yday)),
            b'u' => out.push_str(&if dt.wday == 0 { 7 } else { dt.wday }.to_string()),
            b'w' => out.push_str(&dt.wday.to_string()),
            b'p' => out.push_str(if dt.hour < 12 { "AM" } else { "PM" }),
            b'P' => out.push_str(if dt.hour < 12 { "am" } else { "pm" }),
            b'Z' => out.push_str("UTC"),
            b'z' => out.push_str("+0000"),
            b'n' => out.push('\n'),
            b't' => out.push('\t'),
            other => {
                out.push('%');
                out.push(other as char);
            }
        }
        i += 1;
    }
    out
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
