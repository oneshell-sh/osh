//! Anonymous capture descriptors, `/dev/null` reuse, and bounded output truncation.

use osh_core::{Fd, NulFreeBytes};
use osh_sys::{FdIo, OpenFlags, SeekWhence, UnixWorld};

/// Strategy for truncating captured stdout/stderr streams that exceed `max_output`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum TruncateMode {
    #[default]
    Head,
    Tail,
    Middle,
}

impl TruncateMode {
    /// Parses `"head"`, `"tail"`, or `"middle"`.
    #[must_use]
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "head" => Some(Self::Head),
            "tail" => Some(Self::Tail),
            "middle" => Some(Self::Middle),
            _ => None,
        }
    }

    /// Returns the wire-format label for this truncation mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Tail => "tail",
            Self::Middle => "middle",
        }
    }
}

pub(super) struct CapturedStream {
    pub(super) text: String,
    pub(super) total_bytes: u64,
    pub(super) truncated: bool,
}

/// Either an owned formatted stream or a zero-copy byte range inside an inline capture buffer.
pub(super) enum TurnStream {
    Owned(CapturedStream),
    InlineSlice {
        start: usize,
        end: usize,
        total_bytes: u64,
        truncated: bool,
    },
}

impl TurnStream {
    #[inline]
    pub(super) const fn total_bytes(&self) -> u64 {
        match self {
            Self::Owned(s) => s.total_bytes,
            Self::InlineSlice { total_bytes, .. } => *total_bytes,
        }
    }

    #[inline]
    pub(super) const fn truncated(&self) -> bool {
        match self {
            Self::Owned(s) => s.truncated,
            Self::InlineSlice { truncated, .. } => *truncated,
        }
    }

    #[inline]
    pub(super) fn write_json(&self, w: &mut crate::agent_json::JsonWriter, backing: &[u8]) {
        match self {
            Self::Owned(s) => w.write_str(&s.text),
            Self::InlineSlice { start, end, .. } => {
                w.write_bytes_lossy_str(&backing[*start..*end]);
            }
        }
    }

    pub(super) fn into_captured(self, backing: &[u8]) -> CapturedStream {
        match self {
            Self::Owned(s) => s,
            Self::InlineSlice {
                start,
                end,
                total_bytes,
                truncated,
            } => CapturedStream {
                text: bytes_slice_to_string(&backing[start..end]),
                total_bytes,
                truncated,
            },
        }
    }
}

pub(super) fn truncate_turn_stream(
    bytes: &[u8],
    max_output: usize,
    mode: TruncateMode,
) -> TurnStream {
    let total_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if bytes.len() <= max_output {
        return TurnStream::InlineSlice {
            start: 0,
            end: bytes.len(),
            total_bytes,
            truncated: false,
        };
    }
    match mode {
        TruncateMode::Head => TurnStream::InlineSlice {
            start: 0,
            end: max_output,
            total_bytes,
            truncated: true,
        },
        TruncateMode::Tail => TurnStream::InlineSlice {
            start: bytes.len().saturating_sub(max_output),
            end: bytes.len(),
            total_bytes,
            truncated: true,
        },
        TruncateMode::Middle => {
            TurnStream::Owned(truncate_in_memory_slice(bytes, max_output, mode))
        }
    }
}

pub(super) fn open_anon_capture_fd(world: &mut UnixWorld) -> Result<Fd, String> {
    world
        .create_anon_capture_fd()
        .map_err(|e| format!("failed to create capture fd: {}", e.reason()))
}

pub(super) fn open_devnull_high(world: &mut UnixWorld) -> Result<Fd, String> {
    let nfb = NulFreeBytes::new(b"/dev/null").map_err(|_| "invalid path".to_owned())?;
    let raw = world
        .open_fd(&nfb, OpenFlags::READ_ONLY, 0)
        .map_err(|e| format!("failed to open /dev/null: {}", e.reason()))?;
    if raw.as_raw() >= super::HIGH_FD_MIN {
        let _ = world.set_cloexec(raw, true);
        return Ok(raw);
    }
    let min_fd = Fd::new(super::HIGH_FD_MIN).map_err(|_| "invalid high fd".to_owned())?;
    let lifted = world
        .dup_high_cloexec(raw, min_fd)
        .map_err(|e| format!("dup_high_cloexec failed: {}", e.reason()))?;
    let _ = world.close_fd(raw);
    Ok(lifted)
}

