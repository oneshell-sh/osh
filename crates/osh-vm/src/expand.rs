//! Attributed 2-stage word expander with zero-sentinel quoting and Zsh fast path.

pub(crate) mod bash_ops;
pub(crate) mod bash_params;
mod bash_word;
mod dyn_dir;
pub(crate) mod exists;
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
pub(crate) mod var_ref;
pub(crate) mod zsh_flags;

pub use bash_ops::transform::expand_bash_prompt_escapes;
pub use prompt::{expand_prompt, expand_prompt_with_host};

use osh_core::{DialectId, NoMatchPolicy, SmallBytes};
use osh_hir::{GlobPart, HirUnit, WordExpr, WordId, WordPart, ZshGlobQualifier};
use osh_sys::OsWorld;

pub(crate) use bash_word::{AtomFragment, append_fragment_scalar, try_combine_fragments};
use bash_word::{
    append_fragment_pattern, append_fragment_pattern_sep, is_unquoted_bash_array_ref,
    split_fragment_with_ifs, starts_with_assign_literal, synthetic_decl_assign_parts,
    was_empty_check,
};

use crate::arith::eval_arith;
use crate::error::VmError;
use crate::expand::glob_ifs::{
    CshNullGlobTracker, concat_segments_literal, expand_brace, expand_field_glob,
    expand_parts_with_braces, expand_tilde, field_has_assign_eq, has_glob_meta,
    parts_have_brace_syntax, read_ifs, render_glob_part, render_zsh_qualifiers_literal,
    split_field_by_ifs, split_fields_by_ifs,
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
pub(crate) fn expand_command_argv_into<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    args: &[WordId],
    argv: &mut Vec<SmallBytes>,
) -> Result<(), VmError> {
    ctx.vm.cmd_subst_ran = false;
    let dialect = ctx.state.core.options.dialect;
    let mut suppress_all_glob = false;
    let mut decl_suppress_assign_glob = false;
    let mut csh_tracker = CshNullGlobTracker {
        active: dialect == DialectId::Zsh
            && ctx.state.core.options.glob_nomatch() != NoMatchPolicy::NullGlob
            && ctx.state.core.options.get(osh_core::OptId::CshNullGlob),
        any_nomatch: false,
        any_match: false,
    };
    argv.clear();
    argv.reserve(args.len());
    let mut unset_cmd_pos: Option<usize> = None;
    let mut unset_no_reexpand: Vec<usize> = Vec::new();
    let mut arr_cmd_pos: Option<usize> = None;
    let mut unquoted_arr_refs: Vec<usize> = Vec::new();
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
        let was_empty = argv.is_empty();
        let glob_mode = if suppress_all_glob {
            GlobMode::Disabled
        } else if decl_suppress_assign_glob {
            GlobMode::SuppressOnAssign
        } else {
            GlobMode::Normal
        };
        let word_parts = unit.word(word_id).map(|(w, _)| w.parts.as_slice());
        let is_unquoted_arr_ref = unset_cmd_pos.is_some()
            && dialect == DialectId::Bash
            && word_parts.is_some_and(is_unquoted_bash_array_ref);
        let has_unquoted_lbracket = arr_cmd_pos.is_some()
            && dialect == DialectId::Bash
            && word_parts.is_some_and(|parts| {
                parts.iter().any(|p| {
                    matches!(
                        p,
                        WordPart::Literal { bytes, quoted: false } if bytes.as_bytes().contains(&b'[')
                    )
                })
            });
        let prev_len = argv.len();
        expand_word_fields_with_glob_tracked(
            ctx,
            unit,
            word_id,
            glob_mode,
            Some(&mut csh_tracker),
            argv,
        )?;
        if is_unquoted_arr_ref
            && argv.len() == prev_len + 1
            && let Some(pos) = unset_cmd_pos
        {
            unset_no_reexpand.push(prev_len - pos - 1);
        }
        if has_unquoted_lbracket
            && argv.len() == prev_len + 1
            && let Some(pos) = arr_cmd_pos
        {
            unquoted_arr_refs.push(prev_len - pos - 1);
        }
        if dialect == DialectId::Bash
            && let Some(last) = argv.last()
            && (argv.len() == 1
                || (argv.len() == 2 && matches!(argv[0].as_bytes(), b"builtin" | b"command")))
        {
            if unset_cmd_pos.is_none() && last.as_bytes() == b"unset" {
                unset_cmd_pos = Some(argv.len() - 1);
            } else if arr_cmd_pos.is_none() && matches!(last.as_bytes(), b"read" | b"printf") {
                arr_cmd_pos = Some(argv.len() - 1);
            }
        }
        if was_empty_check(argv, was_empty, dialect, ctx.state) {
            decl_suppress_assign_glob = true;
        }
    }
    ctx.state.core.scopes.bash_unset_no_reexpand = unset_no_reexpand;
    ctx.state.core.scopes.bash_unquoted_array_refs = unquoted_arr_refs;
    if csh_tracker.active && csh_tracker.any_nomatch && !csh_tracker.any_match {
        return Err(VmError::Runtime("no match".to_owned()));
    }
    Ok(())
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
    let mut out = Vec::new();
    expand_word_fields_with_glob_tracked(ctx, unit, word_id, glob_mode, None, &mut out)?;
    Ok(out)
}

