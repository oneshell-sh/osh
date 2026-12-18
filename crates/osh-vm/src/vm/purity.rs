//! Static HIR purity and live-alias analysis shared by zero-fork command-substitution,
//! pipeline, arithmetic, and conditional fast paths.

use osh_hir::{
    HirUnit, ParamOp, Stmt, StmtId, Subscript, WordId, WordPart, ZshModifier, ZshParamFlag,
};

/// Returns `true` when `body` contains a literal command or global-alias word matching a live
/// entry in `state.aliases`, so `$(...)` re-parses with runtime aliases (`C01 #36`, `C04 #26`, `D06 #33`).
pub(super) fn cmd_subst_needs_alias_reparse(
    unit: &HirUnit,
    body: StmtId,
    state: &osh_state::ShellState,
) -> bool {
    if state.aliases.is_empty() || state.syntax.alias_mode == osh_core::AliasMode::Disabled {
        return false;
    }
    stmt_matches_live_alias(unit, body, state)
}

fn stmt_matches_live_alias(unit: &HirUnit, stmt_id: StmtId, state: &osh_state::ShellState) -> bool {
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return false;
    };
    match stmt {
        Stmt::Simple(sc) => sc.args.iter().enumerate().any(|(idx, &wid)| {
            unit.word(wid).is_some_and(|(w, _)| {
                matches!(w.parts.as_slice(), [WordPart::Literal { bytes, quoted: false }]
                if state.interner.lookup(bytes.as_bytes()).is_some_and(|sym| {
                    (idx == 0 && state.aliases.get_normal(sym).is_some())
                        || state.aliases.get_global(sym).is_some()
                }))
            })
        }),
        Stmt::List { first, second, .. } => {
            stmt_matches_live_alias(unit, *first, state)
                || stmt_matches_live_alias(unit, *second, state)
        }
        Stmt::Pipeline { stages, .. } => stages
            .iter()
            .any(|&s| stmt_matches_live_alias(unit, s, state)),
        Stmt::Subshell { body, .. } | Stmt::Block { body, .. } => {
            stmt_matches_live_alias(unit, *body, state)
        }
        _ => false,
    }
}

pub(crate) fn word_is_pure_no_side_effect(unit: &HirUnit, word_id: WordId) -> bool {
    unit.word(word_id).is_some_and(|(w, _)| {
        w.parts
            .iter()
            .all(|part| part_is_pure_no_side_effect(unit, part))
    })
}

fn modifier_is_pure(unit: &HirUnit, modifier: &ZshModifier) -> bool {
    match modifier {
        ZshModifier::Repeat { inner, .. } | ZshModifier::WordApply { inner, .. } => {
            modifier_is_pure(unit, inner)
        }
        ZshModifier::Substitute {
            pattern,
            replacement,
            ..
        } => {
            word_is_pure_no_side_effect(unit, *pattern)
                && word_is_pure_no_side_effect(unit, *replacement)
        }
        _ => true,
    }
}

fn part_is_pure_no_side_effect(unit: &HirUnit, part: &WordPart) -> bool {
    match part {
        WordPart::Literal { .. } | WordPart::Tilde(_) | WordPart::Glob(_) => true,
        WordPart::DoubleQuoted(inner) => inner.iter().all(|p| part_is_pure_no_side_effect(unit, p)),
        WordPart::Param(p) => {
            let sub_ok = match &p.subscript {
                None | Some(Subscript::At | Subscript::Star) => true,
                Some(Subscript::Key(w)) => word_is_pure_no_side_effect(unit, *w),
                _ => false,
            };
            sub_ok
                && !p
                    .zsh_flags
                    .iter()
                    .any(|f| matches!(f, ZshParamFlag::EvalParam | ZshParamFlag::Raw(_)))
                && p.modifiers.iter().all(|m| modifier_is_pure(unit, m))
                && match &p.op {
                    ParamOp::None | ParamOp::Length | ParamOp::Keys { .. } => true,
                    ParamOp::Default { word, .. }
                    | ParamOp::Alternate { word, .. }
                    | ParamOp::Trim { pattern: word, .. } => {
                        word_is_pure_no_side_effect(unit, *word)
                    }
                    ParamOp::Replace {
                        pattern,
                        replacement,
                        ..
                    } => {
                        word_is_pure_no_side_effect(unit, *pattern)
                            && word_is_pure_no_side_effect(unit, *replacement)
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}
