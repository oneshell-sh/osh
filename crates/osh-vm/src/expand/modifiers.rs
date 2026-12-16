//! Zsh history-style trailing parameter modifiers (`:h`, `:t`, `:r`, `:e`, `:l`, `:u`, `:q`, `:Q`, `:s/.../.../`).

use std::cmp::Ordering;

use osh_core::SmallBytes;
use osh_hir::{HirUnit, ReplaceMode, ZshModifier};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::zsh_flags::{
    ParamVal, to_lower_bytes, to_upper_bytes, zsh_quote_single, zsh_unquote,
};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Applies Zsh history-style trailing modifiers in order.
pub(crate) fn apply_zsh_modifiers<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    mut val: ParamVal,
    modifiers: &[ZshModifier],
) -> Result<ParamVal, VmError> {
    for modifier in modifiers {
        val = match modifier {
            ZshModifier::Head => val.map_strings(path_head),
            ZshModifier::Tail => val.map_strings(path_tail),
            ZshModifier::Root => val.map_strings(path_root),
            ZshModifier::Extension => val.map_strings(path_ext),
            ZshModifier::Lower => val.map_strings(to_lower_bytes),
            ZshModifier::Upper => val.map_strings(to_upper_bytes),
            ZshModifier::Quote => val.map_strings(|s| zsh_quote_single(s.as_bytes())),
            ZshModifier::Unquote => val.map_strings(|s| zsh_unquote(s.as_bytes())),
            ZshModifier::Absolute => {
                let cwd = ctx
                    .world
                    .getcwd()
                    .map(|c| c.as_bytes().to_vec())
                    .unwrap_or_else(|_| b"/".to_vec());
                val.map_strings(|s| make_absolute(&cwd, s.as_bytes()))
            }
            ZshModifier::Realpath => {
                let cwd = ctx
                    .world
                    .getcwd()
                    .map(|c| c.as_bytes().to_vec())
                    .unwrap_or_else(|_| b"/".to_vec());
                val.map_strings(|s| make_realpath(&cwd, s.as_bytes()))
            }
            ZshModifier::Substitute {
                pattern,
                replacement,
                global,
            } => {
                let pat_bytes = expand_word_scalar(ctx, unit, *pattern)?;
                let rep_bytes = expand_word_scalar(ctx, unit, *replacement)?;
                let pat = compile_pattern_bytes(pat_bytes.as_bytes(), PatternOpts::default());
                let mode = if *global {
                    ReplaceMode::All
                } else {
                    ReplaceMode::First
                };
                val.map_strings(|s| pat.replace(s.as_bytes(), rep_bytes.as_bytes(), mode))
            }
        };
    }
    Ok(val)
}

pub(crate) fn natural_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let mut ia = 0;
    let mut ib = 0;
    while ia < a.len() && ib < b.len() {
        if a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            let sa = ia;
            while ia < a.len() && a[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < b.len() && b[ib].is_ascii_digit() {
                ib += 1;
            }
            let na = std::str::from_utf8(&a[sa..ia])
                .ok()
                .and_then(|s| s.parse::<u128>().ok())
                .unwrap_or(0);
            let nb = std::str::from_utf8(&b[sb..ib])
                .ok()
                .and_then(|s| s.parse::<u128>().ok())
                .unwrap_or(0);
            let ord = na.cmp(&nb);
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = a[ia].cmp(&b[ib]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }
    a.len().cmp(&b.len())
}

fn path_head(s: SmallBytes) -> SmallBytes {
    let trimmed = trim_trailing_slashes(s.as_bytes());
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(0) => SmallBytes::from("/"),
        Some(pos) => s.slice(0..pos),
        None => SmallBytes::from("."),
    }
}

fn path_tail(s: SmallBytes) -> SmallBytes {
    let trimmed = trim_trailing_slashes(s.as_bytes());
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(pos) => SmallBytes::from_slice(&trimmed[pos + 1..]),
        None => SmallBytes::from_slice(trimmed),
    }
}

fn path_root(s: SmallBytes) -> SmallBytes {
    let bytes = s.as_bytes();
    let slash_pos = bytes.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
    if let Some(rel_dot) = bytes[slash_pos..].iter().rposition(|&b| b == b'.')
        && rel_dot > 0
    {
        return s.slice(0..slash_pos + rel_dot);
    }
    s
}

fn path_ext(s: SmallBytes) -> SmallBytes {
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

fn make_absolute(cwd: &[u8], path: &[u8]) -> SmallBytes {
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

fn make_realpath(cwd: &[u8], path: &[u8]) -> SmallBytes {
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

pub(super) fn apply_case_mod(s: SmallBytes, mode: osh_hir::CaseMode) -> SmallBytes {
    let mut bytes = s.as_bytes().to_vec();
    match mode {
        osh_hir::CaseMode::UpperFirst => {
            if let Some(first) = bytes.first_mut() {
                first.make_ascii_uppercase();
            }
        }
        osh_hir::CaseMode::UpperAll => bytes.make_ascii_uppercase(),
        osh_hir::CaseMode::LowerFirst => {
            if let Some(first) = bytes.first_mut() {
                first.make_ascii_lowercase();
            }
        }
        osh_hir::CaseMode::LowerAll => bytes.make_ascii_lowercase(),
        osh_hir::CaseMode::ToggleFirst => {
            if let Some(first) = bytes.first_mut() {
                toggle_ascii_case(first);
            }
        }
        osh_hir::CaseMode::ToggleAll => {
            for b in &mut bytes {
                toggle_ascii_case(b);
            }
        }
    }
    SmallBytes::from(bytes)
}

fn toggle_ascii_case(b: &mut u8) {
    if b.is_ascii_lowercase() {
        b.make_ascii_uppercase();
    } else if b.is_ascii_uppercase() {
        b.make_ascii_lowercase();
    }
}
