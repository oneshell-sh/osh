//! Regex (`=~`) and Zsh `(#b)` backreference capture helpers for `[[ ... ]]`.

use osh_core::{DialectId, RematchMode, SmallBytes};
use osh_hir::{AssignScope, HirUnit, WordId, WordPart};
use osh_pattern::regex::{PcreFlags, translate_ere_anchors};
use osh_pattern::{PatternCompileFlags, PatternEnv, PatternOpts, compile_pattern_bytes_cached};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_part;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

pub(crate) fn eval_regex_match<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    haystack: &[u8],
    pattern: &[u8],
) -> Result<bool, VmError> {
    let pat_str = std::str::from_utf8(pattern)
        .map_err(|_| VmError::Runtime("invalid UTF-8 in =~ regular expression".to_owned()))?;
    let rematch_pcre = ctx.state.core.options.rematch_uses_pcre();
    if !rematch_pcre
        && ctx.state.core.options.dialect != DialectId::Bash
        && pat_str.contains("[:ascii:]")
    {
        crate::vm::diag::write_diag_stderr(
            ctx.state,
            ctx.world,
            None,
            b"failed to compile regex: Invalid character class name",
        );
        return Ok(false);
    }
    if !rematch_pcre && pat_str.contains("\\0") {
        return Ok(false);
    }
    let unicode_mode = crate::expand::locale::active_str_indexing(ctx).is_utf8();
    let nocase = ctx.state.core.options.glob_nocase() || ctx.state.bash_nocasematch();
    let compiled = if rematch_pcre {
        let mut flags = PcreFlags::empty();
        if nocase {
            flags.insert(PcreFlags::CASELESS);
        }
        ctx.state
            .session
            .regex_cache
            .get_or_compile_pcre(pat_str, flags, unicode_mode)
            .map_err(VmError::Runtime)?
    } else {
        let translated = if ctx.state.core.options.dialect == DialectId::Bash {
            std::borrow::Cow::Owned(
                crate::cond::posix_ere::translate_posix_ere(pat_str)
                    .map_err(|err| VmError::Runtime(format!("invalid regex `{pat_str}`: {err}")))?,
            )
        } else {
            translate_ere_anchors(pat_str)
        };
        ctx.state
            .session
            .regex_cache
            .get_or_compile_linear(&translated, unicode_mode, nocase)
            .map_err(VmError::Runtime)?
    };

    let rematch_mode = ctx.state.core.options.rematch_mode();
    let caps = compiled
        .captures(haystack, unicode_mode)
        .map_err(VmError::Runtime)?;
    let Some(caps) = caps else {
        if rematch_mode == RematchMode::BashRematch {
            let policy = ctx.state.core.options;
            let sym_bash_rematch = ctx.state.intern_str("BASH_REMATCH");
            let _ = ctx.state.core.scopes.set_var(
                sym_bash_rematch,
                Value::DenseArray(Vec::new()),
                AssignScope::Default,
                &policy,
            );
        }
        return Ok(false);
    };

    let (ws, we) = caps.whole;
    let whole_slice = haystack.get(ws..we).unwrap_or_default();
    let matched_bytes = SmallBytes::from_slice(whole_slice);
    let policy = ctx.state.core.options;

    match rematch_mode {
        RematchMode::BashRematch => {
            let mut bash_rematch = Vec::with_capacity(caps.groups.len() + 1);
            bash_rematch.push(matched_bytes);
            for group in &caps.groups {
                if let Some((gs, ge)) = *group {
                    bash_rematch.push(SmallBytes::from_slice(
                        haystack.get(gs..ge).unwrap_or_default(),
                    ));
                } else {
                    bash_rematch.push(SmallBytes::empty());
                }
            }
            let sym_bash_rematch = ctx.state.intern_str("BASH_REMATCH");
            ctx.state.core.scopes.set_var(
                sym_bash_rematch,
                Value::DenseArray(bash_rematch),
                AssignScope::Default,
                &policy,
            )?;
        }
        RematchMode::ZshMatch => {
            let mut zsh_match = Vec::with_capacity(caps.groups.len());
            let mut zsh_mbegin = Vec::with_capacity(caps.groups.len());
            let mut zsh_mend = Vec::with_capacity(caps.groups.len());
            for group in &caps.groups {
                if let Some((gs, ge)) = *group {
                    let val = SmallBytes::from_slice(haystack.get(gs..ge).unwrap_or_default());
                    let start_1 = byte_offset_to_pos_1based(haystack, gs, unicode_mode);
                    let end_1 =
                        byte_offset_to_pos_1based(haystack, ge, unicode_mode).saturating_sub(1);
                    zsh_match.push(val);
                    zsh_mbegin.push(SmallBytes::from(start_1.to_string()));
                    zsh_mend.push(SmallBytes::from(end_1.to_string()));
                } else {
                    zsh_match.push(SmallBytes::empty());
                    zsh_mbegin.push(SmallBytes::from("-1"));
                    zsh_mend.push(SmallBytes::from("-1"));
                }
            }
            let sym_match_upper = ctx.state.intern_str("MATCH");
            let sym_match_lower = ctx.state.intern_str("match");
            let sym_mbegin_lower = ctx.state.intern_str("mbegin");
            let sym_mend_lower = ctx.state.intern_str("mend");
            let sym_mbegin = ctx.state.intern_str("MBEGIN");
            let sym_mend = ctx.state.intern_str("MEND");
            ctx.state.core.scopes.set_var(
                sym_match_upper,
                Value::Scalar(matched_bytes),
                AssignScope::Default,
                &policy,
            )?;
            ctx.state.core.scopes.set_var(
                sym_match_lower,
                Value::DenseArray(zsh_match),
                AssignScope::Default,
                &policy,
            )?;
            ctx.state.core.scopes.set_var(
                sym_mbegin_lower,
                Value::DenseArray(zsh_mbegin),
                AssignScope::Default,
                &policy,
            )?;
            ctx.state.core.scopes.set_var(
                sym_mend_lower,
                Value::DenseArray(zsh_mend),
                AssignScope::Default,
                &policy,
            )?;
            let whole_start = byte_offset_to_pos_1based(haystack, ws, unicode_mode) as i64;
            let whole_end =
                (byte_offset_to_pos_1based(haystack, we, unicode_mode).saturating_sub(1)) as i64;
            ctx.state.core.scopes.set_var(
                sym_mbegin,
                Value::Integer(whole_start),
                AssignScope::Default,
                &policy,
            )?;
            ctx.state.core.scopes.set_var(
                sym_mend,
                Value::Integer(whole_end),
                AssignScope::Default,
                &policy,
            )?;
        }
    }

    Ok(true)
}

