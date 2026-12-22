//! Localized `zsh/datetime` `strftime` formatting with non-Linux GNU flag emulation.

#[cfg(not(target_os = "linux"))]
use super::format_specifier;
#[cfg(any(not(target_os = "linux"), test))]
use super::pad_left;
use super::{FmtMods, MAX_STRFTIME_WIDTH, epoch_to_utc, format_epoch_utc_bytes, format_subseconds};

#[cfg(any(not(target_os = "linux"), test))]
fn apply_gnu_strftime_mods(raw: &[u8], mods: FmtMods) -> Vec<u8> {
    let Ok(orig) = std::str::from_utf8(raw) else {
        return raw.to_vec();
    };
    let is_num = !orig.is_empty() && orig.bytes().all(|b| b.is_ascii_digit() || b == b' ');
    let mut s = if mods.no_pad {
        let trimmed = orig.trim_start_matches([' ', '0']);
        if trimmed.is_empty() && orig.contains('0') {
            "0".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        orig.to_owned()
    };
    if mods.upper {
        s = s.to_uppercase();
    } else if mods.swap_case {
        s = if s.chars().all(|c| !c.is_ascii_lowercase()) {
            s.to_ascii_lowercase()
        } else {
            s.to_ascii_uppercase()
        };
    }
    if let Some(width) = mods.width {
        let pad_ch = if mods.space_pad || (!is_num && !mods.zero_pad) {
            ' '
        } else {
            '0'
        };
        s = pad_left(s, width, pad_ch);
    }
    s.into_bytes()
}

fn format_unpadded_tz_field(
    spec: &[u8],
    epoch: i64,
    tz: Option<&[u8]>,
    lc_time: Option<&[u8]>,
    fallback: impl FnOnce() -> String,
) -> Vec<u8> {
    if let Some(raw) = osh_sys::format_strftime_with_tz(spec, epoch, tz, lc_time) {
        let trimmed = raw
            .iter()
            .position(|&b| b != b'0')
            .map_or(b"0".as_slice(), |pos| &raw[pos..]);
        return trimmed.to_vec();
    }
    fallback().into_bytes()
}

pub(super) fn format_epoch_localized_bytes(
    fmt: &[u8],
    epoch: i64,
    nsecs: u32,
    tz: Option<&[u8]>,
    lc_time: Option<&[u8]>,
) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity(fmt.len() + 16);
    for (seg_idx, seg) in fmt.split(|&b| b == 0).enumerate() {
        if seg_idx > 0 {
            out.push(0);
        }
        if seg.is_empty() {
            continue;
        }
        let mut pre = Vec::with_capacity(seg.len() + 16);
        let mut needs_libc = false;
        let mut i = 0usize;
        while i < seg.len() {
            if seg[i] != b'%' || i + 1 >= seg.len() {
                pre.push(seg[i]);
                i += 1;
                continue;
            }
            let dir_start = i;
            i += 1;
            let mut mods = FmtMods::default();
            while i < seg.len() {
                match seg[i] {
                    b'-' => mods.no_pad = true,
                    b'_' => mods.space_pad = true,
                    b'0' => mods.zero_pad = true,
                    b'^' => mods.upper = true,
                    b'#' => mods.swap_case = true,
                    _ => break,
                }
                i += 1;
            }
            let width_start = i;
            if i < seg.len() && seg[i].is_ascii_digit() {
                let mut w: usize = 0;
                while i < seg.len() && seg[i].is_ascii_digit() {
                    w = w
                        .saturating_mul(10)
                        .saturating_add((seg[i] - b'0') as usize);
                    i += 1;
                }
                if w > MAX_STRFTIME_WIDTH {
                    return Err("format width too large");
                }
                mods.width = Some(w);
            }
            let mod_byte = if i < seg.len() && matches!(seg[i], b'E' | b'O') && i + 1 < seg.len() {
                let b = seg[i];
                i += 1;
                Some(b)
            } else {
                None
            };
            if i >= seg.len() {
                pre.extend_from_slice(&seg[dir_start..]);
                needs_libc = true;
                break;
            }
            let spec = seg[i];
            i += 1;
            if mod_byte.is_none() {
                match spec {
                    b'%' if width_start == dir_start + 1 && mods.width.is_none() => {
                        pre.extend_from_slice(b"%%");
                        needs_libc = true;
                        continue;
                    }
                    b'.' => {
                        pre.extend_from_slice(format_subseconds(nsecs, mods.width).as_bytes());
                        continue;
                    }
                    b'N' => {
                        pre.extend_from_slice(format!("{nsecs:09}").as_bytes());
                        continue;
                    }
                    b'f' => {
                        let f = format_unpadded_tz_field(b"%d", epoch, tz, lc_time, || {
                            epoch_to_utc(epoch).day.to_string()
                        });
                        pre.extend_from_slice(&f);
                        continue;
                    }
                    b'K' => {
                        let f = format_unpadded_tz_field(b"%H", epoch, tz, lc_time, || {
                            epoch_to_utc(epoch).hour.to_string()
                        });
                        pre.extend_from_slice(&f);
                        continue;
                    }
                    b'L' => {
                        let f = format_unpadded_tz_field(b"%I", epoch, tz, lc_time, || {
                            let h = epoch_to_utc(epoch).hour;
                            if h.is_multiple_of(12) { 12 } else { h % 12 }.to_string()
                        });
                        pre.extend_from_slice(&f);
                        continue;
                    }
                    _ => {}
                }
            }
            #[cfg(not(target_os = "linux"))]
            if mods.has_gnu_mods() && spec != b'%' {
                if !needs_libc {
                    out.extend_from_slice(&pre);
                } else if let Some(r) = osh_sys::format_strftime_with_tz(&pre, epoch, tz, lc_time) {
                    out.extend_from_slice(&r);
                } else {
                    return format_epoch_utc_bytes(fmt, epoch, nsecs);
                }
                pre.clear();
                needs_libc = false;
                let mut posix_dir = Vec::with_capacity(3);
                posix_dir.push(b'%');
                if let Some(m) = mod_byte {
                    posix_dir.push(m);
                }
                posix_dir.push(spec);
                let base = osh_sys::format_strftime_with_tz(&posix_dir, epoch, tz, lc_time)
                    .unwrap_or_else(|| {
                        format_specifier(
                            spec,
                            epoch_to_utc(epoch),
                            epoch,
                            nsecs,
                            FmtMods::default(),
                        )
                        .into_bytes()
                    });
                out.extend_from_slice(&apply_gnu_strftime_mods(&base, mods));
                continue;
            }
            pre.extend_from_slice(&seg[dir_start..i]);
            needs_libc = true;
        }
        if !needs_libc {
            out.extend_from_slice(&pre);
        } else if let Some(rendered) = osh_sys::format_strftime_with_tz(&pre, epoch, tz, lc_time) {
            out.extend_from_slice(&rendered);
        } else {
            out.extend_from_slice(&format_epoch_utc_bytes(seg, epoch, nsecs)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{FmtMods, apply_gnu_strftime_mods};

    #[test]
    fn gnu_strftime_mods_emulate_case_pad_and_width() {
        let swap = FmtMods {
            swap_case: true,
            ..FmtMods::default()
        };
        assert_eq!(apply_gnu_strftime_mods(b"Thursday", swap), b"THURSDAY");
        let up_pad = FmtMods {
            upper: true,
            space_pad: true,
            width: Some(10),
            ..FmtMods::default()
        };
        assert_eq!(apply_gnu_strftime_mods(b"January", up_pad), b"   JANUARY");
        let no_pad = FmtMods {
            no_pad: true,
            ..FmtMods::default()
        };
        assert_eq!(apply_gnu_strftime_mods(b"06", no_pad), b"6");
        assert_eq!(apply_gnu_strftime_mods(b" 1", no_pad), b"1");
        let zero_w = FmtMods {
            zero_pad: true,
            width: Some(3),
            ..FmtMods::default()
        };
        assert_eq!(apply_gnu_strftime_mods(b"2", zero_w), b"002");
    }
}
