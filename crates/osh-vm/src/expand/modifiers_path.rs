//! Path-manipulation helpers for Zsh history modifiers (`:h`, `:t`, `:r`, `:e`, `:a`, `:A`, `:P`).

use osh_core::SmallBytes;

pub(super) fn path_head(s: SmallBytes) -> SmallBytes {
    let trimmed = trim_trailing_slashes(s.as_bytes());
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(0) => SmallBytes::from("/"),
        Some(pos) => s.slice(0..pos),
        None => SmallBytes::from("."),
    }
}

pub(super) fn path_head_n(s: SmallBytes, count: u32) -> SmallBytes {
    let bytes = trim_trailing_slashes(s.as_bytes());
    if bytes.is_empty() {
        return s;
    }
    let keep = count as usize;
    if keep == 0 {
        return SmallBytes::empty();
    }
    let spans = component_spans(bytes);
    let is_abs = bytes[0] == b'/';
    if is_abs {
        if keep == 1 {
            return SmallBytes::from("/");
        }
        let comp_keep = keep - 1;
        if comp_keep >= spans.len() {
            return SmallBytes::from_slice(bytes);
        }
        let (_, end) = spans[comp_keep - 1];
        SmallBytes::from_slice(&bytes[..end])
    } else {
        if keep >= spans.len() {
            return SmallBytes::from_slice(bytes);
        }
        let (_, end) = spans[keep - 1];
        SmallBytes::from_slice(&bytes[..end])
    }
}

pub(super) fn path_tail(s: SmallBytes) -> SmallBytes {
    let trimmed = trim_trailing_slashes(s.as_bytes());
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(pos) => SmallBytes::from_slice(&trimmed[pos + 1..]),
        None => SmallBytes::from_slice(trimmed),
    }
}

pub(super) fn path_tail_n(s: SmallBytes, count: u32) -> SmallBytes {
    let bytes = trim_trailing_slashes(s.as_bytes());
    if bytes.is_empty() {
        return s;
    }
    let keep = count as usize;
    if keep == 0 {
        return SmallBytes::empty();
    }
    let spans = component_spans(bytes);
    let is_abs = bytes[0] == b'/';
    if keep >= spans.len() + usize::from(is_abs) || (keep > spans.len() && is_abs) {
        return SmallBytes::from_slice(bytes);
    }
    if spans.is_empty() {
        return SmallBytes::from_slice(bytes);
    }
    let start_idx = spans.len().saturating_sub(keep);
    let (start, _) = spans[start_idx];
    SmallBytes::from_slice(&bytes[start..])
}

/// Returns `(start, end)` byte spans of non-empty path components, treating runs of `/` as one separator.
fn component_spans(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b'/' {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'/' {
            i += 1;
        }
        if i > start {
            spans.push((start, i));
        }
    }
    spans
}

pub(super) fn path_root(s: SmallBytes) -> SmallBytes {
    let bytes = s.as_bytes();
    let slash_pos = bytes.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
    if let Some(rel_dot) = bytes[slash_pos..].iter().rposition(|&b| b == b'.')
        && rel_dot > 0
    {
        return s.slice(0..slash_pos + rel_dot);
    }
    s
}

pub(super) fn path_ext(s: SmallBytes) -> SmallBytes {
    let bytes = s.as_bytes();
    let slash_pos = bytes.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
    if let Some(rel_dot) = bytes[slash_pos..].iter().rposition(|&b| b == b'.')
        && rel_dot > 0
    {
        return s.slice(slash_pos + rel_dot + 1..bytes.len());
    }
    SmallBytes::empty()
}

fn trim_trailing_slashes(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    &bytes[..end]
}

pub(super) fn make_absolute(cwd: &[u8], path: &[u8]) -> SmallBytes {
    if path.is_empty() {
        return SmallBytes::empty();
    }
    let full = if path.starts_with(b"/") {
        path.to_vec()
    } else {
        let mut v = cwd.to_vec();
        if !v.ends_with(b"/") {
            v.push(b'/');
        }
        v.extend_from_slice(path);
        v
    };
    let mut comps: Vec<&[u8]> = Vec::new();
    for seg in full.split(|&b| b == b'/') {
        match seg {
            b"" | b"." => {}
            b".." => {
                comps.pop();
            }
            other => comps.push(other),
        }
    }
    let mut out = Vec::new();
    if comps.is_empty() {
        out.push(b'/');
    } else {
        for c in comps {
            out.push(b'/');
            out.extend_from_slice(c);
        }
    }
    SmallBytes::from(out)
}