fn byte_offset_to_pos_1based(haystack: &[u8], byte_offset: usize, unicode_mode: bool) -> usize {
    let prefix = &haystack[..byte_offset.min(haystack.len())];
    if !unicode_mode {
        return prefix.len() + 1;
    }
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
    let unicode_mode = crate::expand::locale::active_str_indexing(ctx).is_utf8();
    let nocase = ctx.state.core.options.glob_nocase();
    let pat = compile_pattern_bytes_cached(
        pat_bytes,
        PatternOpts {
            extended_glob: true,
            ..PatternOpts::of(&ctx.state.syntax_view(), nocase)
        },
        PatternEnv::default(),
        PatternCompileFlags::default(),
        unicode_mode,
    );
    let Some(caps) = pat.captures_whole(haystack) else {
        return Ok(Some(false));
    };
    let mut zsh_match = Vec::with_capacity(caps.groups.len());
    let mut zsh_mbegin = Vec::with_capacity(caps.groups.len());
    let mut zsh_mend = Vec::with_capacity(caps.groups.len());
    for group in &caps.groups {
        if let Some((gs, ge)) = *group {
            let start_1 = byte_offset_to_pos_1based(haystack, gs, unicode_mode);
            let end_1 = byte_offset_to_pos_1based(haystack, ge, unicode_mode).saturating_sub(1);
            let slice = haystack.get(gs..ge).unwrap_or_default();
            zsh_match.push(SmallBytes::from_slice(slice));
            zsh_mbegin.push(SmallBytes::from(start_1.to_string()));
            zsh_mend.push(SmallBytes::from(end_1.to_string()));
        } else {
            zsh_match.push(SmallBytes::empty());
            zsh_mbegin.push(SmallBytes::from("-1"));
            zsh_mend.push(SmallBytes::from("-1"));
        }
    }
    let policy = ctx.state.core.options;
    let sym_match = ctx.state.intern_str("match");
    let sym_mbegin = ctx.state.intern_str("mbegin");
    let sym_mend = ctx.state.intern_str("mend");
    ctx.state.core.scopes.set_var(
        sym_match,
        Value::DenseArray(zsh_match),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.core.scopes.set_var(
        sym_mbegin,
        Value::DenseArray(zsh_mbegin),
        AssignScope::Default,
        &policy,
    )?;
    ctx.state.core.scopes.set_var(
        sym_mend,
        Value::DenseArray(zsh_mend),
        AssignScope::Default,
        &policy,
    )?;
    Ok(Some(true))
}

/// Expands the RHS of Bash `[[ str =~ pat ]]`, escaping ERE metacharacters inside quoted
/// parts (`"..."`, `'...'`, `\x`) while preserving unquoted regex operators verbatim.
pub(crate) fn expand_bash_regex_word<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    let word = unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0
        .clone();
    let mut out = Vec::new();
    let mut quals = Vec::new();
    let mut in_bracket = false;
    let mut bracket_first = false;
    let mut sub_bracket: Option<u8> = None;

    for part in &word.parts {
        let is_quoted = matches!(
            part,
            WordPart::Literal { quoted: true, .. } | WordPart::DoubleQuoted(_)
        );
        let frag = expand_part(ctx, unit, part, false, &mut quals)?;
        let fields = crate::expand::try_combine_fragments(vec![frag])?;
        let mut raw = Vec::new();
        for (idx, segs) in fields.iter().enumerate() {
            if idx > 0 {
                raw.push(b' ');
            }
            for seg in segs {
                raw.extend_from_slice(seg.bytes.as_bytes());
            }
        }
        if is_quoted {
            if in_bracket {
                for &b in &raw {
                    if sub_bracket.is_none() && bracket_first && b == b']' {
                        out.push(b);
                        bracket_first = false;
                        continue;
                    }
                    bracket_first = false;
                    if let Some(kind) = sub_bracket {
                        if b == b']' && out.last() == Some(&kind) {
                            sub_bracket = None;
                        } else if kind != b'.' && b == b']' {
                            sub_bracket = None;
                            in_bracket = false;
                        }
                    } else if b == b']' {
                        in_bracket = false;
                    }
                    out.push(b);
                }
            } else {
                for &b in &raw {
                    if b"\\.[]{}()*+?^$|".contains(&b) {
                        out.push(b'\\');
                    }
                    out.push(b);
                }
            }
        } else {
            let mut idx = 0usize;
            while idx < raw.len() {
                let b = raw[idx];
                if !in_bracket {
                    if b == b'\\' && idx + 1 < raw.len() {
                        out.push(b'\\');
                        out.push(raw[idx + 1]);
                        idx += 2;
                        continue;
                    }
                    if b == b'[' {
                        in_bracket = true;
                        bracket_first = true;
                        out.push(b);
                        if raw.get(idx + 1) == Some(&b'^') {
                            out.push(b'^');
                            idx += 2;
                            continue;
                        }
                        idx += 1;
                        continue;
                    }
                    out.push(b);
                    idx += 1;
                } else {
                    if let Some(kind) = sub_bracket {
                        if b == kind && raw.get(idx + 1) == Some(&b']') {
                            out.push(b);
                            out.push(b']');
                            sub_bracket = None;
                            idx += 2;
                            continue;
                        }
                        if kind != b'.' && b == b']' {
                            sub_bracket = None;
                            in_bracket = false;
                            out.push(b);
                            idx += 1;
                            continue;
                        }
                        out.push(b);
                        idx += 1;
                        continue;
                    }
                    if bracket_first && b == b']' {
                        bracket_first = false;
                        out.push(b);
                        idx += 1;
                        continue;
                    }
                    bracket_first = false;
                    if out.last() == Some(&b'[') && matches!(b, b':' | b'.' | b'=') {
                        sub_bracket = Some(b);
                        out.push(b);
                        idx += 1;
                        continue;
                    }
                    if b == b'[' && matches!(raw.get(idx + 1), Some(b':' | b'.' | b'=')) {
                        sub_bracket = Some(raw[idx + 1]);
                        out.push(b);
                        out.push(raw[idx + 1]);
                        idx += 2;
                        continue;
                    }
                    if b == b']' {
                        in_bracket = false;
                    }
                    out.push(b);
                    idx += 1;
                }
            }
        }
    }
    Ok(SmallBytes::from(out))
}
