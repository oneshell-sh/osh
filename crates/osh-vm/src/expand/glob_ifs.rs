//! Tilde expansion, brace expansion, IFS field splitting, and pathname globbing helpers.

mod brace;
mod brace_stage;
mod hist_subst;

pub(crate) use brace::expand_brace;
pub(crate) use brace_stage::{expand_parts_with_braces, parts_have_brace_syntax};

use osh_core::{DialectId, NoMatchPolicy, SmallBytes};
use osh_hir::{
    AssignScope, CharClassItem, ExtGlobKind, GlobPart, HirUnit, TildePrefix, ZshGlobQualifier,
};
use osh_pattern::{
    GlobFsOpts, expand_pathname_glob_with_eval, has_inline_qualifiers,
    strip_inline_qualifiers_prefix,
};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::{Segment, expand_word_pattern};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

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

/// Tracks cross-word match state for Zsh `CSH_NULL_GLOB` across a command's argument list.
#[derive(Copy, Clone, Default, Debug)]
pub(super) struct CshNullGlobTracker {
    pub(super) active: bool,
    pub(super) any_nomatch: bool,
    pub(super) any_match: bool,
}

pub(super) fn expand_field_glob<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    field: &[Segment],
    qualifiers: &[ZshGlobQualifier],
    csh_tracker: Option<&mut CshNullGlobTracker>,
    out: &mut Vec<SmallBytes>,
) -> Result<(), VmError> {
    // Under GLOB_SUBST (`$~a`), a leading unquoted `~`, `~+`, or `~-` undergoes tilde expansion.
    let expanded_tilde_field: Option<Vec<Segment>> = try_expand_glob_subst_tilde(ctx, field);
    let field: &[Segment] = expanded_tilde_field.as_deref().unwrap_or(field);

    let ext = ctx.state.syntax.extended_glob;
    let ksh = ctx.state.syntax.ksh_glob;
    let bare_qual =
        ctx.state.policy.dialect == DialectId::Zsh && ctx.state.extra_option("bareglobqual", true);
    let has_meta = !qualifiers.is_empty()
        || field
            .iter()
            .any(|s| s.glob_eligible && has_glob_meta(s.bytes.as_bytes(), ext, ksh));

    let trailing_bare_qual = !has_meta
        && ctx.state.policy.dialect == DialectId::Zsh
        && (bare_qual || ext)
        && field
            .iter()
            .rev()
            .find(|s| !s.bytes.is_empty())
            .is_some_and(|s| s.glob_eligible && s.bytes.as_bytes().ends_with(b")"));

    let bad_pat_opt = ctx.state.policy.dialect == DialectId::Zsh
        && ctx.state.hot_opt(osh_state::HotOptions::BAD_PATTERN);
    let has_unquoted_bracket = bad_pat_opt
        && field
            .iter()
            .any(|s| s.glob_eligible && s.bytes.as_bytes().contains(&b'['));

    if !has_meta && !trailing_bare_qual && !has_unquoted_bracket {
        out.push(concat_segments_literal(field));
        return Ok(());
    }

    let (pat_buf, hist_subst_mods) = if ctx.state.hot_opt(osh_state::HotOptions::HIST_SUBST_PATTERN)
        && let Some((stripped, mods)) =
            hist_subst::split_hist_subst_glob_qualifiers(field, ext, bare_qual)
    {
        (stripped, Some(mods))
    } else {
        let mut buf = Vec::new();
        for seg in field {
            if seg.glob_eligible {
                buf.extend_from_slice(seg.bytes.as_bytes());
            } else {
                escape_pattern_bytes(seg.bytes.as_bytes(), &mut buf);
            }
        }
        (buf, None)
    };

    if bad_pat_opt {
        let core_pat = strip_inline_qualifiers_prefix(&pat_buf, ksh, bare_qual);
        if has_unclosed_bracket(core_pat) {
            let lit = concat_segments_literal(field);
            return Err(VmError::Runtime(format!(
                "bad pattern: {}",
                String::from_utf8_lossy(lit.as_bytes())
            )));
        }
    }

    if !has_meta && (!trailing_bare_qual || !has_inline_qualifiers(&pat_buf, ksh, bare_qual)) {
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
        numeric_glob_sort: ctx.state.hot_opt(osh_state::HotOptions::NUMERIC_GLOB_SORT),
        qualifiers: effective_quals,
        collate_locale: crate::expand::locale::effective_lc_collate(ctx.state),
        multibyte: crate::expand::locale::active_str_indexing(ctx).is_utf8(),
        bare_glob_qual: bare_qual,
        mark_dirs: ctx.state.extra_option("markdirs", false),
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
        Ok(mut matches) => {
            if let Some(ref mods) = hist_subst_mods {
                matches = hist_subst::apply_hist_subst_glob_mods(ctx, matches, mods)?;
            }
            if let Some(tr) = csh_tracker
                && tr.active
                && !matches.is_empty()
            {
                tr.any_match = true;
            }
            out.extend(matches);
            Ok(())
        }
        Err(err) if err.context() == "nomatch" => {
            if let Some(tr) = csh_tracker
                && tr.active
            {
                tr.any_nomatch = true;
                return Ok(());
            }
            match ctx.state.policy.glob_nomatch {
                NoMatchPolicy::KeepLiteral => {
                    out.push(concat_segments_literal(field));
                    Ok(())
                }
                NoMatchPolicy::NullGlob => Ok(()),
                NoMatchPolicy::Error => Err(VmError::Runtime(format!(
                    "no matches found: {}",
                    String::from_utf8_lossy(&pat_buf)
                ))),
            }
        }
        Err(err) if err.context() == "bad_qual_attr" => {
            let ch = u8::try_from(err.errno()).unwrap_or(b'?') as char;
            Err(VmError::Runtime(format!("unknown file attribute: {ch}")))
        }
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
                        let raw = name.as_bytes();
                        if raw.contains(&b'$') {
                            expand_dynamic_class_name(ctx, raw, &mut out);
                        } else {
                            out.extend_from_slice(raw);
                        }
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
        if extended_glob && matches!(b, b'^' | b'#') {
            return true;
        }
        if ksh_glob && matches!(b, b'@' | b'+' | b'!') && bytes.get(i + 1) == Some(&b'(') {
            return true;
        }
        i += 1;
    }
    false
}

