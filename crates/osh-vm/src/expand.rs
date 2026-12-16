//! Attributed 2-stage word expander with zero-sentinel quoting and Zsh fast path.

mod glob_ifs;
mod lazy_params;
mod modifiers;
pub mod param;
mod zsh_flags;

use osh_core::SmallBytes;
use osh_hir::{GlobPart, HirUnit, WordExpr, WordId, WordPart, ZshGlobQualifier};
use osh_sys::OsWorld;

use crate::arith::eval_arith;
use crate::error::VmError;
use crate::expand::glob_ifs::{
    escape_pattern_bytes, expand_brace, expand_field_glob, expand_tilde, has_glob_meta, read_ifs,
    render_glob_part, split_field_by_ifs,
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
    let word = unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0
        .clone();

    if let Some(fast) = try_zsh_fast_path(ctx, unit, &word)? {
        return Ok(fast);
    }

    let mut qualifiers: Vec<ZshGlobQualifier> = Vec::new();
    let mut fragments: Vec<WordFragment> = Vec::with_capacity(word.parts.len());
    for part in &word.parts {
        fragments.push(expand_part(ctx, unit, part, false, &mut qualifiers)?);
    }

    let combined = combine_fragments(fragments);
    let ifs = read_ifs(ctx);
    let mut after_split: Vec<Vec<Segment>> = Vec::with_capacity(combined.len());
    for field in combined {
        split_field_by_ifs(field, &ifs, &mut after_split);
    }

    let mut out = Vec::with_capacity(after_split.len());
    for field in after_split {
        expand_field_glob(ctx, &field, &qualifiers, &mut out)?;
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
    let word = unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0
        .clone();

    if word.parts.len() == 1 {
        match &word.parts[0] {
            WordPart::Literal { bytes, .. } => return Ok(bytes.clone()),
            WordPart::Param(p) => return expand_param_scalar(ctx, unit, p),
            WordPart::Arith(a) => return Ok(eval_arith(ctx, unit, *a)?.to_small_bytes()),
            _ => {}
        }
    }

    let mut qualifiers = Vec::new();
    let mut buf = Vec::new();
    for part in &word.parts {
        let frag = expand_part(ctx, unit, part, true, &mut qualifiers)?;
        append_fragment_scalar(&frag, &mut buf);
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
    let word = unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0
        .clone();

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
            if *quoted
                || !has_glob_meta(
                    bytes.as_bytes(),
                    ctx.state.syntax.extended_glob,
                    ctx.state.syntax.ksh_glob,
                )
            {
                return Ok(Some(vec![bytes.clone()]));
            }
            Ok(None)
        }
        WordPart::DoubleQuoted(inner) if inner.len() == 1 => match &inner[0] {
            WordPart::Literal { bytes, .. } => Ok(Some(vec![bytes.clone()])),
            WordPart::Arith(a) => Ok(Some(vec![eval_arith(ctx, unit, *a)?.to_small_bytes()])),
            _ => Ok(None),
        },
        WordPart::Arith(a) => Ok(Some(vec![eval_arith(ctx, unit, *a)?.to_small_bytes()])),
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
            Ok(WordFragment::Single(vec![Segment {
                bytes: bytes.clone(),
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
            let s = eval_arith(ctx, unit, *arith_id)?.to_small_bytes();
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
                qualifiers.extend(qs.iter().cloned());
                return Ok(WordFragment::Single(Vec::new()));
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

/// Combines Stage 1 fragments preserving `Splice` vs `Cartesian` semantics.
#[must_use]
pub(crate) fn combine_fragments(fragments: Vec<WordFragment>) -> Vec<Vec<Segment>> {
    let mut branches: Vec<Vec<Vec<Segment>>> = vec![vec![Vec::new()]];
    let mut had_any_content = false;

    for frag in fragments {
        match frag {
            WordFragment::Single(segs) => {
                if !segs.is_empty() {
                    had_any_content = true;
                }
                for branch in &mut branches {
                    if branch.is_empty() {
                        branch.push(segs.clone());
                    } else if let Some(last) = branch.last_mut() {
                        last.extend(segs.iter().cloned());
                    }
                }
            }
            WordFragment::Splice(items) => {
                if items.is_empty() {
                    for branch in &mut branches {
                        if !had_any_content && branch.len() == 1 && branch[0].is_empty() {
                            branch.clear();
                        }
                    }
                } else {
                    had_any_content = true;
                    for branch in &mut branches {
                        if branch.is_empty() {
                            branch.extend(items.iter().cloned());
                        } else {
                            if let Some(last) = branch.last_mut() {
                                last.extend(items[0].iter().cloned());
                            }
                            for extra in &items[1..] {
                                branch.push(extra.clone());
                            }
                        }
                    }
                }
            }
            WordFragment::Cartesian {
                items,
                empty_annihilates,
            } => {
                if items.is_empty() {
                    if empty_annihilates {
                        branches.clear();
                    }
                } else {
                    had_any_content = true;
                    let mut next_branches = Vec::with_capacity(branches.len() * items.len());
                    for branch in &branches {
                        for item in &items {
                            let mut cloned = branch.clone();
                            if cloned.is_empty() {
                                cloned.push(item.clone());
                            } else if let Some(last) = cloned.last_mut() {
                                last.extend(item.iter().cloned());
                            }
                            next_branches.push(cloned);
                        }
                    }
                    branches = next_branches;
                }
            }
        }
    }

    branches.into_iter().flatten().collect()
}

fn append_fragment_scalar(frag: &WordFragment, buf: &mut Vec<u8>) {
    match frag {
        WordFragment::Single(segs) => {
            for s in segs {
                buf.extend_from_slice(s.bytes.as_bytes());
            }
        }
        WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => {
            for (idx, segs) in items.iter().enumerate() {
                if idx > 0 {
                    buf.push(b' ');
                }
                for s in segs {
                    buf.extend_from_slice(s.bytes.as_bytes());
                }
            }
        }
    }
}

fn append_fragment_pattern(frag: &WordFragment, buf: &mut Vec<u8>) {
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
    if s.quoted {
        escape_pattern_bytes(s.bytes.as_bytes(), buf);
    } else {
        buf.extend_from_slice(s.bytes.as_bytes());
    }
}