fn expand_word_fields_with_glob_tracked<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
    glob_mode: GlobMode,
    mut csh_tracker: Option<&mut CshNullGlobTracker>,
    out: &mut Vec<SmallBytes>,
) -> Result<(), VmError> {
    let word = &unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0;

    let effective_glob =
        if glob_mode == GlobMode::Disabled || !ctx.state.core.options.get(osh_core::OptId::Glob) {
            GlobMode::Disabled
        } else {
            glob_mode
        };

    if glob_mode == GlobMode::SuppressOnAssign {
        let dialect = ctx.state.core.options.dialect;
        if dialect == DialectId::Bash && starts_with_assign_literal(&word.parts) {
            out.push(bash_ops::expand_bash_word_scalar(ctx, unit, word_id)?);
            return Ok(());
        }
        if dialect == DialectId::Zsh
            && let Some(inner) = synthetic_decl_assign_parts(&word.parts)
        {
            out.push(expand_parts_scalar(ctx, unit, inner)?);
            return Ok(());
        }
    }

    if try_fast_word_into(ctx, unit, word, effective_glob, out)? {
        return Ok(());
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
    let mut after_split: Vec<Vec<Segment>> = Vec::new();
    let ksh_typeset_no_split = ctx.state.core.options.get(osh_core::OptId::KshTypeset)
        && (glob_mode == GlobMode::SuppressOnAssign
            || ctx.state.core.options.get(osh_core::OptId::MagicEqualSubst));
    let has_brace = !ctx.state.core.options.get(osh_core::OptId::IgnoreBraces)
        && parts_have_brace_syntax(&word.parts[part_start..]);
    if has_brace {
        let combined = expand_parts_with_braces(
            ctx,
            unit,
            fragments,
            &word.parts[part_start..],
            &mut qualifiers,
        )?;
        let ifs = read_ifs(ctx);
        after_split.reserve(combined.len());
        for mut field in combined {
            dyn_dir::try_apply_bash_assign_arg_tildes(ctx, &mut field);
            if ksh_typeset_no_split && field_has_assign_eq(&field) {
                after_split.push(field);
            } else {
                split_field_by_ifs(field, &ifs, &mut after_split);
            }
        }
    } else {
        let mut part_ifs: Vec<glob_ifs::IfsSpec> =
            Vec::with_capacity(word.parts[part_start..].len());
        let mut ifs_changed = false;
        for part in &word.parts[part_start..] {
            let ifs_here = read_ifs(ctx);
            if let Some(first) = part_ifs.first()
                && (ifs_here.bytes.as_bytes() != first.bytes.as_bytes()
                    || ifs_here.utf8 != first.utf8)
            {
                ifs_changed = true;
            }
            part_ifs.push(ifs_here);
            fragments.push(expand_part(ctx, unit, part, false, &mut qualifiers)?);
        }
        if !ifs_changed {
            let mut combined = try_combine_fragments(fragments)?;
            let ifs = read_ifs(ctx);
            for field in &mut combined {
                dyn_dir::try_apply_bash_assign_arg_tildes(ctx, field);
            }
            if ksh_typeset_no_split {
                after_split.reserve(combined.len());
                for field in combined {
                    if field_has_assign_eq(&field) {
                        after_split.push(field);
                    } else {
                        split_field_by_ifs(field, &ifs, &mut after_split);
                    }
                }
            } else {
                split_fields_by_ifs(
                    combined,
                    &ifs,
                    ctx.state.core.options.dialect,
                    &mut after_split,
                );
            }
        } else {
            let leading_frags = fragments.len().saturating_sub(part_ifs.len());
            let mut split_frags = Vec::with_capacity(fragments.len());
            for (idx, frag) in fragments.into_iter().enumerate() {
                let ifs = if idx < leading_frags {
                    &part_ifs[0]
                } else {
                    &part_ifs[idx - leading_frags]
                };
                split_frags.push(split_fragment_with_ifs(frag, ifs));
            }
            let combined = try_combine_fragments(split_frags)?;
            for mut field in combined {
                dyn_dir::try_apply_bash_assign_arg_tildes(ctx, &mut field);
                after_split.push(field);
            }
        }
    }

    let allow_equals = dyn_dir::allow_post_equals_subst(ctx, &word.parts, has_brace);
    out.reserve(after_split.len());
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
            expand_field_glob(ctx, &field, &qualifiers, csh_tracker.as_deref_mut(), out)?;
        }
    }
    Ok(())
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
                let bytes = truncate_posix_nul(ctx.state, bytes);
                return dyn_dir::expand_scalar_literal(ctx, &bytes, *quoted);
            }
            WordPart::Param(p) => return expand_param_scalar(ctx, unit, p, false),
            WordPart::Arith(a) => {
                let v = eval_arith(ctx, unit, *a)?;
                ctx.state.core.last_arith_val = match v {
                    crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                    _ => (v.to_int(), false, v.to_float()),
                };
                return Ok(v.to_small_bytes());
            }
            WordPart::DoubleQuoted(inner) => {
                if let Some(v) = try_expand_double_quoted_scalar(ctx, unit, inner)? {
                    return Ok(v);
                }
            }
            _ => {}
        }
    }

    expand_parts_scalar(ctx, unit, &word.parts)
}