fn has_unclosed_bracket(bytes: &[u8]) -> bool {
    // A standalone `[` (the POSIX test command) is never a malformed glob pattern (`A04 #62`).
    if bytes == b"[" {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if b == b'[' {
            if !has_closing_bracket(bytes, i + 1) {
                return true;
            }
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
        }
        i += 1;
    }
    false
}

fn expand_dynamic_class_name<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    raw: &[u8],
    out: &mut Vec<u8>,
) {
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'$' {
            if raw.get(i + 1) == Some(&b'{')
                && let Some(rel) = raw[i + 2..].iter().position(|&b| b == b'}')
            {
                let vname = &raw[i + 2..i + 2 + rel];
                if let Some(sym) = ctx.state.interner.lookup(vname)
                    && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
                    && let Some(ref val) = slot.value
                {
                    out.extend_from_slice(val.to_scalar_bytes(b' ').as_bytes());
                }
                i += 3 + rel;
                continue;
            }
            let start = i + 1;
            let mut end = start;
            while end < raw.len() && (raw[end].is_ascii_alphanumeric() || raw[end] == b'_') {
                end += 1;
            }
            if end > start {
                let vname = &raw[start..end];
                if let Some(sym) = ctx.state.interner.lookup(vname)
                    && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
                    && let Some(ref val) = slot.value
                {
                    out.extend_from_slice(val.to_scalar_bytes(b' ').as_bytes());
                }
                i = end;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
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

fn try_expand_glob_subst_tilde<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    field: &[Segment],
) -> Option<Vec<Segment>> {
    // Under SH_FILE_EXPANSION (default in sh/ksh emulation), tilde expansion runs BEFORE
    // parameter expansion, so `~` produced by `$v` must not be tilde-expanded (`E01 #70`).
    if ctx.state.hot_opt(osh_state::HotOptions::SH_FILE_EXPANSION) {
        return None;
    }
    let first = field.first()?;
    if !first.glob_eligible || !first.bytes.as_bytes().starts_with(b"~") {
        return None;
    }
    let b = first.bytes.as_bytes();
    let (expanded, rest_offset) = if b == b"~" || b.starts_with(b"~/") {
        (expand_tilde(ctx, &TildePrefix::Home), 1usize)
    } else if b == b"~+" || b.starts_with(b"~+/") {
        (expand_tilde(ctx, &TildePrefix::Pwd), 2usize)
    } else if b == b"~-" || b.starts_with(b"~-/") {
        (expand_tilde(ctx, &TildePrefix::OldPwd), 2usize)
    } else {
        let name_end = b[1..]
            .iter()
            .position(|&c| c == b'/')
            .map_or(b.len(), |p| 1 + p);
        let dir_name = &b[1..name_end];
        if !dir_name.is_empty()
            && let Some(dir) = ctx.state.named_dirs.get(dir_name)
        {
            (dir.clone(), name_end)
        } else {
            return None;
        }
    };
    let mut new_field = Vec::with_capacity(field.len() + 1);
    new_field.push(Segment {
        bytes: expanded,
        quoted: true,
        split_eligible: false,
        glob_eligible: false,
    });
    if rest_offset < b.len() {
        new_field.push(Segment {
            bytes: first.bytes.slice(rest_offset..),
            quoted: first.quoted,
            split_eligible: first.split_eligible,
            glob_eligible: first.glob_eligible,
        });
    }
    new_field.extend(field[1..].iter().cloned());
    Some(new_field)
}

fn is_ifs_whitespace(b: u8, ifs: &[u8]) -> bool {
    matches!(b, b' ' | b'\t' | b'\n') && ifs.contains(&b)
}

fn is_ifs_non_ws(b: u8, ifs: &[u8]) -> bool {
    !matches!(b, b' ' | b'\t' | b'\n') && ifs.contains(&b)
}

pub(super) fn render_zsh_qualifiers_literal(qs: &[ZshGlobQualifier]) -> SmallBytes {
    let mut out = vec![b'('];
    for q in qs {
        match q {
            ZshGlobQualifier::PlainFile => out.push(b'.'),
            ZshGlobQualifier::Directory => out.push(b'/'),
            ZshGlobQualifier::Symlink => out.push(b'@'),
            ZshGlobQualifier::Executable => out.push(b'*'),
            ZshGlobQualifier::NullGlob => out.push(b'N'),
            ZshGlobQualifier::DotGlob => out.push(b'D'),
            ZshGlobQualifier::SortBy { key, reverse } => {
                out.push(if *reverse { b'O' } else { b'o' });
                out.push(*key);
            }
            ZshGlobQualifier::Slice { start, end } => {
                out.push(b'[');
                out.extend_from_slice(start.to_string().as_bytes());
                if let Some(e) = end {
                    out.push(b',');
                    out.extend_from_slice(e.to_string().as_bytes());
                }
                out.push(b']');
            }
            ZshGlobQualifier::Raw(raw) => out.extend_from_slice(raw.as_bytes()),
        }
    }
    out.push(b')');
    SmallBytes::from(out)
}
