//! Tilde expansion, brace expansion, IFS field splitting, and pathname globbing helpers.

use osh_core::{DialectId, NoMatchPolicy, SmallBytes};
use osh_hir::{
    AssignScope, BraceExpr, CharClassItem, ExtGlobKind, GlobPart, HirUnit, TildePrefix,
    ZshGlobQualifier,
};
use osh_pattern::{GlobFsOpts, expand_pathname_glob_with_eval, has_inline_qualifiers};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::{Segment, WordFragment, combine_fragments, expand_part, expand_word_pattern};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Hard safety cap on generated brace sequence elements to prevent OOM DoS.
const MAX_BRACE_EXPANSION_ITEMS: usize = 65_536;

pub(super) fn expand_tilde<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    prefix: &TildePrefix,
) -> SmallBytes {
    let lookup_scalar = |name: &[u8]| -> Option<SmallBytes> {
        let sym = ctx.state.interner.lookup(name)?;
        let slot = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)?;
        slot.value.as_ref().map(|v| v.to_scalar_bytes(b' '))
    };

    match prefix {
        TildePrefix::Home => lookup_scalar(b"HOME").unwrap_or_else(|| SmallBytes::from("~")),
        TildePrefix::Pwd => lookup_scalar(b"PWD").unwrap_or_else(|| {
            ctx.world
                .getcwd()
                .map(|c| SmallBytes::from_slice(c.as_bytes()))
                .unwrap_or_else(|_| SmallBytes::from("~+"))
        }),
        TildePrefix::OldPwd => lookup_scalar(b"OLDPWD").unwrap_or_else(|| SmallBytes::from("~-")),
        TildePrefix::User(user) => {
            if lookup_scalar(b"USER").as_ref() == Some(user)
                && let Some(home) = lookup_scalar(b"HOME")
            {
                return home;
            }
            let mut out = Vec::with_capacity(user.len() + 1);
            out.push(b'~');
            out.extend_from_slice(user.as_bytes());
            SmallBytes::from(out)
        }
        TildePrefix::DirStack { offset } => {
            let stack = &ctx.state.dir_stack;
            let idx = if *offset >= 0 {
                usize::try_from(*offset).ok()
            } else {
                stack.len().checked_sub(offset.unsigned_abs() as usize)
            };
            idx.and_then(|i| stack.get(i).cloned())
                .unwrap_or_else(|| SmallBytes::from(format!("~{offset}")))
        }
        TildePrefix::NamedDir(sym) => {
            if let Some(name) = ctx.state.interner.try_resolve(*sym)
                && let Some(dir) = ctx.state.named_dirs.get(name)
            {
                return dir.clone();
            }
            ctx.state
                .scopes
                .get(*sym, ctx.state.policy.scope_mode)
                .and_then(|s| s.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '))
                .unwrap_or_else(|| {
                    let mut out = vec![b'~'];
                    if let Some(name) = ctx.state.interner.try_resolve(*sym) {
                        out.extend_from_slice(name);
                    }
                    SmallBytes::from(out)
                })
        }
    }
}

