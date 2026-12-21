//! Tilde expansion, brace expansion, IFS field splitting, and pathname globbing helpers.

mod bash_glob;
mod brace;
mod brace_stage;
mod hist_subst;

use bash_glob::{
    compile_globignore, expand_bash_dirstack_tilde, expand_zsh_dirstack_tilde,
    expand_zsh_user_or_named_tilde, finish_nomatch, has_glob_meta_field, parse_bash_globsort,
};
pub(crate) use brace::expand_brace;
pub(crate) use brace_stage::{expand_parts_with_braces, parts_have_brace_syntax};

use osh_core::{DialectId, NoMatchPolicy, SmallBytes};
use osh_hir::{AssignScope, ExtGlobKind, GlobPart, HirUnit, TildePrefix, ZshGlobQualifier};
use osh_pattern::{
    GlobFsOpts, PatternOpts, Recursion, escape_pattern_bytes, expand_pathname_glob_with_eval,
    parse_numeric_range, strip_inline_qualifiers_prefix,
};
use osh_state::{ShellState, Value};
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
        let sym = ctx.state.core.interner.lookup(name)?;
        let slot = ctx.state.core.scopes.get(sym)?;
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
            if ctx.state.core.options.dialect == DialectId::Bash
                && let Some(dir) = expand_bash_dirstack_tilde(ctx, user.as_bytes())
            {
                return dir;
            }
            if ctx.state.core.options.dialect == DialectId::Zsh
                && let Some(dir) = expand_zsh_user_or_named_tilde(ctx, user.as_bytes())
            {
                return dir;
            }
            if lookup_scalar(b"USER").as_ref() == Some(user)
                && let Some(home) = lookup_scalar(b"HOME")
            {
                return home;
            }
            if let Some(home) = super::prompt::user_home(user.as_bytes()) {
                return home;
            }
            let mut out = Vec::with_capacity(user.len() + 1);
            out.push(b'~');
            out.extend_from_slice(user.as_bytes());
            SmallBytes::from(out)
        }
        TildePrefix::DirStack { offset } => {
            expand_zsh_dirstack_tilde(ctx, Some(*offset >= 0), offset.unsigned_abs() as usize)
                .unwrap_or_else(|| {
                    let sign = if *offset >= 0 { '+' } else { '-' };
                    SmallBytes::from(format!("~{sign}{}", offset.unsigned_abs()))
                })
        }
        TildePrefix::NamedDir(sym) => {
            if let Some(name) = ctx.state.core.interner.try_resolve(*sym)
                && let Some(dir) = ctx.state.session.named_dirs.get(name)
            {
                return dir.clone();
            }
            ctx.state
                .core
                .scopes
                .get(*sym)
                .and_then(|s| s.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '))
                .unwrap_or_else(|| {
                    let mut out = vec![b'~'];
                    if let Some(name) = ctx.state.core.interner.try_resolve(*sym) {
                        out.extend_from_slice(name);
                    }
                    SmallBytes::from(out)
                })
        }
    }
}

pub(super) struct IfsSpec {
    pub(super) bytes: SmallBytes,
    pub(super) utf8: bool,
}

impl IfsSpec {
    pub(super) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        self.bytes.as_bytes()
    }
}

pub(super) fn read_ifs<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &ExecCtx<'_, W, B>) -> IfsSpec {
    let bytes = ctx
        .state
        .core
        .interner
        .lookup(b"IFS")
        .and_then(|sym| ctx.state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map_or_else(|| SmallBytes::from(" \t\n"), |v| v.to_scalar_bytes(b' '));
    let utf8 =
        crate::expand::locale::active_str_indexing(ctx).is_utf8() && !bytes.as_bytes().is_ascii();
    IfsSpec { bytes, utf8 }
}

/// What the text before the current position of a split was.
#[derive(Copy, Clone, PartialEq, Eq)]
enum SplitState {
    /// Nothing but IFS whitespace.
    Start,
    InField,
    /// IFS whitespace that ended a field. One other delimiter can still belong to it.
    AfterSpace,
    /// A delimiter that is not whitespace.
    AfterDelimiter,
}

pub(super) fn split_field_by_ifs(field: Vec<Segment>, ifs: &IfsSpec, out: &mut Vec<Vec<Segment>>) {
    let ifs_bytes = ifs.bytes.as_bytes();
    if ifs_bytes.is_empty() || !field.iter().any(|s| s.split_eligible) {
        if !field.is_empty() {
            out.push(field);
        }
        return;
    }
    if ifs.utf8 {
        crate::expand::locale::split_field_by_ifs_utf8(field, ifs_bytes, out);
        return;
    }

    let mut cur: Vec<Segment> = Vec::new();
    let mut state = SplitState::Start;

    for seg in field {
        if !seg.split_eligible {
            state = SplitState::InField;
            cur.push(seg);
            continue;
        }
        let bytes = seg.bytes.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if is_ifs_whitespace(bytes[i], ifs_bytes) {
                if state == SplitState::InField {
                    out.push(std::mem::take(&mut cur));
                    state = SplitState::AfterSpace;
                }
                i += 1;
            } else if is_ifs_non_ws(bytes[i], ifs_bytes) {
                if state != SplitState::AfterSpace {
                    out.push(std::mem::take(&mut cur));
                }
                state = SplitState::AfterDelimiter;
                i += 1;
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
                state = SplitState::InField;
            }
        }
    }

    if state == SplitState::InField {
        out.push(cur);
    }
}

