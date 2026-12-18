//! Attributed 2-stage word expander with zero-sentinel quoting and Zsh fast path.

pub(crate) mod bash_ops;
mod dyn_dir;
mod glob_ifs;
mod lazy_langinfo;
mod lazy_params;
mod lazy_tables;
pub(crate) mod locale;
mod modifiers;
mod modifiers_path;
pub mod param;
pub mod prompt;
mod prompt_date;
pub(crate) mod subscript;
mod var_format;
mod zsh_flags;

pub use prompt::{expand_prompt, expand_prompt_with_host};

use osh_core::{DialectId, NoMatchPolicy, SmallBytes};
use osh_hir::{GlobPart, HirUnit, WordExpr, WordId, WordPart, ZshGlobQualifier};
use osh_pattern::has_inline_qualifiers;
use osh_sys::OsWorld;

use crate::arith::eval_arith;
use crate::error::VmError;
use crate::expand::glob_ifs::{
    CshNullGlobTracker, concat_segments_literal, escape_pattern_bytes, expand_brace,
    expand_field_glob, expand_parts_with_braces, expand_tilde, field_has_assign_eq, has_glob_meta,
    parts_have_brace_syntax, read_ifs, render_glob_part, split_field_by_ifs,
};
use crate::expand::param::{expand_param, expand_param_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Single attributed byte segment produced during Stage 1 of word expansion.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Segment {
    pub bytes: SmallBytes,
    pub quoted: bool,
    pub split_eligible: bool,
    pub glob_eligible: bool,
}

/// Composable expansion result distinguishing scalar, splice (`$@`), and Cartesian (`{a,b}`, `${^a}`) modes.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum WordFragment {
    Single(Vec<Segment>),
    Splice(Vec<Vec<Segment>>),
    Cartesian {
        items: Vec<Vec<Segment>>,
        empty_annihilates: bool,
    },
}

/// Controls pathname globbing behavior during [`expand_word_fields_with_glob`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum GlobMode {
    /// Normal pathname globbing (honoring the `GLOB` / `noglob` shell option).
    Normal,
    /// Suppress all pathname globbing (`noglob` precommand modifier or `setopt noglob`).
    Disabled,
    /// Suppress pathname globbing for fields containing `=` (Zsh declaration builtins when
    /// `GLOB_ASSIGN` is off).
    SuppressOnAssign,
}

/// Expands a [`WordExpr`] in argument position into zero or more final fields.
///
/// Uses a zero-allocation Zsh fast path when `SH_WORD_SPLIT` and `GLOB_SUBST` are off
/// and the word contains no brace, glob, or multi-field constructs.
///
/// # Errors
///
/// Returns [`VmError`] on invalid HIR handles, failed arithmetic/command substitutions,
/// `nounset` violations, or Zsh `NOMATCH` glob failures.
pub fn expand_word_fields<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<Vec<SmallBytes>, VmError> {
    expand_word_fields_with_glob(ctx, unit, word_id, GlobMode::Normal)
}