pub(super) fn expand_brace<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    brace: &BraceExpr,
) -> Result<WordFragment, VmError> {
    let mut items: Vec<Vec<Segment>> = Vec::new();
    match brace {
        BraceExpr::Alternation(words) => {
            for &word_id in words {
                let word = unit
                    .word(word_id)
                    .ok_or_else(|| VmError::Runtime(format!("invalid brace word {word_id}")))?
                    .0
                    .clone();
                let mut quals = Vec::new();
                let mut sub_frags = Vec::with_capacity(word.parts.len());
                for p in &word.parts {
                    sub_frags.push(expand_part(ctx, unit, p, false, &mut quals)?);
                }
                let combined = combine_fragments(sub_frags);
                if combined.is_empty() {
                    items.push(Vec::new());
                } else {
                    items.extend(combined);
                }
            }
        }
        BraceExpr::IntSeq {
            start,
            end,
            step,
            pad_width,
        } => {
            let raw_step = step.unwrap_or(if start <= end { 1 } else { -1 });
            if raw_step == 0 {
                return Err(VmError::Runtime(
                    "brace sequence step cannot be 0".to_owned(),
                ));
            }
            let dir_step = if start <= end {
                raw_step.abs()
            } else {
                -raw_step.abs()
            };
            let reverse_order = step.is_some_and(|s| s < 0);
            let mut cur = *start;
            let width = usize::from(*pad_width);
            while (dir_step > 0 && cur <= *end) || (dir_step < 0 && cur >= *end) {
                if items.len() >= MAX_BRACE_EXPANSION_ITEMS {
                    return Err(VmError::Runtime(
                        "brace expansion limit exceeded".to_owned(),
                    ));
                }
                let formatted = if width > 0 {
                    format!("{cur:0width$}")
                } else {
                    cur.to_string()
                };
                items.push(vec![Segment {
                    bytes: SmallBytes::from(formatted),
                    quoted: false,
                    split_eligible: false,
                    glob_eligible: false,
                }]);
                let Some(next) = cur.checked_add(dir_step) else {
                    break;
                };
                cur = next;
            }
            if reverse_order {
                items.reverse();
            }
        }
        BraceExpr::CharSeq { start, end, step } => {
            let s = *start as i64;
            let e = *end as i64;
            let raw_step = step.unwrap_or(if s <= e { 1 } else { -1 });
            if raw_step == 0 {
                return Err(VmError::Runtime(
                    "brace sequence step cannot be 0".to_owned(),
                ));
            }
            let dir_step = if s <= e {
                raw_step.abs()
            } else {
                -raw_step.abs()
            };
            let reverse_order = step.is_some_and(|st| st < 0);
            let mut cur = s;
            while (dir_step > 0 && cur <= e) || (dir_step < 0 && cur >= e) {
                if items.len() >= MAX_BRACE_EXPANSION_ITEMS {
                    return Err(VmError::Runtime(
                        "brace expansion limit exceeded".to_owned(),
                    ));
                }
                if let Some(ch) = u32::try_from(cur).ok().and_then(char::from_u32) {
                    let mut buf = [0u8; 4];
                    let encoded = ch.encode_utf8(&mut buf);
                    items.push(vec![Segment {
                        bytes: SmallBytes::from_slice(encoded.as_bytes()),
                        quoted: true,
                        split_eligible: false,
                        glob_eligible: false,
                    }]);
                }
                cur += dir_step;
            }
            if reverse_order {
                items.reverse();
            }
        }
        BraceExpr::Ccl(word_id) => {
            let expanded = crate::expand::expand_word_scalar(ctx, unit, *word_id)?;
            if !ctx.state.extra_option("braceccl", false) {
                let mut lit = Vec::with_capacity(expanded.len() + 2);
                lit.push(b'{');
                lit.extend_from_slice(expanded.as_bytes());
                lit.push(b'}');
                return Ok(WordFragment::Single(vec![Segment {
                    bytes: SmallBytes::from(lit),
                    quoted: false,
                    split_eligible: false,
                    glob_eligible: false,
                }]));
            }
            let bytes = expanded.as_bytes();
            let mut chars = [false; 256];
            let mut i = 0usize;
            while i < bytes.len() {
                if i + 2 < bytes.len() && bytes[i + 1] == b'-' {
                    let lo = bytes[i].min(bytes[i + 2]);
                    let hi = bytes[i].max(bytes[i + 2]);
                    for b in lo..=hi {
                        chars[usize::from(b)] = true;
                    }
                    i += 3;
                } else {
                    chars[usize::from(bytes[i])] = true;
                    i += 1;
                }
            }
            for (b, present) in chars.iter().enumerate() {
                if *present {
                    items.push(vec![Segment {
                        bytes: SmallBytes::from_slice(&[b as u8]),
                        quoted: true,
                        split_eligible: false,
                        glob_eligible: false,
                    }]);
                }
            }
        }
    }
    Ok(WordFragment::Cartesian {
        items,
        empty_annihilates: false,
    })
}