pub(super) fn split_fields_by_ifs(
    fields: Vec<Vec<Segment>>,
    ifs: &IfsSpec,
    dialect: DialectId,
    out: &mut Vec<Vec<Segment>>,
) {
    if dialect != DialectId::Bash || ifs.is_empty() || fields.len() <= 1 {
        for field in fields {
            split_field_by_ifs(field, ifs, out);
        }
        return;
    }
    let ifs_bytes = ifs.bytes.as_bytes();
    let sep_len = if ifs.utf8 {
        crate::expand::locale::decode_first_utf8_char(ifs_bytes).map_or(1, char::len_utf8)
    } else {
        1
    };
    let sep = ifs.bytes.slice(0..sep_len);
    let mut pending: Option<Vec<Segment>> = None;
    for field in fields {
        if field.iter().any(|s| s.split_eligible) {
            if let Some(mut acc) = pending.take() {
                acc.push(Segment {
                    bytes: sep.clone(),
                    quoted: false,
                    split_eligible: true,
                    glob_eligible: false,
                });
                acc.extend(field);
                pending = Some(acc);
            } else {
                pending = Some(field);
            }
        } else {
            if let Some(acc) = pending.take() {
                split_field_by_ifs(acc, ifs, out);
            }
            split_field_by_ifs(field, ifs, out);
        }
    }
    if let Some(acc) = pending {
        split_field_by_ifs(acc, ifs, out);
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

    let ext = ctx.state.core.options.get(osh_core::OptId::ExtendedGlob);
    let ksh = ctx.state.core.options.get(osh_core::OptId::KshGlob);
    let bare_qual = ctx.state.core.options.dialect == DialectId::Zsh
        && ctx.state.core.options.get(osh_core::OptId::BareGlobQual);
    // An operator can span segments: the `]` of a bracket expression may follow a quote.
    let can_glob = field
        .iter()
        .any(|s| s.glob_eligible && s.bytes.as_bytes().iter().any(|b| b"*?[^#@+!(<".contains(b)));
    let has_meta = !qualifiers.is_empty() || (can_glob && has_glob_meta_field(ctx.state, field));

    let bad_pat_opt = ctx.state.core.options.dialect == DialectId::Zsh
        && ctx.state.core.options.get(osh_core::OptId::BadPattern);
    let has_unquoted_bracket = bad_pat_opt
        && field
            .iter()
            .any(|s| s.glob_eligible && s.bytes.as_bytes().contains(&b'['));

    if !has_meta && !has_unquoted_bracket {
        out.push(concat_segments_literal(field));
        return Ok(());
    }

    let (pat_buf, hist_subst_mods) = if ctx
        .state
        .core
        .options
        .get(osh_core::OptId::HistSubstPattern)
        && let Some((stripped, mods)) =
            hist_subst::split_hist_subst_glob_qualifiers(field, ext, bare_qual)
    {
        (stripped, Some(mods))
    } else {
        (field_pattern(field), None)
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

    if !has_meta {
        out.push(concat_segments_literal(field));
        return Ok(());
    }

    let mut effective_quals = qualifiers.to_vec();
    if ctx.state.core.options.glob_nomatch() == NoMatchPolicy::NullGlob
        && !effective_quals
            .iter()
            .any(|q| matches!(q, ZshGlobQualifier::NullGlob))
    {
        effective_quals.push(ZshGlobQualifier::NullGlob);
    }

    let is_bash = ctx.state.core.options.dialect == DialectId::Bash;
    let globignore_raw = is_bash
        .then(|| {
            ctx.state
                .core
                .interner
                .lookup(b"GLOBIGNORE")
                .and_then(|sym| ctx.state.core.scopes.get(sym))
                .and_then(|slot| slot.value.as_ref())
                .map(|v| v.to_scalar_bytes(b' '))
        })
        .flatten()
        .filter(|b| !b.is_empty());
    let globskipdots = !is_bash || ctx.state.get_bash_shopt("globskipdots").unwrap_or(true);
    let bash_sort = if is_bash {
        parse_bash_globsort(ctx.state)
    } else {
        None
    };

    let opts = GlobFsOpts {
        dotglob: ctx.state.core.options.glob_dot() || globignore_raw.is_some(),
        recursion: match (
            ctx.state.core.options.dialect,
            ctx.state.core.options.glob_star(),
        ) {
            (DialectId::Zsh, true) => Recursion::Prefix,
            (DialectId::Zsh, false) => Recursion::BeforeSlash,
            (_, true) => Recursion::Component,
            (_, false) => Recursion::Off,
        },
        pattern: PatternOpts::of(
            &ctx.state.syntax_view(),
            ctx.state.core.options.glob_nocase(),
        ),
        numeric_glob_sort: ctx.state.core.options.get(osh_core::OptId::NumericGlobSort),
        qualifiers: effective_quals,
        collate_locale: crate::expand::locale::effective_lc_collate(ctx.state),
        multibyte: crate::expand::locale::active_str_indexing(ctx).is_utf8(),
        bare_glob_qual: bare_qual,
        mark_dirs: ctx.state.core.options.get(osh_core::OptId::MarkDirs),
        bash_mode: is_bash,
        include_dot_entries: is_bash && globignore_raw.is_none() && !globskipdots,
        bash_sort,
        locale_ranges: is_bash && ctx.state.get_bash_shopt("globasciiranges") == Some(false),
    };
    let ignore_pats = globignore_raw
        .as_ref()
        .map(|raw| compile_globignore(raw.as_bytes(), opts.pattern, opts.multibyte))
        .unwrap_or_default();

    let state = &mut *ctx.state;
    let host = &mut *ctx.host;
    let res = expand_pathname_glob_with_eval(ctx.world, &pat_buf, opts, |world, cmd, cand| {
        let dialect = state.core.options.dialect;
        let policy = state.core.options;
        let sym_reply_upper = state.intern_str("REPLY");
        let sym_reply_lower = state.intern_str("reply");
        let _ = state.core.scopes.set_var(
            sym_reply_upper,
            Value::Scalar(cand.clone()),
            AssignScope::Default,
            &policy,
        );
        let _ = state.core.scopes.unset_var(sym_reply_lower);
        let status = match host.eval_bytes(state, world, dialect, cmd) {
            Ok(st) => st,
            Err(_) => return Ok(None),
        };
        if !status.is_success() {
            return Ok(None);
        }
        if let Some(slot) = state.core.scopes.get(sym_reply_lower)
            && let Some(val) = slot.value.as_ref()
        {
            return Ok(Some(val.as_slice_elements()));
        }
        let next = state
            .core
            .scopes
            .get(sym_reply_upper)
            .and_then(|s| s.value.as_ref())
            .map_or_else(|| cand.clone(), |v| v.to_scalar_bytes(b' '));
        Ok(Some(vec![next]))
    });

    match res {
        Ok(mut matches) => {
            if !ignore_pats.is_empty() {
                matches.retain(|m| !ignore_pats.iter().any(|p| p.is_match(m.as_bytes())));
                if matches.is_empty() {
                    return finish_nomatch(
                        ctx.state.core.options.dialect,
                        ctx.state.core.options.glob_nomatch(),
                        csh_tracker,
                        field,
                        &pat_buf,
                        out,
                    );
                }
            }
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
        Err(err) if err.context() == "nomatch" => finish_nomatch(
            ctx.state.core.options.dialect,
            ctx.state.core.options.glob_nomatch(),
            csh_tracker,
            field,
            &pat_buf,
            out,
        ),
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
        GlobPart::ZshQualifiers(_) => Ok(SmallBytes::empty()),
    }
}

/// Returns the text of `field` as a pattern, where quoted characters are escaped.
fn field_pattern(field: &[Segment]) -> Vec<u8> {
    let mut pattern = Vec::new();
    for segment in field {
        if segment.glob_eligible {
            pattern.extend_from_slice(segment.bytes.as_bytes());
        } else {
            escape_pattern_bytes(segment.bytes.as_bytes(), &mut pattern);
        }
    }
    pattern
}

/// Returns `true` if a word with the text `bytes` is a pattern that can match files.
pub(super) fn has_glob_meta(state: &ShellState, bytes: &[u8]) -> bool {
    let (extended_glob, ksh_glob) = (
        state.core.options.get(osh_core::OptId::ExtendedGlob),
        state.core.options.get(osh_core::OptId::KshGlob),
    );
    let is_zsh = state.core.options.dialect == DialectId::Zsh;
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
        if is_zsh && b == b'(' && !state.core.options.get(osh_core::OptId::ShGlob) {
            return true;
        }
        if is_zsh && b == b'<' && parse_numeric_range(bytes, i + 1).is_some() {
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
    // Only Zsh runs tilde expansion after parameter expansion; Bash/POSIX expand tildes earlier.
    if ctx.state.core.options.dialect != DialectId::Zsh
        || ctx.state.core.options.get(osh_core::OptId::ShFileExpansion)
    {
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
            && let Some(dir) = ctx.state.session.named_dirs.get(dir_name)
        {
            (dir.clone(), name_end)
        } else {
            return None;
        }
    };
    if rest_offset == b.len() && field.len() > 1 && !field[1].bytes.as_bytes().starts_with(b"/") {
        return None;
    }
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