/// Expands a simple command's argument list left-to-right, honoring Zsh `noglob`/`nocorrect`
/// precommand modifiers, declaration-builtin `GLOB_ASSIGN` suppression, and cross-word
/// `CSH_NULL_GLOB` aggregation.
pub(crate) fn expand_command_argv<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    args: &[WordId],
) -> Result<Vec<SmallBytes>, VmError> {
    ctx.vm.cmd_subst_ran = false;
    let dialect = ctx.state.policy.dialect;
    let mut suppress_all_glob = false;
    let mut decl_suppress_assign_glob = false;
    let mut csh_tracker = CshNullGlobTracker {
        active: dialect == DialectId::Zsh
            && ctx.state.policy.glob_nomatch != NoMatchPolicy::NullGlob
            && ctx.state.get_zsh_option("cshnullglob").unwrap_or(false),
        any_nomatch: false,
        any_match: false,
    };
    let mut argv: Vec<SmallBytes> = Vec::with_capacity(args.len());
    for &word_id in args {
        if argv.is_empty() && dialect == DialectId::Zsh {
            if is_unquoted_literal(unit, word_id, b"noglob") {
                suppress_all_glob = true;
                continue;
            }
            if is_unquoted_literal(unit, word_id, b"nocorrect") {
                continue;
            }
        }
        let glob_mode = if suppress_all_glob {
            GlobMode::Disabled
        } else if decl_suppress_assign_glob {
            GlobMode::SuppressOnAssign
        } else {
            GlobMode::Normal
        };
        let fields = expand_word_fields_with_glob_tracked(
            ctx,
            unit,
            word_id,
            glob_mode,
            Some(&mut csh_tracker),
        )?;
        let was_empty = argv.is_empty();
        argv.extend(fields);
        if was_empty
            && !argv.is_empty()
            && (dialect == DialectId::Zsh || ctx.state.syntax.ksh_typeset)
            && crate::vm::exec::is_zsh_decl_builtin(argv[0].as_bytes())
            && !ctx.state.hot_opt(osh_state::HotOptions::GLOB_ASSIGN)
        {
            decl_suppress_assign_glob = true;
        }
    }
    if csh_tracker.active && csh_tracker.any_nomatch && !csh_tracker.any_match {
        return Err(VmError::Runtime("no match".to_owned()));
    }
    Ok(argv)
}

fn is_unquoted_literal(unit: &HirUnit, word_id: WordId, expected: &[u8]) -> bool {
    unit.word(word_id).is_some_and(|(w, _)| {
        matches!(
            w.parts.as_slice(),
            [WordPart::Literal { bytes, quoted: false }] if bytes.as_bytes() == expected
        )
    })
}

/// Expands a [`WordExpr`] in argument position with an explicit [`GlobMode`].
pub(crate) fn expand_word_fields_with_glob<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
    glob_mode: GlobMode,
) -> Result<Vec<SmallBytes>, VmError> {
    expand_word_fields_with_glob_tracked(ctx, unit, word_id, glob_mode, None)
}

fn expand_word_fields_with_glob_tracked<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
    glob_mode: GlobMode,
    mut csh_tracker: Option<&mut CshNullGlobTracker>,
) -> Result<Vec<SmallBytes>, VmError> {
    let word = &unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0;

    let effective_glob =
        if glob_mode == GlobMode::Disabled || !ctx.state.hot_opt(osh_state::HotOptions::GLOB) {
            GlobMode::Disabled
        } else {
            glob_mode
        };

    if let Some(fast) = try_zsh_fast_path(ctx, unit, word, effective_glob)? {
        return Ok(fast);
    }

    let mut qualifiers: Vec<ZshGlobQualifier> = Vec::new();
    let mut fragments: Vec<WordFragment> = Vec::with_capacity(word.parts.len());
    let mut part_start = 0usize;
    if let Some((dyn_name, tail, consumed)) = dyn_dir::extract_dyn_tilde_prefix(&word.parts) {
        part_start = consumed;
        if let Some(dir) = dyn_dir::expand_dynamic_named_dir(ctx, &dyn_name)? {
            let mut segs = vec![Segment {
                bytes: dir,
                quoted: true,
                split_eligible: false,
                glob_eligible: false,
            }];
            if !tail.is_empty() {
                segs.push(Segment {
                    bytes: SmallBytes::from(tail),
                    quoted: false,
                    split_eligible: false,
                    glob_eligible: true,
                });
            }
            fragments.push(WordFragment::Single(segs));
        } else {
            let mut lit = Vec::with_capacity(dyn_name.len() + 3 + tail.len());
            lit.extend_from_slice(b"~[");
            lit.extend_from_slice(&dyn_name);
            lit.push(b']');
            lit.extend_from_slice(&tail);
            fragments.push(WordFragment::Single(vec![Segment {
                bytes: SmallBytes::from(lit),
                quoted: true,
                split_eligible: false,
                glob_eligible: false,
            }]));
        }
    }
    let has_brace =
        !ctx.state.syntax.ignore_braces && parts_have_brace_syntax(&word.parts[part_start..]);
    let combined = if has_brace {
        expand_parts_with_braces(
            ctx,
            unit,
            fragments,
            &word.parts[part_start..],
            &mut qualifiers,
        )?
    } else {
        for part in &word.parts[part_start..] {
            fragments.push(expand_part(ctx, unit, part, false, &mut qualifiers)?);
        }
        combine_fragments(fragments)
    };
    let ifs = read_ifs(ctx);
    let ksh_typeset_no_split = ctx.state.syntax.ksh_typeset
        && (glob_mode == GlobMode::SuppressOnAssign
            || ctx.state.hot_opt(osh_state::HotOptions::MAGIC_EQUAL_SUBST));
    let mut after_split: Vec<Vec<Segment>> = Vec::with_capacity(combined.len());
    for field in combined {
        if ksh_typeset_no_split && field_has_assign_eq(&field) {
            after_split.push(field);
        } else {
            split_field_by_ifs(field, &ifs, &mut after_split);
        }
    }

    let allow_equals = dyn_dir::allow_post_equals_subst(ctx, &word.parts, has_brace);
    let mut out = Vec::with_capacity(after_split.len());
    for mut field in after_split {
        if allow_equals {
            dyn_dir::try_apply_equals_subst(ctx, &mut field)?;
        }
        dyn_dir::try_apply_magic_equal_subst(ctx, &mut field);
        let suppress = effective_glob == GlobMode::Disabled
            || (effective_glob == GlobMode::SuppressOnAssign && field_has_assign_eq(&field));
        if suppress {
            out.push(concat_segments_literal(&field));
        } else {
            expand_field_glob(
                ctx,
                &field,
                &qualifiers,
                csh_tracker.as_deref_mut(),
                &mut out,
            )?;
        }
    }
    Ok(out)
}

