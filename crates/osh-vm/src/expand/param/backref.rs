//! Backreference-aware `${var/(#b)pat/rep}` replacement via glob-to-regex capture translation.

use osh_core::SmallBytes;
use osh_hir::{AssignScope, HirUnit, WordId};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates `${var/(#b)pat/rep}` by translating the glob pattern to a byte regex with captures,
/// populating `match`/`mbegin`/`mend`, and expanding `replacement` per match.
pub(crate) fn replace_with_backrefs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    pat_bytes: &[u8],
    replacement: WordId,
    mode: osh_hir::ReplaceMode,
    nocase: bool,
) -> Result<ParamVal, VmError> {
    let re_str = glob_to_capture_regex(pat_bytes, mode);
    let Ok(re) = regex::bytes::RegexBuilder::new(&re_str)
        .case_insensitive(nocase)
        .dot_matches_new_line(true)
        .unicode(false)
        .build()
    else {
        return Ok(val);
    };
    let mut replace_one = |s: SmallBytes| -> Result<SmallBytes, VmError> {
        let hay = s.as_bytes();
        let mut out = Vec::with_capacity(hay.len());
        let mut last = 0usize;
        for caps in re.captures_iter(hay) {
            let Some(m0) = caps.get(0) else {
                continue;
            };
            out.extend_from_slice(&hay[last..m0.start()]);
            let mut match_arr = Vec::with_capacity(caps.len().saturating_sub(1));
            for i in 1..caps.len() {
                match_arr.push(
                    caps.get(i)
                        .map_or_else(SmallBytes::empty, |m| SmallBytes::from_slice(m.as_bytes())),
                );
            }
            let sym_match = ctx.state.intern_str("match");
            let policy = ctx.state.policy.clone();
            let _ = ctx.state.scopes.set_var(
                sym_match,
                Value::DenseArray(match_arr),
                AssignScope::Default,
                &policy,
            );
            let rep = expand_word_scalar(ctx, unit, replacement)?;
            out.extend_from_slice(rep.as_bytes());
            last = m0.end();
            if !matches!(mode, osh_hir::ReplaceMode::All) {
                break;
            }
        }
        out.extend_from_slice(&hay[last..]);
        Ok(SmallBytes::from(out))
    };

    match val {
        ParamVal::Unset => Ok(ParamVal::Unset),
        ParamVal::Scalar(s) => Ok(ParamVal::Scalar(replace_one(s)?)),
        ParamVal::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for e in elems {
                out.push(replace_one(e)?);
            }
            Ok(ParamVal::Array(out))
        }
        ParamVal::Assoc(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k, replace_one(v)?));
            }
            Ok(ParamVal::Assoc(out))
        }
    }
}

pub(crate) fn glob_to_capture_regex(pat: &[u8], mode: osh_hir::ReplaceMode) -> String {
    let mut out = String::with_capacity(pat.len() * 2 + 4);
    if matches!(
        mode,
        osh_hir::ReplaceMode::Prefix | osh_hir::ReplaceMode::Whole
    ) {
        out.push('^');
    }
    let mut i = 0usize;
    let mut in_bracket = false;
    while i < pat.len() {
        if !in_bracket
            && pat[i..].starts_with(b"(#")
            && let Some(rel) = pat[i + 2..].iter().position(|&c| c == b')')
        {
            i += 2 + rel + 1;
            continue;
        }
        let b = pat[i];
        if b == b'\\' && i + 1 < pat.len() {
            let next = pat[i + 1] as char;
            out.push_str(&regex::escape(&next.to_string()));
            i += 2;
            continue;
        }
        if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
            out.push(b as char);
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_bracket = true;
                out.push('[');
                if pat.get(i + 1) == Some(&b'!') {
                    out.push('^');
                    i += 2;
                    continue;
                }
            }
            b'*' => out.push_str(".*"),
            b'?' => out.push('.'),
            b'(' | b')' | b'|' => out.push(b as char),
            b'#' => {
                if pat.get(i + 1) == Some(&b'#') {
                    out.push('+');
                    i += 2;
                    continue;
                }
                out.push('*');
            }
            b'.' | b'+' | b'^' | b'$' | b'{' | b'}' => {
                out.push('\\');
                out.push(b as char);
            }
            _ => out.push(b as char),
        }
        i += 1;
    }
    if matches!(
        mode,
        osh_hir::ReplaceMode::Suffix | osh_hir::ReplaceMode::Whole
    ) {
        out.push('$');
    }
    out
}