fn expand_parts_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    parts: &[WordPart],
) -> Result<SmallBytes, VmError> {
    let sep = param::slice_ops::first_ifs_sep(ctx);
    let splice_sep = if !ctx.state.core.options.dialect.caps().zsh_ext {
        b" "
    } else {
        sep.as_bytes()
    };
    let mut qualifiers = Vec::new();
    let mut buf = Vec::new();
    for part in parts {
        if let WordPart::Param(p) = part {
            let s = expand_param_scalar(ctx, unit, p, false)?;
            buf.extend_from_slice(s.as_bytes());
        } else {
            let frag = expand_part(ctx, unit, part, true, &mut qualifiers)?;
            append_fragment_scalar(&frag, splice_sep, &mut buf);
        }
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

    let ifs_sep = if ctx.state.core.options.dialect == DialectId::Bash {
        Some(crate::expand::param::slice_ops::first_ifs_sep(ctx))
    } else {
        None
    };
    let mut qualifiers = Vec::new();
    let mut out = Vec::new();
    for part in &word.parts {
        let frag = expand_part(ctx, unit, part, false, &mut qualifiers)?;
        let sep: &[u8] = match &ifs_sep {
            Some(s)
                if !matches!(
                    part,
                    WordPart::Param(p) if crate::expand::param::keeps_elements_in_dquotes(unit, p)
                ) =>
            {
                s.as_bytes()
            }
            _ => b" ",
        };
        append_fragment_pattern_sep(&frag, sep, &mut out);
    }
    Ok(SmallBytes::from(out))
}

#[inline]
pub(crate) fn try_expand_double_quoted_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    inner: &[WordPart],
) -> Result<Option<SmallBytes>, VmError> {
    match inner {
        [] => Ok(Some(SmallBytes::empty())),
        [WordPart::Literal { bytes, .. }] => Ok(Some(truncate_posix_nul(ctx.state, bytes))),
        [WordPart::Param(p)] => Ok(Some(expand_param_scalar(ctx, unit, p, true)?)),
        [WordPart::Param(p), WordPart::Literal { bytes, .. }] => {
            let s = expand_param_scalar(ctx, unit, p, true)?;
            let tail = truncate_posix_nul(ctx.state, bytes);
            let mut buf = Vec::with_capacity(s.len() + tail.len());
            buf.extend_from_slice(s.as_bytes());
            buf.extend_from_slice(tail.as_bytes());
            Ok(Some(SmallBytes::from(buf)))
        }
        _ => Ok(None),
    }
}

#[inline]
pub(crate) fn truncate_posix_nul(state: &osh_state::ShellState, bytes: &SmallBytes) -> SmallBytes {
    if state.core.options.get(osh_core::OptId::PosixStrings)
        && let Some(nul) = bytes.as_bytes().iter().position(|&b| b == 0)
    {
        bytes.slice(..nul)
    } else {
        bytes.clone()
    }
}