/// Expands a [`WordExpr`] into a single scalar byte string (assignments, redirs, case, cond).
///
/// # Errors
///
/// Returns [`VmError`] if any embedded parameter, arithmetic, or command substitution fails.
pub fn expand_word_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    let word = &unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0;

    if word.parts.len() == 1 {
        match &word.parts[0] {
            WordPart::Literal { bytes, quoted } => {
                return dyn_dir::expand_scalar_literal(ctx, bytes, *quoted);
            }
            WordPart::Param(p) => return expand_param_scalar(ctx, unit, p),
            WordPart::Arith(a) => {
                let v = eval_arith(ctx, unit, *a)?;
                ctx.state.last_arith_val = match v {
                    crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                    _ => (v.to_int(), false, v.to_float()),
                };
                return Ok(v.to_small_bytes());
            }
            _ => {}
        }
    }

    let sep = param::slice_ops::first_ifs_sep(ctx);
    let mut qualifiers = Vec::new();
    let mut buf = Vec::new();
    for part in &word.parts {
        let frag = expand_part(ctx, unit, part, true, &mut qualifiers)?;
        append_fragment_scalar(&frag, sep, &mut buf);
    }
    Ok(SmallBytes::from(buf))
}

/// Expands a [`WordExpr`] into pattern bytes for `osh-pattern`, escaping quoted glob metacharacters.
///
/// # Errors
///
/// Returns [`VmError`] if any embedded expansion fails.
pub fn expand_word_pattern<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    let word = &unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0;

    let mut qualifiers = Vec::new();
    let mut out = Vec::new();
    for part in &word.parts {
        let frag = expand_part(ctx, unit, part, false, &mut qualifiers)?;
        append_fragment_pattern(&frag, &mut out);
    }
    Ok(SmallBytes::from(out))
}

