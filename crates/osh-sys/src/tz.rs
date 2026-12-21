//! Thread-safe, zero-`environ`-mutation timezone resolution (`TZif` v1/v2/v3 + POSIX `TZ`).
//!
//! Replaces the legacy `TZ_LOCK` + `setenv("TZ")` + `tzset()` path so `format_strftime_with_tz`
//! is completely lock-free and never mutates process-global `environ`.

use std::fs;
use std::path::Path;

/// Resolved timezone rule for a single Unix timestamp.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TzOffset {
    /// Seconds east of UTC (e.g., `+32400` for `Asia/Tokyo`, `-18000` for `EST`).
    pub utc_offset_sec: i32,
    pub is_dst: bool,
    pub abbr: Vec<u8>,
}

/// Gregorian civil time fields matching POSIX `struct tm`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct CivilTime {
    pub year: i32,
    /// 1..=12
    pub month: u8,
    /// 1..=31
    pub day: u8,
    /// 0..=23
    pub hour: u8,
    /// 0..=59
    pub min: u8,
    /// 0..=59
    pub sec: u8,
    /// 0 = Sunday ..= 6 = Saturday
    pub wday: u8,
    /// 0..=365
    pub yday: u16,
}

const SECS_PER_DAY: i64 = 86_400;
const ZONEINFO_DIR: &str = "/usr/share/zoneinfo";

/// Resolves `tz_bytes` at `unix_secs` without touching process-global `environ` or `tzset()`.
pub(crate) fn resolve_tz(tz_bytes: &[u8], unix_secs: i64) -> Option<TzOffset> {
    if tz_bytes.is_empty() {
        return Some(TzOffset {
            utc_offset_sec: 0,
            is_dst: false,
            abbr: b"UTC".to_vec(),
        });
    }
    let spec = tz_bytes.strip_prefix(b":").unwrap_or(tz_bytes);
    if spec.is_empty() {
        return Some(TzOffset {
            utc_offset_sec: 0,
            is_dst: false,
            abbr: b"UTC".to_vec(),
        });
    }
    if matches!(spec, b"UTC" | b"UTC0" | b"Z") {
        return Some(TzOffset {
            utc_offset_sec: 0,
            is_dst: false,
            abbr: b"UTC".to_vec(),
        });
    }
    if matches!(spec, b"GMT" | b"GMT0") {
        return Some(TzOffset {
            utc_offset_sec: 0,
            is_dst: false,
            abbr: b"GMT".to_vec(),
        });
    }

    if let Some(data) = read_zoneinfo(spec)
        && let Some(resolved) = parse_and_lookup_tzif(&data, unix_secs)
    {
        return Some(resolved);
    }

    let posix = parse_posix_tz(spec)?;
    Some(eval_posix_tz(&posix, unix_secs))
}

fn read_zoneinfo(spec: &[u8]) -> Option<Vec<u8>> {
    let spec_str = std::str::from_utf8(spec).ok()?;
    if spec_str.contains('\0') {
        return None;
    }
    let rel = Path::new(spec_str);
    if rel
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let path = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        Path::new(ZONEINFO_DIR).join(rel)
    };
    fs::read(path).ok()
}