pub(super) fn read_ifs<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &ExecCtx<'_, W, B>) -> SmallBytes {
    ctx.state
        .interner
        .lookup(b"IFS")
        .and_then(|sym| ctx.state.scopes.get(sym, ctx.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map_or_else(|| SmallBytes::from(" \t\n"), |v| v.to_scalar_bytes(b' '))
}

pub(super) fn split_field_by_ifs(
    field: Vec<Segment>,
    ifs: &SmallBytes,
    out: &mut Vec<Vec<Segment>>,
) {
    let ifs_bytes = ifs.as_bytes();
    if ifs_bytes.is_empty() || !field.iter().any(|s| s.split_eligible) {
        if !field.is_empty() {
            out.push(field);
        }
        return;
    }

    let mut cur: Vec<Segment> = Vec::new();
    let mut has_content = false;

    for seg in field {
        if !seg.split_eligible {
            has_content |= seg.quoted || !seg.bytes.is_empty();
            cur.push(seg);
            continue;
        }
        let bytes = seg.bytes.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if is_ifs_whitespace(bytes[i], ifs_bytes) {
                while i < bytes.len() && is_ifs_whitespace(bytes[i], ifs_bytes) {
                    i += 1;
                }
                if !cur.is_empty() || has_content {
                    out.push(std::mem::take(&mut cur));
                    has_content = false;
                }
                if i < bytes.len() && is_ifs_non_ws(bytes[i], ifs_bytes) {
                    i += 1;
                    while i < bytes.len() && is_ifs_whitespace(bytes[i], ifs_bytes) {
                        i += 1;
                    }
                }
            } else if is_ifs_non_ws(bytes[i], ifs_bytes) {
                out.push(std::mem::take(&mut cur));
                has_content = false;
                i += 1;
                while i < bytes.len() && is_ifs_whitespace(bytes[i], ifs_bytes) {
                    i += 1;
                }
            } else {
                let start = i;
                while i < bytes.len() && !ifs_bytes.contains(&bytes[i]) {
                    i += 1;
                }
                cur.push(Segment {
                    bytes: seg.bytes.slice(start..i),
                    quoted: false,
                    split_eligible: false,
                    glob_eligible: seg.glob_eligible,
                });
                has_content = true;
            }
        }
    }

    if !cur.is_empty() || has_content {
        out.push(cur);
    }
}