fn try_zsh_fast_path<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word: &WordExpr,
    glob_mode: GlobMode,
) -> Result<Option<Vec<SmallBytes>>, VmError> {
    if ctx.state.policy.word_split_default
        || ctx.state.policy.glob_on_expansion
        || word.concat_override.is_some()
        || word.parts.len() != 1
    {
        return Ok(None);
    }

    match &word.parts[0] {
        WordPart::Literal { bytes, quoted } => {
            if !*quoted {
                let raw = bytes.as_bytes();
                if raw.starts_with(b"=")
                    && raw.len() > 1
                    && ctx.state.policy.dialect == DialectId::Zsh
                    && ctx.state.hot_opt(osh_state::HotOptions::EQUALS)
                {
                    return Ok(None);
                }
                if ctx.state.hot_opt(osh_state::HotOptions::MAGIC_EQUAL_SUBST)
                    && raw.contains(&b'=')
                {
                    return Ok(None);
                }
                if glob_mode != GlobMode::Disabled
                    && ctx.state.hot_opt(osh_state::HotOptions::BAD_PATTERN)
                    && raw.len() > 1
                    && raw.contains(&b'[')
                {
                    return Ok(None);
                }
            }
            let bare_qual = ctx.state.policy.dialect == DialectId::Zsh
                && ctx.state.get_zsh_option("bareglobqual").unwrap_or(true);
            let has_bare_qual = ctx.state.policy.dialect == DialectId::Zsh
                && bytes.as_bytes().ends_with(b")")
                && has_inline_qualifiers(bytes.as_bytes(), ctx.state.syntax.ksh_glob, bare_qual);
            let skip_glob = *quoted
                || glob_mode == GlobMode::Disabled
                || (glob_mode == GlobMode::SuppressOnAssign
                    && bytes
                        .as_bytes()
                        .iter()
                        .position(|&b| b == b'=')
                        .is_some_and(|p| p > 0))
                || (!has_glob_meta(
                    bytes.as_bytes(),
                    ctx.state.syntax.extended_glob,
                    ctx.state.syntax.ksh_glob,
                ) && !has_bare_qual);
            if skip_glob {
                if ctx.state.syntax.posix_strings
                    && let Some(nul) = bytes.as_bytes().iter().position(|&b| b == 0)
                {
                    return Ok(Some(vec![bytes.slice(..nul)]));
                }
                return Ok(Some(vec![bytes.clone()]));
            }
            Ok(None)
        }
        WordPart::DoubleQuoted(inner) if inner.len() == 1 => match &inner[0] {
            WordPart::Literal { bytes, .. } => Ok(Some(vec![bytes.clone()])),
            WordPart::Arith(a) => {
                let v = eval_arith(ctx, unit, *a)?;
                ctx.state.last_arith_val = match v {
                    crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                    _ => (v.to_int(), false, v.to_float()),
                };
                Ok(Some(vec![v.to_small_bytes()]))
            }
            _ => Ok(None),
        },
        WordPart::Arith(a) => {
            let v = eval_arith(ctx, unit, *a)?;
            ctx.state.last_arith_val = match v {
                crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                _ => (v.to_int(), false, v.to_float()),
            };
            Ok(Some(vec![v.to_small_bytes()]))
        }
        _ => Ok(None),
    }
}

