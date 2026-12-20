//! Date and time prompt escape formatting (`%w`, `%W`, `%D`, `%D{...}`, `%T`, `%*`, `%t`).

use osh_state::ShellState;

pub(super) fn emit_prompt_date(
    code: u8,
    fmt_arg: Option<&[u8]>,
    state: &ShellState,
    out: &mut Vec<u8>,
) {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let nsecs = dur.subsec_nanos();
    let tz_val = state
        .core
        .interner
        .lookup(b"TZ")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '));
    let tz = tz_val.as_ref().map(osh_core::SmallBytes::as_bytes);
    let lc_val = state
        .core
        .interner
        .lookup(b"LC_TIME")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '));
    let lc_time = lc_val.as_ref().map(osh_core::SmallBytes::as_bytes);
    if code == b'D'
        && let Some(fmt) = fmt_arg
    {
        let pre = preexpand_zsh_subsec(fmt, nsecs);
        if let Some(rendered) = osh_sys::format_strftime_with_tz(&pre, secs, tz, lc_time) {
            out.extend_from_slice(&rendered);
            return;
        }
    }
    let (year, month, day, wday, hour, min, sec) = osh_sys::local_civil_time(secs).map_or_else(
        || civil_from_unix(secs),
        |ct| (ct.year, ct.month, ct.day, ct.wday, ct.hour, ct.min, ct.sec),
    );
    const WDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let wname = WDAYS[(wday % 7) as usize];
    match code {
        b'w' => out.extend_from_slice(format!("{wname} {day:2}").as_bytes()),
        b'W' => out.extend_from_slice(format!("{month:02}/{day:02}/{:02}", year % 100).as_bytes()),
        b'D' => {
            if let Some(fmt) = fmt_arg {
                format_strftime_prompt(
                    fmt, secs, year, month, day, wname, hour, min, sec, nsecs, out,
                );
            } else {
                out.extend_from_slice(format!("{:02}-{month:02}-{day:02}", year % 100).as_bytes());
            }
        }
        b'T' => out.extend_from_slice(format!("{hour:02}:{min:02}").as_bytes()),
        b'*' => out.extend_from_slice(format!("{hour:02}:{min:02}:{sec:02}").as_bytes()),
        b't' => {
            let h12 = match hour % 12 {
                0 => 12,
                h => h,
            };
            let ampm = if hour < 12 { "AM" } else { "PM" };
            out.extend_from_slice(format!("{h12}:{min:02}{ampm}").as_bytes());
        }
        _ => {}
    }
}

#[expect(clippy::too_many_arguments, reason = "pure date/time field formatter")]
fn format_strftime_prompt(
    fmt: &[u8],
    unix_secs: i64,
    year: i64,
    month: u32,
    day: u32,
    wname: &str,
    hour: u32,
    min: u32,
    sec: u32,
    nsecs: u32,
    out: &mut Vec<u8>,
) {
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        let spec_start = i;
        i += 1;
        let width_start = i;
        while i < fmt.len() && fmt[i].is_ascii_digit() {
            i += 1;
        }
        let width: Option<usize> = (i > width_start)
            .then(|| std::str::from_utf8(&fmt[width_start..i]).ok()?.parse().ok())
            .flatten();
        if i >= fmt.len() {
            out.extend_from_slice(&fmt[spec_start..]);
            break;
        }
        match fmt[i] {
            b'%' => out.push(b'%'),
            b'Y' => out.extend_from_slice(format!("{year:04}").as_bytes()),
            b'y' => out.extend_from_slice(format!("{:02}", year % 100).as_bytes()),
            b'm' => out.extend_from_slice(format!("{month:02}").as_bytes()),
            b'd' => out.extend_from_slice(format!("{day:02}").as_bytes()),
            b'e' => out.extend_from_slice(format!("{day:2}").as_bytes()),
            b'a' => out.extend_from_slice(wname.as_bytes()),
            b'F' => out.extend_from_slice(format!("{year:04}-{month:02}-{day:02}").as_bytes()),
            b'H' => out.extend_from_slice(format!("{hour:02}").as_bytes()),
            b'M' => out.extend_from_slice(format!("{min:02}").as_bytes()),
            b'S' => out.extend_from_slice(format!("{sec:02}").as_bytes()),
            b's' => out.extend_from_slice(unix_secs.to_string().as_bytes()),
            b'.' => {
                let full = format!("{nsecs:09}");
                let take = width.unwrap_or(3).min(9);
                out.extend_from_slice(&full.as_bytes()[..take]);
            }
            b'N' if width.is_none() => {
                out.extend_from_slice(format!("{nsecs:09}").as_bytes());
            }
            _ => {
                out.extend_from_slice(&fmt[spec_start..=i]);
            }
        }
        i += 1;
    }
}

fn preexpand_zsh_subsec(fmt: &[u8], nsecs: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(fmt.len());
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        let spec_start = i;
        i += 1;
        let width_start = i;
        while i < fmt.len() && fmt[i].is_ascii_digit() {
            i += 1;
        }
        if i < fmt.len() && fmt[i] == b'.' {
            let width = (i > width_start)
                .then(|| std::str::from_utf8(&fmt[width_start..i]).ok()?.parse().ok())
                .flatten()
                .unwrap_or(3usize)
                .min(9);
            let full = format!("{nsecs:09}");
            out.extend_from_slice(&full.as_bytes()[..width]);
            i += 1;
        } else if i < fmt.len() && fmt[i] == b'N' && i == width_start {
            out.extend_from_slice(format!("{nsecs:09}").as_bytes());
            i += 1;
        } else {
            out.extend_from_slice(&fmt[spec_start..=i.min(fmt.len() - 1)]);
            i += 1;
        }
    }
    out
}

fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let wday = (days + 4).rem_euclid(7) as u32;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = y + i64::from(m <= 2);
    (year, m, d, wday, hour, min, sec)
}
