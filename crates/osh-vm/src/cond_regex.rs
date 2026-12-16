//! Regex (`=~`) and Zsh `(#b)` backreference capture helpers for `[[ ... ]]`.

use osh_core::{Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::Value;
use osh_sys::OsWorld;
use regex::bytes::RegexBuilder;

use crate::error::VmError;
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

fn translate_regex_nul_escapes(pat: &str) -> std::borrow::Cow<'_, str> {
    if !pat.contains("\\0") {
        return std::borrow::Cow::Borrowed(pat);
    }
    let bytes = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'\\' {
                out.push_str("\\\\");
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'0' {
                out.push_str("\\x00");
                i += 2;
                continue;
            }
        }
        let ch = pat[i..].chars().next().expect("valid utf-8 char");
        out.push(ch);
        i += ch.len_utf8();
    }
    std::borrow::Cow::Owned(out)
}

pub(crate) fn eval_regex_match<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    haystack: &[u8],
    pattern: &[u8],
) -> Result<bool, VmError> {
    let pat_str = std::str::from_utf8(pattern)
        .map_err(|_| VmError::Runtime("invalid UTF-8 in =~ regular expression".to_owned()))?;
    let rematch_pcre = ctx.state.hot_opt(osh_state::HotOptions::REMATCH_PCRE);
    if !rematch_pcre && pat_str.contains("[:ascii:]") {
        let _ = write_all_fd(
            ctx.world,
            Fd::STDERR,
            b"osh: failed to compile regex: Invalid character class name\n",
        );
        return Ok(false);
    }
    if !rematch_pcre && pat_str.contains("\\0") {
        return Ok(false);
    }
    let translated = if rematch_pcre {
        translate_regex_nul_escapes(pat_str)
    } else {
        std::borrow::Cow::Borrowed(pat_str)
    };
    let regex = RegexBuilder::new(&translated)
        .case_insensitive(ctx.state.policy.glob_nocase)
        .build()
        .map_err(|err| VmError::Runtime(format!("invalid regex `{pat_str}`: {err}")))?;

    let Some(caps) = regex.captures(haystack) else {
        return Ok(false);
    };

    let whole = caps.get(0).expect("capture group 0 always exists");
    let matched_bytes = SmallBytes::from_slice(whole.as_bytes());

    let mut zsh_match: Vec<SmallBytes> = Vec::with_capacity(caps.len().saturating_sub(1));
    let mut zsh_mbegin: Vec<SmallBytes> = Vec::with_capacity(caps.len().saturating_sub(1));
    let mut zsh_mend: Vec<SmallBytes> = Vec::with_capacity(caps.len().saturating_sub(1));
    let mut bash_rematch: Vec<SmallBytes> = Vec::with_capacity(caps.len());
    bash_rematch.push(matched_bytes.clone());
    for idx in 1..caps.len() {
        if let Some(m) = caps.get(idx) {
            let val = SmallBytes::from_slice(m.as_bytes());
            let start_1 = byte_offset_to_char_1based(haystack, m.start());
            let end_1 = byte_offset_to_char_1based(haystack, m.end()).saturating_sub(1);
            zsh_match.push(val.clone());
            zsh_mbegin.push(SmallBytes::from(start_1.to_string()));
            zsh_mend.push(SmallBytes::from(end_1.to_string()));
            bash_rematch.push(val);
        } else {
            zsh_match.push(SmallBytes::empty());
            zsh_mbegin.push(SmallBytes::from("-1"));
            zsh_mend.push(SmallBytes::from("-1"));
            bash_rematch.push(SmallBytes::empty());
        }
    }

    let policy = ctx.state.policy.clone();
    let sym_match_upper = ctx.state.intern_str("MATCH");
    let sym_match_lower = ctx.state.intern_str("match");
    let sym_mbegin_lower = ctx.state.intern_str("mbegin");
    let sym_mend_lower = ctx.state.intern_str("mend");
    let sym_bash_rematch = ctx.state.intern_str("BASH_REMATCH");
    let sym_mbegin = ctx.state.intern_str("MBEGIN");
    let sym_mend = ctx.state.intern_str("MEND");

    ctx.state.scopes.set_var(
        sym_match_upper,
        Value::Scalar(matched_bytes),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_match_lower,
        Value::DenseArray(zsh_match),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_mbegin_lower,
        Value::DenseArray(zsh_mbegin),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_mend_lower,
        Value::DenseArray(zsh_mend),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_bash_rematch,
        Value::DenseArray(bash_rematch),
        AssignScope::Default,
        &policy,
    )?;
    let whole_start = byte_offset_to_char_1based(haystack, whole.start()) as i64;
    let whole_end = (byte_offset_to_char_1based(haystack, whole.end()).saturating_sub(1)) as i64;
    ctx.state.scopes.set_var(
        sym_mbegin,
        Value::Integer(whole_start),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_mend,
        Value::Integer(whole_end),
        AssignScope::Default,
        &policy,
    )?;

    Ok(true)
}

fn byte_offset_to_char_1based(haystack: &[u8], byte_offset: usize) -> usize {
    let prefix = &haystack[..byte_offset.min(haystack.len())];
    match std::str::from_utf8(prefix) {
        Ok(s) => s.chars().count() + 1,
        Err(_) => prefix.len() + 1,
    }
}

pub(crate) fn try_match_glob_backrefs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    haystack: &[u8],
    pat_bytes: &[u8],
) -> Result<Option<bool>, VmError> {
    let re_str =
        crate::expand::param::ops::glob_to_capture_regex(pat_bytes, osh_hir::ReplaceMode::Whole);
    let Ok(re) = RegexBuilder::new(&re_str)
        .case_insensitive(ctx.state.policy.glob_nocase)
        .dot_matches_new_line(true)
        .unicode(false)
        .build()
    else {
        return Ok(None);
    };
    let Some(caps) = re.captures(haystack) else {
        return Ok(Some(false));
    };
    let mut zsh_match = Vec::with_capacity(caps.len().saturating_sub(1));
    let mut zsh_mbegin = Vec::with_capacity(caps.len().saturating_sub(1));
    let mut zsh_mend = Vec::with_capacity(caps.len().saturating_sub(1));
    for idx in 1..caps.len() {
        if let Some(m) = caps.get(idx) {
            let start_1 = byte_offset_to_char_1based(haystack, m.start());
            let end_1 = byte_offset_to_char_1based(haystack, m.end()).saturating_sub(1);
            zsh_match.push(SmallBytes::from_slice(m.as_bytes()));
            zsh_mbegin.push(SmallBytes::from(start_1.to_string()));
            zsh_mend.push(SmallBytes::from(end_1.to_string()));
        } else {
            zsh_match.push(SmallBytes::empty());
            zsh_mbegin.push(SmallBytes::from("-1"));
            zsh_mend.push(SmallBytes::from("-1"));
        }
    }
    let policy = ctx.state.policy.clone();
    let sym_match = ctx.state.intern_str("match");
    let sym_mbegin = ctx.state.intern_str("mbegin");
    let sym_mend = ctx.state.intern_str("mend");
    ctx.state.scopes.set_var(
        sym_match,
        Value::DenseArray(zsh_match),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_mbegin,
        Value::DenseArray(zsh_mbegin),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.scopes.set_var(
        sym_mend,
        Value::DenseArray(zsh_mend),
        AssignScope::Default,
        &policy,
    )?;
    Ok(Some(true))
}
