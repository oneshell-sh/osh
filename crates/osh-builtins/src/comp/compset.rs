//! `compset` builtin (`zsh/complete`): modifies `$PREFIX`, `$SUFFIX`, `$IPREFIX`,
//! `$ISUFFIX`, `$QIPREFIX`, `$QISUFFIX`, `$words`, and `$CURRENT` inside a completion widget.

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{Pattern, PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::{
    read_comp_array, read_comp_int, read_comp_scalar, set_comp_array, set_comp_int, set_comp_scalar,
};

/// `compset -p num | -P [num] pat | -s num | -S [num] pat | -n [idx] [str] | -N [beg] [end] | -q | -x`
pub(crate) fn builtin_compset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let active = state.comp.as_deref().is_some_and(|c| c.session.active);
    if !active {
        return Ok(ExitStatus::FAILURE);
    }
    let Some(flag) = args.first().map(SmallBytes::as_bytes) else {
        return Ok(ExitStatus::FAILURE);
    };
    let rest = &args[1..];
    let ok = match flag {
        b"-p" => compset_p_num(rest, state),
        b"-s" => compset_s_num(rest, state),
        b"-P" => compset_pat_prefix(rest, state),
        b"-S" => compset_pat_suffix(rest, state),
        b"-n" => compset_narrow_begin(rest, state),
        b"-N" => compset_narrow_range(rest, state),
        b"-q" => compset_unquote(state),
        _ => false,
    };
    Ok(if ok {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

/// `compset -p <num>`: moves `<num>` UTF-8 characters from `$PREFIX` to `$IPREFIX`.
/// Fails (returns `false`) without modifying variables if `$PREFIX` has fewer than `<num>` chars.
fn compset_p_num(rest: &[SmallBytes], state: &mut ShellState) -> bool {
    let Some(num_arg) = rest.first() else {
        return false;
    };
    let Ok(n) = std::str::from_utf8(num_arg.as_bytes())
        .unwrap_or("")
        .trim()
        .parse::<usize>()
    else {
        return false;
    };
    let prefix = read_comp_scalar(state, b"PREFIX");
    let pre_str = String::from_utf8_lossy(prefix.as_bytes());
    let char_count = pre_str.chars().count();
    if n > char_count {
        return false;
    }
    let split_byte = pre_str
        .char_indices()
        .nth(n)
        .map_or(pre_str.len(), |(idx, _)| idx);
    let moved = &pre_str.as_bytes()[..split_byte];
    let remaining = &pre_str.as_bytes()[split_byte..];

    let mut iprefix = read_comp_scalar(state, b"IPREFIX").as_bytes().to_vec();
    iprefix.extend_from_slice(moved);
    set_comp_scalar(state, b"IPREFIX", SmallBytes::from(iprefix));
    set_comp_scalar(state, b"PREFIX", SmallBytes::from_slice(remaining));
    true
}

/// `compset -s <num>`: moves `<num>` UTF-8 characters from end of `$SUFFIX` to start of `$ISUFFIX`.
/// Fails without modifying variables if `$SUFFIX` has fewer than `<num>` chars.
fn compset_s_num(rest: &[SmallBytes], state: &mut ShellState) -> bool {
    let Some(num_arg) = rest.first() else {
        return false;
    };
    let Ok(n) = std::str::from_utf8(num_arg.as_bytes())
        .unwrap_or("")
        .trim()
        .parse::<usize>()
    else {
        return false;
    };
    let suffix = read_comp_scalar(state, b"SUFFIX");
    let suf_str = String::from_utf8_lossy(suffix.as_bytes());
    let char_count = suf_str.chars().count();
    if n > char_count {
        return false;
    }
    let keep_chars = char_count - n;
    let split_byte = suf_str
        .char_indices()
        .nth(keep_chars)
        .map_or(suf_str.len(), |(idx, _)| idx);
    let remaining = &suf_str.as_bytes()[..split_byte];
    let moved = &suf_str.as_bytes()[split_byte..];

    let old_isuf = read_comp_scalar(state, b"ISUFFIX");
    let mut isuffix = Vec::with_capacity(moved.len() + old_isuf.len());
    isuffix.extend_from_slice(moved);
    isuffix.extend_from_slice(old_isuf.as_bytes());
    set_comp_scalar(state, b"ISUFFIX", SmallBytes::from(isuffix));
    set_comp_scalar(state, b"SUFFIX", SmallBytes::from_slice(remaining));
    true
}

/// `compset -P [num] <pattern>`: matches `<pattern>` at start of `$PREFIX` and moves it to `$IPREFIX`.
fn compset_pat_prefix(rest: &[SmallBytes], state: &mut ShellState) -> bool {
    let (count, pat_bytes) = match rest {
        [pat] => (None, pat.as_bytes()),
        [num_arg, pat] => {
            let n = std::str::from_utf8(num_arg.as_bytes())
                .ok()
                .and_then(|s| s.parse::<usize>().ok());
            (n, pat.as_bytes())
        }
        _ => return false,
    };
    let prefix = read_comp_scalar(state, b"PREFIX");
    let pre_bytes = prefix.as_bytes();
    let opts = PatternOpts {
        extended_glob: true,
        ..PatternOpts::default()
    };
    let pat = compile_pattern_bytes(pat_bytes, opts);

    let matched_end = if let Some(n) = count {
        // Match `n` non-overlapping occurrences from the start (shortest each).
        let mut pos = 0usize;
        for _ in 0..n {
            let slice = &pre_bytes[pos..];
            let Some(m_len) = longest_or_shortest_prefix_match(&pat, slice, false) else {
                return false;
            };
            pos += m_len;
        }
        pos
    } else {
        let Some(m_len) = longest_or_shortest_prefix_match(&pat, pre_bytes, true) else {
            return false;
        };
        m_len
    };

    let mut iprefix = read_comp_scalar(state, b"IPREFIX").as_bytes().to_vec();
    iprefix.extend_from_slice(&pre_bytes[..matched_end]);
    set_comp_scalar(state, b"IPREFIX", SmallBytes::from(iprefix));
    set_comp_scalar(
        state,
        b"PREFIX",
        SmallBytes::from_slice(&pre_bytes[matched_end..]),
    );
    true
}

/// `compset -S [num] <pattern>`: matches `<pattern>` at end of `$SUFFIX` and moves it to `$ISUFFIX`.
fn compset_pat_suffix(rest: &[SmallBytes], state: &mut ShellState) -> bool {
    let (count, pat_bytes) = match rest {
        [pat] => (None, pat.as_bytes()),
        [num_arg, pat] => {
            let n = std::str::from_utf8(num_arg.as_bytes())
                .ok()
                .and_then(|s| s.parse::<usize>().ok());
            (n, pat.as_bytes())
        }
        _ => return false,
    };
    let suffix = read_comp_scalar(state, b"SUFFIX");
    let suf_bytes = suffix.as_bytes();
    let opts = PatternOpts {
        extended_glob: true,
        ..PatternOpts::default()
    };
    let pat = compile_pattern_bytes(pat_bytes, opts);

    let split_pos = if let Some(n) = count {
        let mut end = suf_bytes.len();
        for _ in 0..n {
            let slice = &suf_bytes[..end];
            let Some(start) = suffix_match_start(&pat, slice, false) else {
                return false;
            };
            end = start;
        }
        end
    } else {
        let Some(start) = suffix_match_start(&pat, suf_bytes, true) else {
            return false;
        };
        start
    };

    let old_isuf = read_comp_scalar(state, b"ISUFFIX");
    let mut isuffix = Vec::with_capacity((suf_bytes.len() - split_pos) + old_isuf.len());
    isuffix.extend_from_slice(&suf_bytes[split_pos..]);
    isuffix.extend_from_slice(old_isuf.as_bytes());
    set_comp_scalar(state, b"ISUFFIX", SmallBytes::from(isuffix));
    set_comp_scalar(
        state,
        b"SUFFIX",
        SmallBytes::from_slice(&suf_bytes[..split_pos]),
    );
    true
}

fn longest_or_shortest_prefix_match(pat: &Pattern, text: &[u8], longest: bool) -> Option<usize> {
    if longest {
        for end in (0..=text.len()).rev() {
            if pat.is_match(&text[..end]) {
                return Some(end);
            }
        }
    } else {
        for end in 0..=text.len() {
            if pat.is_match(&text[..end]) {
                return Some(end);
            }
        }
    }
    None
}

fn suffix_match_start(pat: &Pattern, text: &[u8], longest: bool) -> Option<usize> {
    if longest {
        for start in 0..=text.len() {
            if pat.is_match(&text[start..]) {
                return Some(start);
            }
        }
    } else {
        for start in (0..=text.len()).rev() {
            if pat.is_match(&text[start..]) {
                return Some(start);
            }
        }
    }
    None
}

/// `compset -n <idx> [str]`: shifts `$words` so element `<idx>` becomes index 1.
fn compset_narrow_begin(rest: &[SmallBytes], state: &mut ShellState) -> bool {
    let words = read_comp_array(state, b"words");
    let current = read_comp_int(state, b"CURRENT").max(1) as usize;
    let idx: isize = rest
        .first()
        .and_then(|s| std::str::from_utf8(s.as_bytes()).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let target = if idx < 0 {
        words.len().saturating_add_signed(idx + 1)
    } else {
        idx as usize
    };
    if target == 0 || target > current || target > words.len() {
        return false;
    }
    let shifted = words[target - 1..].to_vec();
    set_comp_array(state, b"words", shifted);
    set_comp_int(state, b"CURRENT", (current - target + 1) as i64);
    true
}

/// `compset -N <beg> [end]`: restricts `$words` to `[beg..=end]`.
fn compset_narrow_range(rest: &[SmallBytes], state: &mut ShellState) -> bool {
    let words = read_comp_array(state, b"words");
    let current = read_comp_int(state, b"CURRENT").max(1) as usize;
    let beg = rest
        .first()
        .and_then(|s| std::str::from_utf8(s.as_bytes()).ok())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let end = rest
        .get(1)
        .and_then(|s| std::str::from_utf8(s.as_bytes()).ok())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(words.len());
    if beg == 0 || beg > current || end < current || end > words.len() {
        return false;
    }
    set_comp_array(state, b"words", words[beg - 1..end].to_vec());
    set_comp_int(state, b"CURRENT", (current - beg + 1) as i64);
    true
}

/// `compset -q`: strips one level of shell quoting inside `$PREFIX`/`$SUFFIX`.
fn compset_unquote(state: &mut ShellState) -> bool {
    let pre = read_comp_scalar(state, b"PREFIX");
    let suf = read_comp_scalar(state, b"SUFFIX");
    if pre.is_empty() && suf.is_empty() {
        return false;
    }
    // Unescape backslashes in unquoted prefix/suffix if present.
    let mut new_pre = Vec::with_capacity(pre.len());
    let mut i = 0;
    let pb = pre.as_bytes();
    while i < pb.len() {
        if pb[i] == b'\\' && i + 1 < pb.len() {
            new_pre.push(pb[i + 1]);
            i += 2;
        } else {
            new_pre.push(pb[i]);
            i += 1;
        }
    }
    let sym_p = state.intern(b"PREFIX");
    let policy = std::sync::Arc::clone(&state.policy);
    let _ = state.scopes.set_var(
        sym_p,
        Value::Scalar(SmallBytes::from(new_pre)),
        AssignScope::Default,
        &policy,
    );
    true
}