pub(super) fn expand_part<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    part: &WordPart,
    in_double_quotes: bool,
    qualifiers: &mut Vec<ZshGlobQualifier>,
) -> Result<WordFragment, VmError> {
    match part {
        WordPart::Literal { bytes, quoted } => {
            let is_quoted = *quoted || in_double_quotes;
            let eff_bytes = if ctx.state.syntax.posix_strings
                && let Some(nul) = bytes.as_bytes().iter().position(|&b| b == 0)
            {
                bytes.slice(..nul)
            } else {
                bytes.clone()
            };
            Ok(WordFragment::Single(vec![Segment {
                bytes: eff_bytes,
                quoted: is_quoted,
                split_eligible: false,
                glob_eligible: !is_quoted,
            }]))
        }
        WordPart::DoubleQuoted(inner) => {
            if inner.is_empty() {
                return Ok(WordFragment::Single(vec![Segment {
                    bytes: SmallBytes::empty(),
                    quoted: true,
                    split_eligible: false,
                    glob_eligible: false,
                }]));
            }
            let mut sub_frags = Vec::with_capacity(inner.len());
            for sub in inner {
                sub_frags.push(expand_part(ctx, unit, sub, true, qualifiers)?);
            }
            let fields = combine_fragments(sub_frags);
            if fields.len() == 1 {
                Ok(WordFragment::Single(
                    fields.into_iter().next().unwrap_or_default(),
                ))
            } else {
                Ok(WordFragment::Splice(fields))
            }
        }
        WordPart::Tilde(prefix) => {
            let expanded = expand_tilde(ctx, prefix);
            Ok(WordFragment::Single(vec![Segment {
                bytes: expanded,
                quoted: true,
                split_eligible: false,
                glob_eligible: false,
            }]))
        }
        WordPart::Brace(brace) => expand_brace(ctx, unit, brace),
        WordPart::Param(p) => expand_param(ctx, unit, p, in_double_quotes),
        WordPart::Arith(arith_id) => {
            let v = eval_arith(ctx, unit, *arith_id)?;
            ctx.state.last_arith_val = match v {
                crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                _ => (v.to_int(), false, v.to_float()),
            };
            let s = v.to_small_bytes();
            Ok(WordFragment::Single(vec![Segment {
                bytes: s,
                quoted: in_double_quotes,
                split_eligible: !in_double_quotes && ctx.state.policy.word_split_default,
                glob_eligible: !in_double_quotes && ctx.state.policy.glob_on_expansion,
            }]))
        }
        WordPart::CmdSubst { body, mode } => {
            let captured = ctx.exec_cmd_subst(unit, *body, *mode)?;
            Ok(WordFragment::Single(vec![Segment {
                bytes: captured,
                quoted: in_double_quotes,
                split_eligible: !in_double_quotes,
                glob_eligible: !in_double_quotes && ctx.state.policy.glob_on_expansion,
            }]))
        }
        WordPart::ProcSubst { dir, body } => {
            let path = ctx.exec_proc_subst(unit, *dir, *body)?;
            Ok(WordFragment::Single(vec![Segment {
                bytes: path,
                quoted: true,
                split_eligible: false,
                glob_eligible: false,
            }]))
        }
        WordPart::Glob(gp) => {
            if let GlobPart::ZshQualifiers(qs) = gp {
                if ctx.state.get_zsh_option("bareglobqual").unwrap_or(true) {
                    qualifiers.extend(qs.iter().cloned());
                    return Ok(WordFragment::Single(Vec::new()));
                }
                let rendered = render_zsh_qualifiers_literal(qs);
                return Ok(WordFragment::Single(vec![Segment {
                    bytes: rendered,
                    quoted: in_double_quotes,
                    split_eligible: false,
                    glob_eligible: !in_double_quotes,
                }]));
            }
            let rendered = render_glob_part(ctx, unit, gp)?;
            Ok(WordFragment::Single(vec![Segment {
                bytes: rendered,
                quoted: in_double_quotes,
                split_eligible: false,
                glob_eligible: !in_double_quotes,
            }]))
        }
    }
}