pub(super) fn reset_capture_fd(world: &mut UnixWorld, fd: Fd) {
    let _ = world.ftruncate_fd(fd, 0);
    let _ = world.seek_fd(fd, 0, SeekWhence::Start);
}

pub(super) fn open_stdin_source(
    world: &mut UnixWorld,
    data: &str,
    cached_devnull: Option<Fd>,
) -> Result<(Fd, bool), String> {
    if data.is_empty() {
        if let Some(fd) = cached_devnull {
            return Ok((fd, false));
        }
        return open_devnull_high(world).map(|fd| (fd, true));
    }
    let fd = open_anon_capture_fd(world)?;
    super::write_all_raw(world, fd, data.as_bytes())?;
    world
        .seek_fd(fd, 0, SeekWhence::Start)
        .map_err(|e| format!("failed to rewind stdin buffer: {}", e.reason()))?;
    Ok((fd, true))
}

fn read_range(world: &mut UnixWorld, fd: Fd, offset: u64, len: usize) -> Vec<u8> {
    if len == 0 {
        return Vec::new();
    }
    let Ok(off_i64) = i64::try_from(offset) else {
        return Vec::new();
    };
    if world.seek_fd(fd, off_i64, SeekWhence::Start).is_err() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(len.min(64 * 1024));
    let mut buf = [0u8; 32768];
    while out.len() < len {
        let want = (len - out.len()).min(buf.len());
        match world.read_fd(fd, &mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    out
}

fn middle_plan(total: u64, max_output: usize) -> Option<(usize, usize, String)> {
    let total_u64 = total;
    let max_u64 = u64::try_from(max_output).unwrap_or(u64::MAX);
    if total_u64 <= max_u64 {
        return None;
    }
    let mut omitted = total_u64.saturating_sub(max_u64);
    for _ in 0..4 {
        let marker = format!("\n... [truncated {omitted} bytes] ...\n");
        if max_output <= marker.len() + 2 {
            return None;
        }
        let budget = max_output - marker.len();
        let head_len = budget / 2;
        let tail_len = budget - head_len;
        let exact_omitted = total_u64 - u64::try_from(head_len + tail_len).unwrap_or(0);
        if exact_omitted == omitted {
            return Some((head_len, tail_len, marker));
        }
        omitted = exact_omitted;
    }
    let marker = format!("\n... [truncated {omitted} bytes] ...\n");
    if max_output <= marker.len() + 2 {
        return None;
    }
    let budget = max_output - marker.len();
    let head_len = budget / 2;
    let tail_len = budget - head_len;
    let exact_omitted = total_u64 - u64::try_from(head_len + tail_len).unwrap_or(0);
    let final_marker = format!("\n... [truncated {exact_omitted} bytes] ...\n");
    if final_marker.len() > marker.len() {
        let adj_budget = max_output.checked_sub(final_marker.len())?;
        if adj_budget < 2 {
            return None;
        }
        let h = adj_budget / 2;
        let t = adj_budget - h;
        let o = total_u64 - u64::try_from(h + t).unwrap_or(0);
        let m = format!("\n... [truncated {o} bytes] ...\n");
        if h + t + m.len() <= max_output {
            return Some((h, t, m));
        }
        return None;
    }
    Some((head_len, tail_len, final_marker))
}

#[inline]
fn bytes_to_string(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

#[inline]
fn bytes_slice_to_string(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

pub(super) fn truncate_in_memory(
    mut bytes: Vec<u8>,
    max_output: usize,
    mode: TruncateMode,
) -> CapturedStream {
    let total_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if bytes.len() <= max_output {
        return CapturedStream {
            text: bytes_to_string(bytes),
            total_bytes,
            truncated: false,
        };
    }
    let text = match mode {
        TruncateMode::Head => {
            bytes.truncate(max_output);
            bytes_to_string(bytes)
        }
        TruncateMode::Tail => {
            let start = bytes.len().saturating_sub(max_output);
            bytes_slice_to_string(&bytes[start..])
        }
        TruncateMode::Middle => match middle_plan(total_bytes, max_output) {
            Some((head_len, tail_len, marker)) => {
                let tail_start = bytes.len().saturating_sub(tail_len);
                let mut combined = Vec::with_capacity(head_len + marker.len() + tail_len);
                combined.extend_from_slice(&bytes[..head_len]);
                combined.extend_from_slice(marker.as_bytes());
                combined.extend_from_slice(&bytes[tail_start..]);
                bytes_to_string(combined)
            }
            None => {
                bytes.truncate(max_output);
                bytes_to_string(bytes)
            }
        },
    };
    CapturedStream {
        text,
        total_bytes,
        truncated: true,
    }
}

pub(super) fn truncate_in_memory_slice(
    bytes: &[u8],
    max_output: usize,
    mode: TruncateMode,
) -> CapturedStream {
    let total_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if bytes.len() <= max_output {
        return CapturedStream {
            text: bytes_slice_to_string(bytes),
            total_bytes,
            truncated: false,
        };
    }
    let text = match mode {
        TruncateMode::Head => bytes_slice_to_string(&bytes[..max_output]),
        TruncateMode::Tail => {
            let start = bytes.len().saturating_sub(max_output);
            bytes_slice_to_string(&bytes[start..])
        }
        TruncateMode::Middle => match middle_plan(total_bytes, max_output) {
            Some((head_len, tail_len, marker)) => {
                let tail_start = bytes.len().saturating_sub(tail_len);
                let mut combined = Vec::with_capacity(head_len + marker.len() + tail_len);
                combined.extend_from_slice(&bytes[..head_len]);
                combined.extend_from_slice(marker.as_bytes());
                combined.extend_from_slice(&bytes[tail_start..]);
                bytes_to_string(combined)
            }
            None => bytes_slice_to_string(&bytes[..max_output]),
        },
    };
    CapturedStream {
        text,
        total_bytes,
        truncated: true,
    }
}

pub(super) fn read_captured_fd(
    world: &mut UnixWorld,
    fd: Fd,
    max_output: usize,
    mode: TruncateMode,
) -> CapturedStream {
    let total_bytes = world.seek_fd(fd, 0, SeekWhence::End).unwrap_or(0);
    let max_u64 = u64::try_from(max_output).unwrap_or(u64::MAX);
    if total_bytes <= max_u64 {
        let len = usize::try_from(total_bytes).unwrap_or(max_output);
        let bytes = read_range(world, fd, 0, len);
        return CapturedStream {
            text: bytes_to_string(bytes),
            total_bytes,
            truncated: false,
        };
    }

    let out = match mode {
        TruncateMode::Head => read_range(world, fd, 0, max_output),
        TruncateMode::Tail => {
            let start = total_bytes.saturating_sub(max_u64);
            read_range(world, fd, start, max_output)
        }
        TruncateMode::Middle => match middle_plan(total_bytes, max_output) {
            Some((head_len, tail_len, marker)) => {
                let mut combined = Vec::with_capacity(head_len + marker.len() + tail_len);
                combined.extend_from_slice(&read_range(world, fd, 0, head_len));
                combined.extend_from_slice(marker.as_bytes());
                let tail_start = total_bytes.saturating_sub(u64::try_from(tail_len).unwrap_or(0));
                combined.extend_from_slice(&read_range(world, fd, tail_start, tail_len));
                combined
            }
            None => read_range(world, fd, 0, max_output),
        },
    };
    CapturedStream {
        text: bytes_to_string(out),
        total_bytes,
        truncated: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_and_middle_truncation_respect_bounds() {
        let mut world = UnixWorld::new();
        let fd = open_anon_capture_fd(&mut world).expect("anon fd");
        let payload = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        super::super::write_all_raw(&mut world, fd, payload.as_bytes()).expect("write");

        let head = read_captured_fd(&mut world, fd, 10, TruncateMode::Head);
        assert!(head.truncated);
        assert_eq!(head.total_bytes, payload.len() as u64);
        assert_eq!(head.text, "abcdefghij");

        let tail = read_captured_fd(&mut world, fd, 10, TruncateMode::Tail);
        assert!(tail.truncated);
        assert_eq!(tail.total_bytes, payload.len() as u64);
        assert_eq!(tail.text, "0123456789");

        let mid = read_captured_fd(&mut world, fd, 50, TruncateMode::Middle);
        assert!(mid.truncated);
        assert_eq!(mid.total_bytes, payload.len() as u64);
        assert!(
            mid.text.len() <= 50,
            "got len {}: {:?}",
            mid.text.len(),
            mid.text
        );
        assert!(mid.text.contains("... [truncated "));
        assert!(mid.text.starts_with("abc"));
        assert!(mid.text.ends_with("789"));

        let small_mid = read_captured_fd(&mut world, fd, 10, TruncateMode::Middle);
        assert!(small_mid.truncated);
        assert_eq!(small_mid.text, "abcdefghij");

        let full = read_captured_fd(&mut world, fd, 1024, TruncateMode::Middle);
        assert!(!full.truncated);
        assert_eq!(full.text, payload);

        let _ = world.close_fd(fd);
    }

    #[test]
    fn inline_truncation_covers_modes_and_invalid_utf8() {
        let payload = b"abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

        let full_v = truncate_in_memory(payload.to_vec(), 256, TruncateMode::Middle);
        assert!(!full_v.truncated);
        assert_eq!(full_v.text.as_bytes(), payload);

        let head_v = truncate_in_memory(payload.to_vec(), 10, TruncateMode::Head);
        assert!(head_v.truncated);
        assert_eq!(head_v.text, "abcdefghij");

        let tail_v = truncate_in_memory(payload.to_vec(), 10, TruncateMode::Tail);
        assert!(tail_v.truncated);
        assert_eq!(tail_v.text, "0123456789");

        let mid_v = truncate_in_memory(payload.to_vec(), 50, TruncateMode::Middle);
        assert!(mid_v.truncated);
        assert!(mid_v.text.len() <= 50 && mid_v.text.contains("... [truncated "));

        let tiny_v = truncate_in_memory(payload.to_vec(), 8, TruncateMode::Middle);
        assert!(tiny_v.truncated);
        assert_eq!(tiny_v.text, "abcdefgh");

        let full_s = truncate_in_memory_slice(payload, 256, TruncateMode::Head);
        assert!(!full_s.truncated);
        assert_eq!(full_s.text.as_bytes(), payload);

        let head_s = truncate_in_memory_slice(payload, 6, TruncateMode::Head);
        assert!(head_s.truncated);
        assert_eq!(head_s.text, "abcdef");

        let tail_s = truncate_in_memory_slice(payload, 6, TruncateMode::Tail);
        assert!(tail_s.truncated);
        assert_eq!(tail_s.text, "456789");

        let mid_s = truncate_in_memory_slice(payload, 50, TruncateMode::Middle);
        assert!(mid_s.truncated);
        assert!(mid_s.text.len() <= 50 && mid_s.text.contains("... [truncated "));

        let tiny_s = truncate_in_memory_slice(payload, 8, TruncateMode::Middle);
        assert!(tiny_s.truncated);
        assert_eq!(tiny_s.text, "abcdefgh");

        let bad = vec![0xff, b'a', b'b'];
        assert_eq!(
            truncate_in_memory(bad.clone(), 10, TruncateMode::Head).text,
            "\u{fffd}ab"
        );
        assert_eq!(
            truncate_in_memory_slice(&bad, 10, TruncateMode::Head).text,
            "\u{fffd}ab"
        );
    }
}