fn try_fast_word_into<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word: &WordExpr,
    glob_mode: GlobMode,
    out: &mut Vec<SmallBytes>,
) -> Result<bool, VmError> {
    if word.concat_override.is_some() || word.parts.len() != 1 {
        return Ok(false);
    }

    match &word.parts[0] {
        WordPart::Literal { bytes, quoted } => {
            let raw = bytes.as_bytes();
            if !*quoted {
                let plain = !raw.is_empty()
                    && raw.iter().all(|&b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':')
                    });
                if plain {
                    out.push(bytes.clone());
                    return Ok(true);
                }
                let opts = ctx.state.core.options;
                if raw.starts_with(b"~[")
                    || (raw.starts_with(b"=")
                        && raw.len() > 1
                        && ctx.state.core.options.dialect == DialectId::Zsh
                        && opts.get(osh_core::OptId::Equals))
                    || (opts.get(osh_core::OptId::MagicEqualSubst) && raw.contains(&b'='))
                    || (ctx.state.core.options.dialect == DialectId::Bash
                        && raw.contains(&b'=')
                        && raw.contains(&b'~'))
                    || (glob_mode != GlobMode::Disabled
                        && opts.get(osh_core::OptId::BadPattern)
                        && raw.len() > 1
                        && raw.contains(&b'['))
                {
                    return Ok(false);
                }
            }
            let skip_glob = *quoted
                || glob_mode == GlobMode::Disabled
                || (glob_mode == GlobMode::SuppressOnAssign
                    && raw.iter().position(|&b| b == b'=').is_some_and(|p| p > 0))
                || !has_glob_meta(ctx.state, raw);
            if skip_glob {
                out.push(truncate_posix_nul(ctx.state, bytes));
                return Ok(true);
            }
            Ok(false)
        }
        WordPart::DoubleQuoted(inner) if inner.len() == 1 => match &inner[0] {
            WordPart::Literal { bytes, .. } => {
                out.push(truncate_posix_nul(ctx.state, bytes));
                Ok(true)
            }
            WordPart::Arith(a) => {
                let v = eval_arith(ctx, unit, *a)?;
                ctx.state.core.last_arith_val = match v {
                    crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                    _ => (v.to_int(), false, v.to_float()),
                };
                out.push(v.to_small_bytes());
                Ok(true)
            }
            _ => Ok(false),
        },
        WordPart::Arith(a)
            if !ctx.state.core.options.word_split_default()
                && !ctx.state.core.options.glob_on_expansion() =>
        {
            let v = eval_arith(ctx, unit, *a)?;
            ctx.state.core.last_arith_val = match v {
                crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                _ => (v.to_int(), false, v.to_float()),
            };
            out.push(v.to_small_bytes());
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub(super) fn expand_part<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    part: &WordPart,
    in_double_quotes: bool,
    qualifiers: &mut Vec<ZshGlobQualifier>,
) -> Result<WordFragment, VmError> {
    if ctx.state.core.sigint_abort {
        return Ok(WordFragment::Single(Vec::new()));
    }
    match part {
        WordPart::Literal { bytes, quoted } => {
            let is_quoted = *quoted || in_double_quotes;
            Ok(WordFragment::Single(vec![Segment {
                bytes: truncate_posix_nul(ctx.state, bytes),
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
            let is_bash_dq = !ctx.state.core.options.dialect.caps().zsh_ext;
            let mut sub_frags = Vec::with_capacity(inner.len());
            for sub in inner {
                let mut frag = expand_part(ctx, unit, sub, true, qualifiers)?;
                if is_bash_dq
                    && match sub {
                        WordPart::CmdSubst { .. } => true,
                        WordPart::Param(p) => matches!(p.op, osh_hir::ParamOp::None),
                        _ => false,
                    }
                    && let WordFragment::Single(ref mut segs) = frag
                    && segs.iter().all(|s| s.bytes.is_empty())
                {
                    segs.clear();
                }
                sub_frags.push(frag);
            }
            let fields = try_combine_fragments(sub_frags)?;
            if is_bash_dq && fields.is_empty() {
                Ok(WordFragment::Splice(Vec::new()))
            } else if fields.len() == 1 {
                let mut segs = fields.into_iter().next().unwrap_or_default();
                if is_bash_dq && segs.is_empty() {
                    segs.push(Segment {
                        bytes: SmallBytes::empty(),
                        quoted: true,
                        split_eligible: false,
                        glob_eligible: false,
                    });
                }
                Ok(WordFragment::Single(segs))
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
        WordPart::UnicodeEscape(ch) => locale::expand_unicode_escape(ctx, *ch),
        WordPart::Arith(arith_id) => {
            let v = eval_arith(ctx, unit, *arith_id)?;
            ctx.state.core.last_arith_val = match v {
                crate::arith::ArithVal::Float(f) => (v.to_int(), true, f),
                _ => (v.to_int(), false, v.to_float()),
            };
            let s = v.to_small_bytes();
            Ok(WordFragment::Single(vec![Segment {
                bytes: s,
                quoted: in_double_quotes,
                split_eligible: !in_double_quotes && ctx.state.core.options.word_split_default(),
                glob_eligible: !in_double_quotes && ctx.state.core.options.glob_on_expansion(),
            }]))
        }
        WordPart::CmdSubst { body, mode } => {
            let captured = ctx.exec_cmd_subst(unit, *body, *mode)?;
            Ok(WordFragment::Single(vec![Segment {
                bytes: captured,
                quoted: in_double_quotes,
                split_eligible: !in_double_quotes,
                glob_eligible: !in_double_quotes && ctx.state.core.options.glob_on_expansion(),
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
                if ctx.state.core.options.get(osh_core::OptId::BareGlobQual) {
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
