//! Deferred Stage-A / Stage-B brace expansion so parameter/splice/`RC_EXPAND_PARAM` expansion
//! finishes before braces expand independently on each resulting word.

use osh_core::{DialectId, SmallBytes, is_ident_cont};
use osh_hir::{BraceExpr, HirUnit, ParamExpand, ParamOp, ParamTarget, WordPart, ZshGlobQualifier};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::bash_word::{
    MAX_CARTESIAN_ITEMS, cartesian_product_checked, try_combine_atoms, try_reserve_items,
};
use crate::expand::glob_ifs::brace::{
    expand_brace, expand_char_seq, expand_int_seq, try_parse_dynamic_brace_seq,
};
use crate::expand::{AtomFragment, Segment, WordFragment, expand_part};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

#[derive(Clone, Debug)]
enum WordAtom {
    Seg(Segment),
    BraceOpen(u32),
    BraceComma(u32),
    BraceClose(u32),
    DynBraceOpen(u32),
    DynBraceClose(u32),
    BraceSeq(Vec<Vec<Segment>>),
}

/// Returns `true` when `parts` contains a parsed `WordPart::Brace` or an unquoted literal
/// `{` followed by a later unquoted literal `}` (e.g., `{1..${#match}}` split across parts).
pub(crate) fn parts_have_brace_syntax(parts: &[WordPart]) -> bool {
    let mut saw_open = false;
    for part in parts {
        match part {
            WordPart::Brace(_) => return true,
            WordPart::Literal {
                bytes,
                quoted: false,
            } => {
                let raw = bytes.as_bytes();
                if saw_open && raw.contains(&b'}') {
                    return true;
                }
                if raw.contains(&b'{') {
                    saw_open = true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Expands word parts when at least one unquoted brace construct is present:
/// Stage A performs parameter/splice/`RC_EXPAND_PARAM` expansion while preserving brace markers;
/// Stage B expands matched braces left-to-right on each resulting word independently.
pub(crate) fn expand_parts_with_braces<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    prefix_frags: Vec<WordFragment>,
    parts: &[WordPart],
    qualifiers: &mut Vec<ZshGlobQualifier>,
) -> Result<Vec<Vec<Segment>>, VmError> {
    let mut atom_frags: Vec<AtomFragment<WordAtom>> =
        Vec::with_capacity(prefix_frags.len() + parts.len());
    for frag in prefix_frags {
        atom_frags.push(fragment_to_atom(frag));
    }
    let mut next_brace_id = 0u32;
    let mut open_dyn_ids: Vec<u32> = Vec::new();
    collect_part_atoms(
        ctx,
        unit,
        parts,
        qualifiers,
        &mut next_brace_id,
        &mut open_dyn_ids,
        &mut atom_frags,
    )?;
    let bash_mode = ctx.state.core.options.dialect == DialectId::Bash;
    let stage_a_words = try_combine_atoms(atom_frags)?;
    let mut out = Vec::new();
    try_reserve_items(&mut out, stage_a_words.len())?;
    for word_atoms in stage_a_words {
        let expanded = expand_braces_in_atoms(&word_atoms, bash_mode)?;
        if out
            .len()
            .checked_add(expanded.len())
            .is_none_or(|n| n > MAX_CARTESIAN_ITEMS)
        {
            return Err(VmError::Runtime(
                "brace expansion limit exceeded".to_owned(),
            ));
        }
        try_reserve_items(&mut out, expanded.len())?;
        out.extend(expanded);
    }
    Ok(out)
}

fn fragment_to_atom(frag: WordFragment) -> AtomFragment<WordAtom> {
    match frag {
        WordFragment::Single(segs) => {
            AtomFragment::Single(segs.into_iter().map(WordAtom::Seg).collect())
        }
        WordFragment::Splice(items) => AtomFragment::Splice(
            items
                .into_iter()
                .map(|w| w.into_iter().map(WordAtom::Seg).collect())
                .collect(),
        ),
        WordFragment::Cartesian {
            items,
            empty_annihilates,
        } => AtomFragment::Cartesian {
            items: items
                .into_iter()
                .map(|w| w.into_iter().map(WordAtom::Seg).collect())
                .collect(),
            empty_annihilates,
        },
    }
}

fn collect_part_atoms<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    parts: &[WordPart],
    qualifiers: &mut Vec<ZshGlobQualifier>,
    next_brace_id: &mut u32,
    open_dyn_ids: &mut Vec<u32>,
    out: &mut Vec<AtomFragment<WordAtom>>,
) -> Result<(), VmError> {
    let mut idx = 0usize;
    while idx < parts.len() {
        let part = &parts[idx];
        if ctx.state.core.options.dialect == DialectId::Bash
            && !ctx.state.core.options.get(osh_core::OptId::IgnoreBraces)
            && let WordPart::Param(param) = part
            && !param.braced
            && param.subscript.is_none()
            && param.op == ParamOp::None
            && let ParamTarget::Named(base_sym) = param.target
            && matches!(parts.get(idx + 1), Some(WordPart::Brace(_)))
            && !brace_starts_with_expansion(unit, &parts[idx + 1])
        {
            let mut run_end = idx + 2;
            while matches!(
                parts.get(run_end),
                Some(WordPart::Brace(_) | WordPart::Literal { quoted: false, .. })
            ) {
                run_end += 1;
            }
            let base_name = ctx
                .state
                .core
                .interner
                .try_resolve(base_sym)
                .map(<[u8]>::to_vec)
                .unwrap_or_default();
            let branches = expand_parts_with_braces(
                ctx,
                unit,
                Vec::new(),
                &parts[idx + 1..run_end],
                qualifiers,
            )?;
            let mut items = Vec::with_capacity(branches.len());
            for branch_segs in branches {
                let mut merged = base_name.clone();
                let mut seg_idx = 0usize;
                let mut byte_idx = 0usize;
                while let Some(seg) = branch_segs.get(seg_idx) {
                    if seg.quoted {
                        break;
                    }
                    let raw = seg.bytes.as_bytes();
                    let take = raw.iter().take_while(|&&b| is_ident_cont(b)).count();
                    merged.extend_from_slice(&raw[..take]);
                    if take < raw.len() {
                        byte_idx = take;
                        break;
                    }
                    seg_idx += 1;
                }
                let sym = ctx.state.intern(&merged);
                let merged_part = WordPart::Param(Box::new(ParamExpand::named(sym)));
                let frag = expand_part(ctx, unit, &merged_part, false, qualifiers)?;
                let mut item_atoms = match frag {
                    WordFragment::Single(segs) => segs.into_iter().map(WordAtom::Seg).collect(),
                    _ => fragment_to_atom_vec(frag),
                };
                if let Some(first) = branch_segs.get(seg_idx) {
                    if byte_idx < first.bytes.len() {
                        item_atoms.push(WordAtom::Seg(Segment {
                            bytes: first.bytes.slice(byte_idx..),
                            quoted: first.quoted,
                            split_eligible: first.split_eligible,
                            glob_eligible: first.glob_eligible,
                        }));
                    }
                    for seg in &branch_segs[seg_idx + 1..] {
                        item_atoms.push(WordAtom::Seg(seg.clone()));
                    }
                }
                items.push(item_atoms);
            }
            out.push(AtomFragment::Cartesian {
                items,
                empty_annihilates: false,
            });
            idx = run_end;
            continue;
        }
        if let WordPart::Literal {
            bytes,
            quoted: false,
        } = part
            && !ctx.state.core.options.get(osh_core::OptId::IgnoreBraces)
            && (bytes.as_bytes().contains(&b'{')
                || (!open_dyn_ids.is_empty() && bytes.as_bytes().contains(&b'}')))
        {
            let raw = bytes.as_bytes();
            let mut seg_start = 0usize;
            let mut atoms = Vec::new();
            for (i, &b) in raw.iter().enumerate() {
                if b == b'{' {
                    if i > seg_start {
                        atoms.push(WordAtom::Seg(Segment {
                            bytes: bytes.slice(seg_start..i),
                            quoted: false,
                            split_eligible: false,
                            glob_eligible: true,
                        }));
                    }
                    let id = *next_brace_id;
                    *next_brace_id += 1;
                    open_dyn_ids.push(id);
                    atoms.push(WordAtom::DynBraceOpen(id));
                    seg_start = i + 1;
                } else if b == b'}'
                    && let Some(id) = open_dyn_ids.pop()
                {
                    if i > seg_start {
                        atoms.push(WordAtom::Seg(Segment {
                            bytes: bytes.slice(seg_start..i),
                            quoted: false,
                            split_eligible: false,
                            glob_eligible: true,
                        }));
                    }
                    atoms.push(WordAtom::DynBraceClose(id));
                    seg_start = i + 1;
                }
            }
            if seg_start < raw.len() {
                atoms.push(WordAtom::Seg(Segment {
                    bytes: bytes.slice(seg_start..),
                    quoted: false,
                    split_eligible: false,
                    glob_eligible: true,
                }));
            }
            out.push(AtomFragment::Single(atoms));
            idx += 1;
            continue;
        }
        if let WordPart::Brace(brace) = part
            && !ctx.state.core.options.get(osh_core::OptId::IgnoreBraces)
        {
            match brace.as_ref() {
                BraceExpr::Alternation(words) => {
                    let id = *next_brace_id;
                    *next_brace_id += 1;
                    out.push(AtomFragment::Single(vec![WordAtom::BraceOpen(id)]));
                    for (idx, &word_id) in words.iter().enumerate() {
                        if idx > 0 {
                            out.push(AtomFragment::Single(vec![WordAtom::BraceComma(id)]));
                        }
                        let sub_parts = unit
                            .word(word_id)
                            .ok_or_else(|| {
                                VmError::Runtime(format!("invalid brace word {word_id}"))
                            })?
                            .0
                            .parts
                            .clone();
                        collect_part_atoms(
                            ctx,
                            unit,
                            &sub_parts,
                            qualifiers,
                            next_brace_id,
                            open_dyn_ids,
                            out,
                        )?;
                    }
                    out.push(AtomFragment::Single(vec![WordAtom::BraceClose(id)]));
                }
                BraceExpr::IntSeq { .. } | BraceExpr::CharSeq { .. } | BraceExpr::Ccl(_) => {
                    match expand_brace(ctx, unit, brace)? {
                        WordFragment::Cartesian { items, .. } => {
                            out.push(AtomFragment::Single(vec![WordAtom::BraceSeq(items)]));
                        }
                        other => out.push(fragment_to_atom(other)),
                    }
                }
            }
        } else {
            let frag = expand_part(ctx, unit, part, false, qualifiers)?;
            out.push(fragment_to_atom(frag));
        }
        idx += 1;
    }
    Ok(())
}

fn brace_starts_with_expansion(unit: &HirUnit, part: &WordPart) -> bool {
    let WordPart::Brace(brace) = part else {
        return false;
    };
    let BraceExpr::Alternation(words) = brace.as_ref() else {
        return false;
    };
    words.iter().any(|&wid| {
        unit.word(wid).is_some_and(|(w, _)| {
            matches!(
                w.parts.first(),
                Some(p) if !matches!(p, WordPart::Literal { quoted: false, .. } | WordPart::Brace(_))
            )
        })
    })
}

fn fragment_to_atom_vec(frag: WordFragment) -> Vec<WordAtom> {
    match frag {
        WordFragment::Single(segs) => segs.into_iter().map(WordAtom::Seg).collect(),
        WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => items
            .into_iter()
            .flat_map(|w| w.into_iter().map(WordAtom::Seg))
            .collect(),
    }
}

fn expand_braces_in_atoms(
    atoms: &[WordAtom],
    bash_mode: bool,
) -> Result<Vec<Vec<Segment>>, VmError> {
    let mut first_op: Option<(usize, Option<usize>)> = None;
    for (idx, atom) in atoms.iter().enumerate() {
        match atom {
            WordAtom::BraceSeq(_) => {
                first_op = Some((idx, None));
                break;
            }
            WordAtom::BraceOpen(id) => {
                if let Some(rel_close) = atoms[idx + 1..]
                    .iter()
                    .position(|a| matches!(a, WordAtom::BraceClose(cid) if cid == id))
                {
                    first_op = Some((idx, Some(idx + 1 + rel_close)));
                    break;
                }
            }
            WordAtom::DynBraceOpen(id) => {
                if let Some(rel_close) = atoms[idx + 1..]
                    .iter()
                    .position(|a| matches!(a, WordAtom::DynBraceClose(cid) if cid == id))
                {
                    first_op = Some((idx, Some(idx + 1 + rel_close)));
                    break;
                }
            }
            _ => {}
        }
    }

    let Some((op_idx, close_opt)) = first_op else {
        return Ok(vec![flatten_literal_atoms(atoms)]);
    };

    let prefix = flatten_literal_atoms(&atoms[..op_idx]);
    match close_opt {
        None => {
            let WordAtom::BraceSeq(items) = &atoms[op_idx] else {
                return Ok(vec![flatten_literal_atoms(atoms)]);
            };
            let suffixes = expand_braces_in_atoms(&atoms[op_idx + 1..], bash_mode)?;
            let total = cartesian_product_checked(items.len(), suffixes.len())?;
            let mut out = Vec::new();
            try_reserve_items(&mut out, total)?;
            for item in items {
                for suf in &suffixes {
                    let mut w = Vec::new();
                    try_reserve_items(&mut w, prefix.len() + item.len() + suf.len())?;
                    w.extend(prefix.iter().cloned());
                    w.extend(item.iter().cloned());
                    w.extend(suf.iter().cloned());
                    out.push(w);
                }
            }
            Ok(out)
        }
        Some(close_idx) => match atoms[op_idx] {
            WordAtom::DynBraceOpen(_) => {
                let inner_atoms = &atoms[op_idx + 1..close_idx];
                let has_inner_braces = inner_atoms.iter().any(|a| {
                    matches!(
                        a,
                        WordAtom::BraceOpen(_) | WordAtom::BraceSeq(_) | WordAtom::DynBraceOpen(_)
                    )
                });
                let suffixes = expand_braces_in_atoms(&atoms[close_idx + 1..], bash_mode)?;
                let mut items: Vec<Vec<Segment>> = Vec::new();
                if has_inner_braces {
                    let expanded_inner = expand_braces_in_atoms(inner_atoms, bash_mode)?;
                    for inside_segs in expanded_inner {
                        let mut lit = Vec::with_capacity(inside_segs.len() + 2);
                        lit.push(Segment {
                            bytes: SmallBytes::from_slice(b"{"),
                            quoted: false,
                            split_eligible: false,
                            glob_eligible: false,
                        });
                        lit.extend(inside_segs);
                        lit.push(Segment {
                            bytes: SmallBytes::from_slice(b"}"),
                            quoted: false,
                            split_eligible: false,
                            glob_eligible: false,
                        });
                        items.push(lit);
                    }
                } else {
                    let inside_segs = flatten_literal_atoms(inner_atoms);
                    let mut raw = Vec::new();
                    for s in &inside_segs {
                        raw.extend_from_slice(s.bytes.as_bytes());
                    }
                    if let Some(seq) = try_parse_dynamic_brace_seq(&raw, bash_mode) {
                        let reverse_neg = !bash_mode;
                        match seq {
                            BraceExpr::IntSeq {
                                start,
                                end,
                                step,
                                pad_width,
                            } => expand_int_seq(
                                start,
                                end,
                                step,
                                pad_width,
                                reverse_neg,
                                &mut items,
                            )?,
                            BraceExpr::CharSeq { start, end, step } => {
                                expand_char_seq(start, end, step, reverse_neg, &mut items)?;
                            }
                            _ => {}
                        }
                    }
                    if items.is_empty() {
                        let mut lit = Vec::with_capacity(inside_segs.len() + 2);
                        lit.push(Segment {
                            bytes: SmallBytes::from_slice(b"{"),
                            quoted: false,
                            split_eligible: false,
                            glob_eligible: false,
                        });
                        lit.extend(inside_segs);
                        lit.push(Segment {
                            bytes: SmallBytes::from_slice(b"}"),
                            quoted: false,
                            split_eligible: false,
                            glob_eligible: false,
                        });
                        items.push(lit);
                    }
                }
                let total = cartesian_product_checked(items.len(), suffixes.len())?;
                let mut out = Vec::new();
                try_reserve_items(&mut out, total)?;
                for item in items {
                    for suf in &suffixes {
                        let mut w = Vec::new();
                        try_reserve_items(&mut w, prefix.len() + item.len() + suf.len())?;
                        w.extend(prefix.iter().cloned());
                        w.extend(item.iter().cloned());
                        w.extend(suf.iter().cloned());
                        out.push(w);
                    }
                }
                Ok(out)
            }
            WordAtom::BraceOpen(id) => {
                let inside = &atoms[op_idx + 1..close_idx];
                let mut alts: Vec<&[WordAtom]> = Vec::new();
                let mut start = 0usize;
                for (i, atom) in inside.iter().enumerate() {
                    if matches!(atom, WordAtom::BraceComma(cid) if *cid == id) {
                        alts.push(&inside[start..i]);
                        start = i + 1;
                    }
                }
                alts.push(&inside[start..]);

                let suffixes = expand_braces_in_atoms(&atoms[close_idx + 1..], bash_mode)?;
                let mut out = Vec::new();
                for alt in alts {
                    let alt_words = expand_braces_in_atoms(alt, bash_mode)?;
                    let prod = cartesian_product_checked(alt_words.len(), suffixes.len())?;
                    if out
                        .len()
                        .checked_add(prod)
                        .is_none_or(|n| n > MAX_CARTESIAN_ITEMS)
                    {
                        return Err(VmError::Runtime(
                            "brace expansion limit exceeded".to_owned(),
                        ));
                    }
                    try_reserve_items(&mut out, prod)?;
                    for aw in alt_words {
                        for suf in &suffixes {
                            let mut w = Vec::new();
                            try_reserve_items(&mut w, prefix.len() + aw.len() + suf.len())?;
                            w.extend(prefix.iter().cloned());
                            w.extend(aw.iter().cloned());
                            w.extend(suf.iter().cloned());
                            out.push(w);
                        }
                    }
                }
                Ok(out)
            }
            _ => Ok(vec![flatten_literal_atoms(atoms)]),
        },
    }
}

fn flatten_literal_atoms(atoms: &[WordAtom]) -> Vec<Segment> {
    let mut out = Vec::with_capacity(atoms.len());
    for atom in atoms {
        match atom {
            WordAtom::Seg(s) => out.push(s.clone()),
            WordAtom::BraceOpen(_) | WordAtom::DynBraceOpen(_) => out.push(Segment {
                bytes: SmallBytes::from_slice(b"{"),
                quoted: false,
                split_eligible: false,
                glob_eligible: false,
            }),
            WordAtom::BraceComma(_) => out.push(Segment {
                bytes: SmallBytes::from_slice(b","),
                quoted: false,
                split_eligible: false,
                glob_eligible: false,
            }),
            WordAtom::BraceClose(_) | WordAtom::DynBraceClose(_) => out.push(Segment {
                bytes: SmallBytes::from_slice(b"}"),
                quoted: false,
                split_eligible: false,
                glob_eligible: false,
            }),
            WordAtom::BraceSeq(_) => {}
        }
    }
    out
}