pub(super) fn expand_field_glob<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    field: &[Segment],
    qualifiers: &[ZshGlobQualifier],
    out: &mut Vec<SmallBytes>,
) -> Result<(), VmError> {
    let ext = ctx.state.syntax.extended_glob;
    let ksh = ctx.state.syntax.ksh_glob;
    let has_meta = !qualifiers.is_empty()
        || field
            .iter()
            .any(|s| s.glob_eligible && has_glob_meta(s.bytes.as_bytes(), ext, ksh));

    let trailing_bare_qual = !has_meta
        && ctx.state.policy.dialect == DialectId::Zsh
        && field
            .iter()
            .rev()
            .find(|s| !s.bytes.is_empty())
            .is_some_and(|s| s.glob_eligible && s.bytes.as_bytes().ends_with(b")"));

    if !has_meta && !trailing_bare_qual {
        out.push(concat_segments_literal(field));
        return Ok(());
    }

    let mut pat_buf = Vec::new();
    for seg in field {
        if seg.glob_eligible {
            pat_buf.extend_from_slice(seg.bytes.as_bytes());
        } else {
            escape_pattern_bytes(seg.bytes.as_bytes(), &mut pat_buf);
        }
    }

    if trailing_bare_qual && !has_inline_qualifiers(&pat_buf, ksh) {
        out.push(concat_segments_literal(field));
        return Ok(());
    }

    let mut effective_quals = qualifiers.to_vec();
    if ctx.state.policy.glob_nomatch == NoMatchPolicy::NullGlob
        && !effective_quals
            .iter()
            .any(|q| matches!(q, ZshGlobQualifier::NullGlob))
    {
        effective_quals.push(ZshGlobQualifier::NullGlob);
    }

    let opts = GlobFsOpts {
        dotglob: ctx.state.policy.glob_dot,
        globstar: ctx.state.policy.glob_star,
        nocase: ctx.state.policy.glob_nocase,
        extended_glob: ext,
        ksh_glob: ksh,
        qualifiers: effective_quals,
    };

    let state = &mut *ctx.state;
    let host = &mut *ctx.host;
    let res = expand_pathname_glob_with_eval(ctx.world, &pat_buf, opts, |world, cmd, cand| {
        let dialect = state.policy.dialect;
        let policy = state.policy.clone();
        let sym_reply_upper = state.intern_str("REPLY");
        let sym_reply_lower = state.intern_str("reply");
        let _ = state.scopes.set_var(
            sym_reply_upper,
            Value::Scalar(cand.clone()),
            AssignScope::Default,
            &policy,
        );
        let _ = state
            .scopes
            .unset_var(sym_reply_lower, state.policy.scope_mode);
        let status = match host.eval_bytes(state, world, dialect, cmd) {
            Ok(st) => st,
            Err(_) => return Ok(None),
        };
        if !status.is_success() {
            return Ok(None);
        }
        if let Some(slot) = state.scopes.get(sym_reply_lower, state.policy.scope_mode)
            && let Some(val) = slot.value.as_ref()
        {
            return Ok(Some(val.as_slice_elements()));
        }
        let next = state
            .scopes
            .get(sym_reply_upper, state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .map_or_else(|| cand.clone(), |v| v.to_scalar_bytes(b' '));
        Ok(Some(vec![next]))
    });

    match res {
        Ok(matches) => {
            out.extend(matches);
            Ok(())
        }
        Err(err) if err.context() == "nomatch" => match ctx.state.policy.glob_nomatch {
            NoMatchPolicy::KeepLiteral => {
                out.push(concat_segments_literal(field));
                Ok(())
            }
            NoMatchPolicy::NullGlob => Ok(()),
            NoMatchPolicy::Error => Err(VmError::Runtime(format!(
                "no matches found: {}",
                String::from_utf8_lossy(&pat_buf)
            ))),
        },
        Err(err) if err.context() == "bad_qual" => Err(VmError::Runtime(format!(
            "invalid glob qualifier: {}",
            String::from_utf8_lossy(&pat_buf)
        ))),
        Err(err) => Err(VmError::Sys(err)),
    }
}

pub(super) fn render_glob_part<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    gp: &GlobPart,
) -> Result<SmallBytes, VmError> {
    match gp {
        GlobPart::Star => Ok(SmallBytes::from("*")),
        GlobPart::GlobStar => Ok(SmallBytes::from("**")),
        GlobPart::GlobStarFollow => Ok(SmallBytes::from("***")),
        GlobPart::Question => Ok(SmallBytes::from("?")),
        GlobPart::CharClass { negated, items } => {
            let mut out = vec![b'['];
            if *negated {
                out.push(b'^');
            }
            for item in items {
                match item {
                    CharClassItem::Byte(b) => {
                        if matches!(*b, b'-' | b'^' | b'!' | b'\\' | b']' | b'[') {
                            out.push(b'\\');
                        }
                        out.push(*b);
                    }
                    CharClassItem::Range(lo, hi) => {
                        out.push(*lo);
                        out.push(b'-');
                        out.push(*hi);
                    }
                    CharClassItem::Named(name) => {
                        out.extend_from_slice(b"[:");
                        out.extend_from_slice(name.as_bytes());
                        out.extend_from_slice(b":]");
                    }
                }
            }
            out.push(b']');
            Ok(SmallBytes::from(out))
        }
        GlobPart::ExtGlob { kind, patterns } => {
            let mut out = vec![match kind {
                ExtGlobKind::ZeroOrOne => b'?',
                ExtGlobKind::ZeroOrMore => b'*',
                ExtGlobKind::OneOrMore => b'+',
                ExtGlobKind::ExactlyOne => b'@',
                ExtGlobKind::Not => b'!',
            }];
            out.push(b'(');
            for (idx, &w) in patterns.iter().enumerate() {
                if idx > 0 {
                    out.push(b'|');
                }
                let p = expand_word_pattern(ctx, unit, w)?;
                out.extend_from_slice(p.as_bytes());
            }
            out.push(b')');
            Ok(SmallBytes::from(out))
        }
        GlobPart::ZshNumericRange { start, end } => {
            let mut s = String::from("<");
            if let Some(a) = start {
                s.push_str(&a.to_string());
            }
            s.push('-');
            if let Some(b) = end {
                s.push_str(&b.to_string());
            }
            s.push('>');
            Ok(SmallBytes::from(s))
        }
        GlobPart::ZshNegate(w) => {
            let inner = expand_word_pattern(ctx, unit, *w)?;
            let mut out = Vec::with_capacity(inner.len() + 1);
            out.push(b'^');
            out.extend_from_slice(inner.as_bytes());
            Ok(SmallBytes::from(out))
        }
        GlobPart::ZshExclude { include, exclude } => {
            let inc = expand_word_pattern(ctx, unit, *include)?;
            let exc = expand_word_pattern(ctx, unit, *exclude)?;
            let mut out = Vec::with_capacity(inc.len() + exc.len() + 1);
            out.extend_from_slice(inc.as_bytes());
            out.push(b'~');
            out.extend_from_slice(exc.as_bytes());
            Ok(SmallBytes::from(out))
        }
        GlobPart::ZshRepeat {
            pattern,
            one_or_more,
        } => {
            let inner = expand_word_pattern(ctx, unit, *pattern)?;
            let mut out = Vec::with_capacity(inner.len() + 2);
            out.extend_from_slice(inner.as_bytes());
            out.push(b'#');
            if *one_or_more {
                out.push(b'#');
            }
            Ok(SmallBytes::from(out))
        }
        GlobPart::ZshQualifiers(_) => Ok(SmallBytes::empty()),
    }
}