fn render_zsh_qualifiers_literal(qs: &[ZshGlobQualifier]) -> SmallBytes {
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

/// Generic fragment representation shared by Stage-A segment and deferred-brace combination.
pub(crate) enum AtomFragment<T> {
    Single(Vec<T>),
    Splice(Vec<Vec<T>>),
    Cartesian {
        items: Vec<Vec<T>>,
        empty_annihilates: bool,
    },
}

/// Combines Stage 1 fragments preserving `Splice` vs `Cartesian` semantics.
#[must_use]
pub(crate) fn combine_fragments(fragments: Vec<WordFragment>) -> Vec<Vec<Segment>> {
    let atom_frags = fragments
        .into_iter()
        .map(|f| match f {
            WordFragment::Single(s) => AtomFragment::Single(s),
            WordFragment::Splice(items) => AtomFragment::Splice(items),
            WordFragment::Cartesian {
                items,
                empty_annihilates,
            } => AtomFragment::Cartesian {
                items,
                empty_annihilates,
            },
        })
        .collect();
    combine_atoms(atom_frags)
}

/// Combines Stage-A fragments with Zsh splice + `RC_EXPAND_PARAM` semantics:
/// leading splice elements finalize before later Cartesian products, while active Cartesian
/// elements attach to the first element of a following splice before trailing elements emit.
#[must_use]
pub(crate) fn combine_atoms<T: Clone>(fragments: Vec<AtomFragment<T>>) -> Vec<Vec<T>> {
    let mut done: Vec<Vec<T>> = Vec::new();
    let mut active: Vec<Vec<T>> = vec![Vec::new()];
    let mut had_any_content = false;
    let mut annihilated = false;

    for frag in fragments {
        match frag {
            AtomFragment::Single(segs) => {
                if !segs.is_empty() {
                    had_any_content = true;
                }
                if !annihilated {
                    if active.is_empty() {
                        if !segs.is_empty() {
                            active.push(segs);
                        }
                    } else {
                        for word in &mut active {
                            word.extend(segs.iter().cloned());
                        }
                    }
                }
            }
            AtomFragment::Splice(items) => {
                if items.is_empty() {
                    if !had_any_content
                        && done.is_empty()
                        && active.len() == 1
                        && active[0].is_empty()
                    {
                        active.clear();
                    }
                } else {
                    had_any_content = true;
                    if !annihilated {
                        if active.is_empty() {
                            active.push(items[0].clone());
                        } else {
                            for word in &mut active {
                                word.extend(items[0].iter().cloned());
                            }
                        }
                    }
                    if items.len() > 1 {
                        done.append(&mut active);
                        for extra in &items[1..items.len() - 1] {
                            done.push(extra.clone());
                        }
                        active.push(items[items.len() - 1].clone());
                        annihilated = false;
                    }
                }
            }
            AtomFragment::Cartesian {
                items,
                empty_annihilates,
            } => {
                if items.is_empty() {
                    if empty_annihilates {
                        active.clear();
                        annihilated = true;
                    }
                } else {
                    had_any_content = true;
                    if !annihilated {
                        if active.is_empty() {
                            active = items;
                        } else {
                            let mut next = Vec::with_capacity(active.len() * items.len());
                            for base in &active {
                                for item in &items {
                                    let mut merged = Vec::with_capacity(base.len() + item.len());
                                    merged.extend(base.iter().cloned());
                                    merged.extend(item.iter().cloned());
                                    next.push(merged);
                                }
                            }
                            active = next;
                        }
                    }
                }
            }
        }
    }

    done.extend(active);
    done
}

pub(super) fn append_fragment_scalar(frag: &WordFragment, sep: Option<u8>, buf: &mut Vec<u8>) {
    match frag {
        WordFragment::Single(segs) => {
            for s in segs {
                buf.extend_from_slice(s.bytes.as_bytes());
            }
        }
        WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => {
            for (idx, segs) in items.iter().enumerate() {
                if idx > 0
                    && let Some(b) = sep
                {
                    buf.push(b);
                }
                for s in segs {
                    buf.extend_from_slice(s.bytes.as_bytes());
                }
            }
        }
    }
}

pub(super) fn append_fragment_pattern(frag: &WordFragment, buf: &mut Vec<u8>) {
    match frag {
        WordFragment::Single(segs) => {
            for s in segs {
                emit_pattern_segment(s, buf);
            }
        }
        WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => {
            for (idx, segs) in items.iter().enumerate() {
                if idx > 0 {
                    buf.push(b' ');
                }
                for s in segs {
                    emit_pattern_segment(s, buf);
                }
            }
        }
    }
}

fn emit_pattern_segment(s: &Segment, buf: &mut Vec<u8>) {
    if !s.glob_eligible {
        escape_pattern_bytes(s.bytes.as_bytes(), buf);
    } else {
        buf.extend_from_slice(s.bytes.as_bytes());
    }
}