/// Converts a Unix timestamp plus `utc_offset_sec` to Gregorian civil time using
/// Howard Hinnant's exact `civil_from_days` algorithm.
pub(crate) fn civil_from_unix(unix_secs: i64, utc_offset_sec: i32) -> Option<CivilTime> {
    let local_secs = unix_secs.checked_add(i64::from(utc_offset_sec))?;
    let days = local_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = local_secs.rem_euclid(SECS_PER_DAY);

    let hour = (secs_of_day / 3600) as u8;
    let min = ((secs_of_day % 3600) / 60) as u8;
    let sec = (secs_of_day % 60) as u8;
    // 1970-01-01 was Thursday (wday = 4).
    let wday = (days + 4).rem_euclid(7) as u8;

    let z = days.checked_add(719_468)?;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8; // [1, 12]
    let year = i32::try_from(y + i64::from(m <= 2)).ok()?;

    let yday = day_of_year(year, m, d);
    Some(CivilTime {
        year,
        month: m,
        day: d,
        hour,
        min,
        sec,
        wday,
        yday,
    })
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn day_of_year(year: i32, month: u8, day: u8) -> u16 {
    let mut sum = u16::from(day) - 1;
    for m in 1..month {
        sum += u16::from(days_in_month(year, m));
    }
    sum
}

struct TzifHeader {
    version: u8,
    isut_cnt: usize,
    isstd_cnt: usize,
    leap_cnt: usize,
    time_cnt: usize,
    type_cnt: usize,
    char_cnt: usize,
}

fn read_be_u32(data: &[u8], off: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_be_i32(data: &[u8], off: usize) -> Option<i32> {
    let slice: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(i32::from_be_bytes(slice))
}

fn read_be_i64(data: &[u8], off: usize) -> Option<i64> {
    let slice: [u8; 8] = data.get(off..off + 8)?.try_into().ok()?;
    Some(i64::from_be_bytes(slice))
}

fn parse_tzif_header(data: &[u8], off: usize) -> Option<TzifHeader> {
    if data.get(off..off + 4)? != b"TZif" {
        return None;
    }
    let version = *data.get(off + 4)?;
    Some(TzifHeader {
        version,
        isut_cnt: read_be_u32(data, off + 20)? as usize,
        isstd_cnt: read_be_u32(data, off + 24)? as usize,
        leap_cnt: read_be_u32(data, off + 28)? as usize,
        time_cnt: read_be_u32(data, off + 32)? as usize,
        type_cnt: read_be_u32(data, off + 36)? as usize,
        char_cnt: read_be_u32(data, off + 40)? as usize,
    })
}

fn parse_and_lookup_tzif(data: &[u8], unix_secs: i64) -> Option<TzOffset> {
    let h1 = parse_tzif_header(data, 0)?;
    let (hdr, body_off, is_64) = if h1.version >= b'2' {
        let v1_body = h1
            .time_cnt
            .checked_mul(5)?
            .checked_add(h1.type_cnt.checked_mul(6)?)?
            .checked_add(h1.char_cnt)?
            .checked_add(h1.leap_cnt.checked_mul(8)?)?
            .checked_add(h1.isstd_cnt)?
            .checked_add(h1.isut_cnt)?;
        let h2_off = 44usize.checked_add(v1_body)?;
        let h2 = parse_tzif_header(data, h2_off)?;
        (h2, h2_off.checked_add(44)?, true)
    } else {
        (h1, 44, false)
    };

    if hdr.type_cnt == 0 {
        return None;
    }
    let t_size = if is_64 { 8usize } else { 4usize };
    let times_off = body_off;
    let times_len = hdr.time_cnt.checked_mul(t_size)?;
    let idx_off = times_off.checked_add(times_len)?;
    let types_off = idx_off.checked_add(hdr.time_cnt)?;
    let chars_off = types_off.checked_add(hdr.type_cnt.checked_mul(6)?)?;
    let leap_off = chars_off.checked_add(hdr.char_cnt)?;
    let leap_size = if is_64 { 12usize } else { 8usize };
    let isstd_off = leap_off.checked_add(hdr.leap_cnt.checked_mul(leap_size)?)?;
    let isut_off = isstd_off.checked_add(hdr.isstd_cnt)?;
    let footer_off = isut_off.checked_add(hdr.isut_cnt)?;

    if footer_off > data.len() {
        return None;
    }

    let get_tt = |type_idx: usize| -> Option<TzOffset> {
        if type_idx >= hdr.type_cnt {
            return None;
        }
        let off = types_off + type_idx * 6;
        let utoff = read_be_i32(data, off)?;
        let is_dst = *data.get(off + 4)? != 0;
        let abbr_idx = *data.get(off + 5)? as usize;
        let abbr_slice = data.get(chars_off..leap_off)?.get(abbr_idx..)?;
        let end = abbr_slice
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(abbr_slice.len());
        Some(TzOffset {
            utc_offset_sec: utoff,
            is_dst,
            abbr: abbr_slice[..end].to_vec(),
        })
    };

    let get_time = |i: usize| -> Option<i64> {
        let off = times_off + i * t_size;
        if is_64 {
            read_be_i64(data, off)
        } else {
            read_be_i32(data, off).map(i64::from)
        }
    };

    if hdr.time_cnt == 0 {
        return get_tt(0);
    }

    let first_t = get_time(0)?;
    if unix_secs < first_t {
        for i in 0..hdr.type_cnt {
            if let Some(tt) = get_tt(i)
                && !tt.is_dst
            {
                return Some(tt);
            }
        }
        return get_tt(0);
    }

    let last_t = get_time(hdr.time_cnt - 1)?;
    if unix_secs >= last_t {
        if is_64
            && let Some(footer) = data.get(footer_off..)
            && let Some(rest) = footer.strip_prefix(b"\n")
            && let Some(end) = rest.iter().position(|&b| b == b'\n')
        {
            let tz_str = &rest[..end];
            if !tz_str.is_empty()
                && let Some(posix) = parse_posix_tz(tz_str)
            {
                return Some(eval_posix_tz(&posix, unix_secs));
            }
        }
        let type_idx = *data.get(idx_off + hdr.time_cnt - 1)? as usize;
        return get_tt(type_idx);
    }

    let mut lo = 0usize;
    let mut hi = hdr.time_cnt;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if get_time(mid)? <= unix_secs {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let idx = lo.saturating_sub(1);
    let type_idx = *data.get(idx_off + idx)? as usize;
    get_tt(type_idx)
}

#[derive(Clone, Debug)]
struct PosixTz {
    std_abbr: Vec<u8>,
    /// Seconds east of UTC (already negated from POSIX convention).
    std_utc_offset: i32,
    dst: Option<PosixDst>,
}

#[derive(Clone, Debug)]
struct PosixDst {
    abbr: Vec<u8>,
    utc_offset: i32,
    start: TzRule,
    end: TzRule,
}

#[derive(Copy, Clone, Debug)]
struct TzRule {
    date: RuleDate,
    /// Seconds after local midnight (may be negative or >= 86400 in TZif v3).
    time_sec: i32,
}

#[derive(Copy, Clone, Debug)]
enum RuleDate {
    JulianNoLeap(u16), // J1..=J365
    JulianZero(u16),   // 0..=365
    MonthWeekDay { month: u8, week: u8, wday: u8 },
}

fn parse_tz_abbr(mut s: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    if let Some(rest) = s.strip_prefix(b"<") {
        let end = rest.iter().position(|&b| b == b'>')?;
        if end == 0 {
            return None;
        }
        return Some((rest[..end].to_vec(), &rest[end + 1..]));
    }
    let mut n = 0usize;
    while n < s.len() && s[n].is_ascii_alphabetic() {
        n += 1;
    }
    if n == 0 {
        return None;
    }
    let abbr = s[..n].to_vec();
    s = &s[n..];
    Some((abbr, s))
}

fn parse_unsigned(s: &[u8]) -> Option<(u32, &[u8])> {
    let mut n = 0usize;
    let mut val = 0u32;
    while n < s.len() && s[n].is_ascii_digit() {
        val = val.checked_mul(10)?.checked_add(u32::from(s[n] - b'0'))?;
        n += 1;
    }
    if n == 0 {
        return None;
    }
    Some((val, &s[n..]))
}

/// Parses `[+-]hh[:mm[:ss]]` returning raw signed seconds (positive = west in POSIX offsets).
fn parse_posix_offset(mut s: &[u8]) -> Option<(i32, &[u8])> {
    let neg = if let Some(rest) = s.strip_prefix(b"-") {
        s = rest;
        true
    } else if let Some(rest) = s.strip_prefix(b"+") {
        s = rest;
        false
    } else {
        false
    };
    let (h, rest) = parse_unsigned(s)?;
    if h > 167 {
        return None;
    }
    let mut total = i32::try_from(h).ok()?.checked_mul(3600)?;
    s = rest;
    if let Some(rest) = s.strip_prefix(b":") {
        let (m, rest) = parse_unsigned(rest)?;
        if m >= 60 {
            return None;
        }
        total = total.checked_add(i32::try_from(m).ok()?.checked_mul(60)?)?;
        s = rest;
        if let Some(rest) = s.strip_prefix(b":") {
            let (sec, rest) = parse_unsigned(rest)?;
            if sec >= 60 {
                return None;
            }
            total = total.checked_add(i32::try_from(sec).ok()?)?;
            s = rest;
        }
    }
    Some((if neg { -total } else { total }, s))
}

fn parse_tz_rule(s: &[u8]) -> Option<(TzRule, &[u8])> {
    let (date, mut rest) = if let Some(r) = s.strip_prefix(b"M") {
        let (month, r) = parse_unsigned(r)?;
        let r = r.strip_prefix(b".")?;
        let (week, r) = parse_unsigned(r)?;
        let r = r.strip_prefix(b".")?;
        let (wday, r) = parse_unsigned(r)?;
        if !(1..=12).contains(&month) || !(1..=5).contains(&week) || wday > 6 {
            return None;
        }
        (
            RuleDate::MonthWeekDay {
                month: month as u8,
                week: week as u8,
                wday: wday as u8,
            },
            r,
        )
    } else if let Some(r) = s.strip_prefix(b"J") {
        let (day, r) = parse_unsigned(r)?;
        if !(1..=365).contains(&day) {
            return None;
        }
        (RuleDate::JulianNoLeap(day as u16), r)
    } else {
        let (day, r) = parse_unsigned(s)?;
        if day > 365 {
            return None;
        }
        (RuleDate::JulianZero(day as u16), r)
    };
    let time_sec = if let Some(r) = rest.strip_prefix(b"/") {
        let (t, r) = parse_posix_offset(r)?;
        rest = r;
        t
    } else {
        7200
    };
    Some((TzRule { date, time_sec }, rest))
}

fn parse_posix_tz(spec: &[u8]) -> Option<PosixTz> {
    let (std_abbr, rest) = parse_tz_abbr(spec)?;
    let (std_posix_off, rest) = parse_posix_offset(rest)?;
    let std_utc_offset = std_posix_off.checked_neg()?;
    if rest.is_empty() {
        return Some(PosixTz {
            std_abbr,
            std_utc_offset,
            dst: None,
        });
    }
    let (dst_abbr, mut rest) = parse_tz_abbr(rest)?;
    let dst_utc_offset = if rest.is_empty() || rest.starts_with(b",") {
        std_utc_offset.checked_add(3600)?
    } else {
        let (dst_posix_off, r) = parse_posix_offset(rest)?;
        rest = r;
        dst_posix_off.checked_neg()?
    };
    let (start, end) = if let Some(r) = rest.strip_prefix(b",") {
        let (start, r) = parse_tz_rule(r)?;
        let r = r.strip_prefix(b",")?;
        let (end, r) = parse_tz_rule(r)?;
        if !r.is_empty() {
            return None;
        }
        (start, end)
    } else if rest.is_empty() {
        // Default US transition rules when DST abbreviation has no explicit rule.
        (
            TzRule {
                date: RuleDate::MonthWeekDay {
                    month: 3,
                    week: 2,
                    wday: 0,
                },
                time_sec: 7200,
            },
            TzRule {
                date: RuleDate::MonthWeekDay {
                    month: 11,
                    week: 1,
                    wday: 0,
                },
                time_sec: 7200,
            },
        )
    } else {
        return None;
    };
    Some(PosixTz {
        std_abbr,
        std_utc_offset,
        dst: Some(PosixDst {
            abbr: dst_abbr,
            utc_offset: dst_utc_offset,
            start,
            end,
        }),
    })
}

fn rule_local_secs(year: i32, rule: TzRule) -> i64 {
    let day = match rule.date {
        RuleDate::JulianZero(n) => days_from_civil(year, 1, 1) + i64::from(n),
        RuleDate::JulianNoLeap(j) => {
            let extra = i64::from(is_leap_year(year) && j >= 60);
            days_from_civil(year, 1, 1) + i64::from(j - 1) + extra
        }
        RuleDate::MonthWeekDay { month, week, wday } => {
            let first_day = days_from_civil(year, month, 1);
            let first_wday = (first_day + 4).rem_euclid(7) as u8;
            let delta = (i32::from(wday) - i32::from(first_wday)).rem_euclid(7) as u8;
            let mut dom = 1u8 + delta;
            let max_dom = days_in_month(year, month);
            let mut cur_week = 1u8;
            while cur_week < week && dom + 7 <= max_dom {
                dom += 7;
                cur_week += 1;
            }
            first_day + i64::from(dom - 1)
        }
    };
    day * SECS_PER_DAY + i64::from(rule.time_sec)
}

fn eval_posix_tz(tz: &PosixTz, unix_secs: i64) -> TzOffset {
    let Some(dst) = &tz.dst else {
        return TzOffset {
            utc_offset_sec: tz.std_utc_offset,
            is_dst: false,
            abbr: tz.std_abbr.clone(),
        };
    };
    let year = civil_from_unix(unix_secs, tz.std_utc_offset).map_or(1970, |ct| ct.year);
    let start_utc = rule_local_secs(year, dst.start) - i64::from(tz.std_utc_offset);
    let end_utc = rule_local_secs(year, dst.end) - i64::from(dst.utc_offset);

    let in_dst = if start_utc < end_utc {
        unix_secs >= start_utc && unix_secs < end_utc
    } else if start_utc > end_utc {
        unix_secs >= start_utc || unix_secs < end_utc
    } else {
        false
    };

    if in_dst {
        TzOffset {
            utc_offset_sec: dst.utc_offset,
            is_dst: true,
            abbr: dst.abbr.clone(),
        }
    } else {
        TzOffset {
            utc_offset_sec: tz.std_utc_offset,
            is_dst: false,
            abbr: tz.std_abbr.clone(),
        }
    }
}

/// Replaces `%s` and `%z` (skipping `%%`) in a `strftime` format string because
/// glibc's `strftime_l` ignores `tm_gmtoff` for `%s` and Apple Libc ignores `tm_gmtoff`
/// for `%z` in synthetic `struct tm` values.
pub(crate) fn expand_strftime_specifiers(
    fmt: &[u8],
    unix_secs: i64,
    utc_offset_sec: Option<i32>,
) -> Vec<u8> {
    if !fmt.contains(&b'%') {
        return fmt.to_vec();
    }
    let mut out = Vec::with_capacity(fmt.len());
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] == b'%' && i + 1 < fmt.len() {
            match fmt[i + 1] {
                b'%' => {
                    out.extend_from_slice(b"%%");
                    i += 2;
                    continue;
                }
                b's' => {
                    out.extend_from_slice(unix_secs.to_string().as_bytes());
                    i += 2;
                    continue;
                }
                b'z' => {
                    if let Some(off) = utc_offset_sec {
                        let sign = if off < 0 { '-' } else { '+' };
                        let abs = off.unsigned_abs();
                        let hh = abs / 3600;
                        let mm = (abs % 3600) / 60;
                        out.extend_from_slice(format!("{sign}{hh:02}{mm:02}").as_bytes());
                    } else {
                        out.extend_from_slice(b"%z");
                    }
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(fmt[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_utc_gmt_and_empty_tz() {
        for spec in [b"".as_slice(), b":", b"UTC", b"UTC0", b"Z"] {
            let res = resolve_tz(spec, 0).expect("resolved");
            assert_eq!(res.utc_offset_sec, 0);
            assert!(!res.is_dst);
            assert_eq!(res.abbr, b"UTC");
        }
        let gmt = resolve_tz(b"GMT", 0).expect("gmt");
        assert_eq!(gmt.utc_offset_sec, 0);
        assert_eq!(gmt.abbr, b"GMT");
    }

    #[test]
    fn parses_posix_tz_offsets_and_dst_rules() {
        // POSIX EST5EDT: standard = UTC-5, DST = UTC-4.
        let winter = resolve_tz(b"EST5EDT,M3.2.0,M11.1.0", 0).expect("winter");
        assert_eq!(winter.utc_offset_sec, -18_000);
        assert!(!winter.is_dst);
        assert_eq!(winter.abbr, b"EST");

        // 2024-07-01 12:00:00 UTC is inside EDT.
        let july_2024 = 1_719_835_200;
        let summer = resolve_tz(b"EST5EDT,M3.2.0,M11.1.0", july_2024).expect("summer");
        assert_eq!(summer.utc_offset_sec, -14_400);
        assert!(summer.is_dst);
        assert_eq!(summer.abbr, b"EDT");

        // JST-9 means UTC+9.
        let jst = resolve_tz(b"JST-9", 0).expect("jst");
        assert_eq!(jst.utc_offset_sec, 32_400);
        assert!(!jst.is_dst);
        assert_eq!(jst.abbr, b"JST");
    }

    #[test]
    fn civil_time_epoch_and_leap_day() {
        let ep = civil_from_unix(0, 0).expect("epoch");
        assert_eq!(
            (ep.year, ep.month, ep.day, ep.hour, ep.min, ep.sec),
            (1970, 1, 1, 0, 0, 0)
        );
        assert_eq!(ep.wday, 4);

        let leap = civil_from_unix(1_709_164_800, 0).expect("2024-02-29");
        assert_eq!((leap.year, leap.month, leap.day), (2024, 2, 29));
        assert_eq!(leap.yday, 59);
    }

    #[test]
    fn expand_epoch_specifier_preserves_escaped_percent() {
        assert_eq!(
            expand_strftime_specifiers(b"%%s %s %%z %z", 42, Some(32_400)),
            b"%%s 42 %%z +0900"
        );
        assert_eq!(
            expand_strftime_specifiers(b"%z", 42, Some(-18_000)),
            b"-0500"
        );
        assert_eq!(expand_strftime_specifiers(b"%z", 42, None), b"%z");
    }
}