pub(super) fn escape_pattern_bytes(raw: &[u8], out: &mut Vec<u8>) {
    for &b in raw {
        if matches!(
            b,
            b'*' | b'?'
                | b'['
                | b']'
                | b'\\'
                | b'('
                | b')'
                | b'|'
                | b'^'
                | b'~'
                | b'#'
                | b'<'
                | b'>'
                | b'-'
                | b'!'
        ) {
            out.push(b'\\');
        }
        out.push(b);
    }
}

pub(super) fn has_glob_meta(bytes: &[u8], extended_glob: bool, ksh_glob: bool) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if matches!(b, b'*' | b'?') {
            return true;
        }
        if b == b'[' && has_closing_bracket(bytes, i + 1) {
            return true;
        }
        if extended_glob && matches!(b, b'^' | b'~' | b'#') {
            return true;
        }
        if ksh_glob && matches!(b, b'@' | b'+' | b'!') && bytes.get(i + 1) == Some(&b'(') {
            return true;
        }
        i += 1;
    }
    false
}

fn has_closing_bracket(bytes: &[u8], start: usize) -> bool {
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if b == b']' {
            return true;
        }
        i += 1;
    }
    false
}

pub(super) fn field_has_assign_eq(field: &[Segment]) -> bool {
    let mut offset = 0usize;
    for seg in field {
        if let Some(pos) = seg.bytes.as_bytes().iter().position(|&b| b == b'=') {
            return offset + pos > 0;
        }
        offset += seg.bytes.len();
    }
    false
}

pub(super) fn concat_segments_literal(field: &[Segment]) -> SmallBytes {
    match field {
        [] => SmallBytes::empty(),
        [only] => only.bytes.clone(),
        many => {
            let total: usize = many.iter().map(|s| s.bytes.len()).sum();
            let mut buf = Vec::with_capacity(total);
            for s in many {
                buf.extend_from_slice(s.bytes.as_bytes());
            }
            SmallBytes::from(buf)
        }
    }
}

fn is_ifs_whitespace(b: u8, ifs: &[u8]) -> bool {
    matches!(b, b' ' | b'\t' | b'\n') && ifs.contains(&b)
}

fn is_ifs_non_ws(b: u8, ifs: &[u8]) -> bool {
    !matches!(b, b' ' | b'\t' | b'\n') && ifs.contains(&b)
}
