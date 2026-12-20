//! Bash-specific pathname globbing helpers (`GLOBIGNORE`, `GLOBSORT`, `failglob`, slash-in-bracket).

use osh_core::{DialectId, NoMatchPolicy, SmallBytes};
use osh_pattern::{
    Pattern, PatternCompileFlags, PatternEnv, PatternOpts, compile_pattern_bytes_full,
    escape_pattern_bytes,
};
use osh_state::ShellState;

use super::{Segment, concat_segments_literal, field_pattern, has_glob_meta};
use crate::error::VmError;

pub(super) fn finish_nomatch(
    dialect: DialectId,
    nomatch: NoMatchPolicy,
    csh_tracker: Option<&mut super::CshNullGlobTracker>,
    field: &[Segment],
    pat_buf: &[u8],
    out: &mut Vec<SmallBytes>,
) -> Result<(), VmError> {
    if let Some(tr) = csh_tracker
        && tr.active
    {
        tr.any_nomatch = true;
        return Ok(());
    }
    match nomatch {
        NoMatchPolicy::KeepLiteral => {
            out.push(concat_segments_literal(field));
            Ok(())
        }
        NoMatchPolicy::NullGlob => Ok(()),
        NoMatchPolicy::Error => {
            let prefix = if dialect == DialectId::Bash {
                "no match"
            } else {
                "no matches found"
            };
            Err(VmError::Runtime(format!(
                "{prefix}: {}",
                String::from_utf8_lossy(pat_buf)
            )))
        }
    }
}

pub(super) fn parse_bash_globsort(state: &ShellState) -> Option<(u8, bool)> {
    let sym = state.interner.lookup(b"GLOBSORT")?;
    let slot = state.scopes.get(sym, state.policy.scope_mode)?;
    let val = slot.value.as_ref()?.to_scalar_bytes(b' ');
    let bytes = val.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let (reverse, key) = match bytes[0] {
        b'-' => (true, &bytes[1..]),
        b'+' => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    match key {
        b"name" => Some((b'n', reverse)),
        b"size" => Some((b'L', reverse)),
        b"mtime" => Some((b'm', reverse)),
        b"atime" => Some((b'a', reverse)),
        b"ctime" => Some((b'c', reverse)),
        b"nosort" => Some((b'N', false)),
        _ => None,
    }
}

pub(super) fn compile_globignore(
    raw: &[u8],
    pat_opts: PatternOpts,
    multibyte: bool,
) -> Vec<Pattern> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut paren_depth = 0usize;
    let mut in_bracket = false;
    let mut bracket_start = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if b == b'\\' {
            i = (i + 2).min(raw.len());
            continue;
        }
        if in_bracket {
            if b == b'[' && matches!(raw.get(i + 1), Some(b':' | b'.' | b'=')) {
                let kind = raw[i + 1];
                let mut j = i + 2;
                while j < raw.len() {
                    if kind != b'.' && raw[j] == b']' {
                        break;
                    }
                    if raw[j] == kind && raw.get(j + 1) == Some(&b']') {
                        i = j + 2;
                        break;
                    }
                    j += 1;
                }
                if j < raw.len() && raw[j] == kind && raw.get(j + 1) == Some(&b']') {
                    continue;
                }
            }
            if b == b']' && i > bracket_start {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_bracket = true;
                i += 1;
                if raw.get(i).is_some_and(|&c| c == b'^' || c == b'!') {
                    i += 1;
                }
                bracket_start = i;
                continue;
            }
            b'(' if pat_opts.ksh_glob && paren_depth > 0 => paren_depth += 1,
            b'?' | b'*' | b'+' | b'@' | b'!'
                if pat_opts.ksh_glob && raw.get(i + 1) == Some(&b'(') =>
            {
                paren_depth += 1;
                i += 2;
                continue;
            }
            b')' if paren_depth > 0 => paren_depth -= 1,
            b':' if paren_depth == 0 => {
                if i > start {
                    out.push(compile_ignore_pat(&raw[start..i], pat_opts, multibyte));
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < raw.len() {
        out.push(compile_ignore_pat(&raw[start..], pat_opts, multibyte));
    }
    out
}

fn compile_ignore_pat(pat: &[u8], pat_opts: PatternOpts, multibyte: bool) -> Pattern {
    compile_pattern_bytes_full(
        pat,
        pat_opts,
        PatternEnv::default(),
        PatternCompileFlags {
            disabled_mask: 0,
            pathname: true,
        },
    )
    .with_multibyte(multibyte)
    .with_period(true)
    .with_pathname(true)
}

pub(super) fn has_glob_meta_field(state: &ShellState, field: &[Segment]) -> bool {
    if state.policy.dialect != DialectId::Bash {
        return has_glob_meta(state, &field_pattern(field));
    }
    let mut pat = Vec::new();
    let mut eligible = Vec::new();
    for seg in field {
        if seg.glob_eligible {
            for &b in seg.bytes.as_bytes() {
                pat.push(b);
                eligible.push(true);
            }
        } else {
            escape_pattern_bytes(seg.bytes.as_bytes(), &mut pat);
            eligible.resize(pat.len(), false);
        }
    }
    let ksh_glob = state.syntax.ksh_glob;
    let mut i = 0usize;
    while i < pat.len() {
        if !eligible[i] {
            i += 1;
            continue;
        }
        let b = pat[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if matches!(b, b'*' | b'?') {
            return true;
        }
        if b == b'[' {
            let mut j = i + 1;
            while j < pat.len() {
                if eligible[j] && pat[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if eligible[j] && pat[j] == b'/' {
                    break;
                }
                if pat[j] == b']' {
                    return true;
                }
                j += 1;
            }
        }
        if ksh_glob
            && matches!(b, b'@' | b'+' | b'!')
            && pat.get(i + 1) == Some(&b'(')
            && eligible.get(i + 1) == Some(&true)
        {
            return true;
        }
        i += 1;
    }
    false
}