pub(super) fn make_realpath(cwd: &[u8], path: &[u8]) -> SmallBytes {
    if path.is_empty() {
        return SmallBytes::empty();
    }
    let abs = make_absolute(cwd, path);
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        use std::path::Path;

        let abs_path = Path::new(OsStr::from_bytes(abs.as_bytes()));
        if let Ok(canon) = std::fs::canonicalize(abs_path) {
            return SmallBytes::from(canon.into_os_string().into_vec());
        }
        let mut tail = Vec::new();
        let mut cur = abs_path;
        while let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) {
            tail.push(name);
            cur = parent;
            if cur == Path::new("/") {
                break;
            }
            if let Ok(mut canon) = std::fs::canonicalize(cur) {
                for seg in tail.into_iter().rev() {
                    canon.push(seg);
                }
                return SmallBytes::from(canon.into_os_string().into_vec());
            }
        }
    }
    abs
}

pub(super) fn make_physical_realpath(cwd: &[u8], path: &[u8]) -> SmallBytes {
    if path.is_empty() {
        return SmallBytes::empty();
    }
    #[cfg(unix)]
    {
        use std::collections::VecDeque;
        use std::ffi::OsStr;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        use std::path::PathBuf;

        let mut resolved: Vec<Vec<u8>> = Vec::new();
        let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
        if path.starts_with(b"/") {
            for seg in path.split(|&b| b == b'/') {
                if !seg.is_empty() {
                    queue.push_back(seg.to_vec());
                }
            }
        } else {
            let base = std::fs::canonicalize(OsStr::from_bytes(cwd))
                .map(|p| p.into_os_string().into_vec())
                .unwrap_or_else(|_| cwd.to_vec());
            for seg in base.split(|&b| b == b'/') {
                if !seg.is_empty() {
                    resolved.push(seg.to_vec());
                }
            }
            for seg in path.split(|&b| b == b'/') {
                if !seg.is_empty() {
                    queue.push_back(seg.to_vec());
                }
            }
        }

        let build_path = |comps: &[Vec<u8>]| -> PathBuf {
            let mut buf = Vec::new();
            if comps.is_empty() {
                buf.push(b'/');
            } else {
                for c in comps {
                    buf.push(b'/');
                    buf.extend_from_slice(c);
                }
            }
            PathBuf::from(OsStr::from_bytes(&buf))
        };

        while let Some(seg) = queue.pop_front() {
            if seg == b"." {
                continue;
            }
            if seg == b".." {
                resolved.pop();
                continue;
            }
            let saved_resolved = resolved.clone();
            let mut cur_resolved = resolved.clone();
            let mut sub_queue: VecDeque<Vec<u8>> = VecDeque::new();
            sub_queue.push_back(seg.clone());
            let mut links = 0usize;
            let mut looped = false;

            while let Some(sub) = sub_queue.pop_front() {
                if sub == b"." {
                    continue;
                }
                if sub == b".." {
                    cur_resolved.pop();
                    continue;
                }
                cur_resolved.push(sub);
                let cand = build_path(&cur_resolved);
                if let Ok(target) = std::fs::read_link(&cand) {
                    links += 1;
                    if links > 40 {
                        looped = true;
                        break;
                    }
                    cur_resolved.pop();
                    let tbytes = target.into_os_string().into_vec();
                    if tbytes.starts_with(b"/") {
                        cur_resolved.clear();
                    }
                    let tsegs: Vec<Vec<u8>> = tbytes
                        .split(|&b| b == b'/')
                        .filter(|s| !s.is_empty())
                        .map(<[u8]>::to_vec)
                        .collect();
                    for ts in tsegs.into_iter().rev() {
                        sub_queue.push_front(ts);
                    }
                }
            }

            if looped {
                resolved = saved_resolved;
                resolved.push(seg);
            } else {
                resolved = cur_resolved;
            }
        }

        let mut out = Vec::new();
        if resolved.is_empty() {
            out.push(b'/');
        } else {
            for c in resolved {
                out.push(b'/');
                out.extend_from_slice(&c);
            }
        }
        SmallBytes::from(out)
    }
    #[cfg(not(unix))]
    make_absolute(cwd, path)
}
