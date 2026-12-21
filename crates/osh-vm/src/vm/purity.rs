//! Static HIR purity and live-alias analysis shared by zero-fork command-substitution,
//! pipeline, arithmetic, and conditional fast paths.

use osh_core::DialectId;
use osh_hir::{
    HirUnit, ParamExpand, ParamOp, ParamTarget, Stmt, StmtId, Subscript, WordId, WordPart,
    ZshModifier,
};
use osh_state::ShellState;

/// Returns `true` when `body` contains a literal command or global-alias word matching a live
/// entry in `state.aliases`, so `$(...)` re-parses with runtime aliases (`C01 #36`, `C04 #26`, `D06 #33`).
pub(super) fn cmd_subst_needs_alias_reparse(
    unit: &HirUnit,
    body: StmtId,
    state: &osh_state::ShellState,
) -> bool {
    if state.core.aliases.is_empty()
        || state.core.options.alias_mode() == osh_core::AliasMode::Disabled
    {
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
                if state.core.interner.lookup(bytes.as_bytes()).is_some_and(|sym| {
                    (idx == 0 && state.core.aliases.get_normal(sym).is_some())
                        || state.core.aliases.get_global(sym).is_some()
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

pub(crate) fn is_inproc_pure_builtin(cmd: &[u8]) -> bool {
    matches!(
        cmd,
        b":" | b"true"
            | b"false"
            | b"echo"
            | b"printf"
            | b"type"
            | b"whence"
            | b"which"
            | b"test"
            | b"["
            | b"setopt"
            | b"unsetopt"
            | b"typeset"
            | b"local"
            | b"export"
            | b"unset"
            | b"set"
            | b"shift"
    )
}

pub(crate) fn word_is_pure_no_side_effect(unit: &HirUnit, word_id: WordId) -> bool {
    unit.word(word_id).is_some_and(|(w, _)| {
        w.parts
            .iter()
            .all(|part| part_is_pure_no_side_effect(unit, part))
    })
}

/// Returns `true` when `word_id` is pure and cannot observe the child PID (`BASHPID` in Bash)
/// during zero-fork in-process subshell or command-substitution execution.
pub(crate) fn word_is_pure_in_subshell(
    unit: &HirUnit,
    word_id: WordId,
    state: &ShellState,
) -> bool {
    if !word_is_pure_no_side_effect(unit, word_id) {
        return false;
    }
    if state.core.options.dialect != DialectId::Bash {
        return true;
    }
    let bashpid = state.core.interner.lookup(b"BASHPID");
    word_avoids_bashpid(unit, word_id, state, bashpid)
}

fn word_avoids_bashpid(
    unit: &HirUnit,
    word_id: WordId,
    state: &ShellState,
    bashpid: Option<osh_core::Symbol>,
) -> bool {
    unit.word(word_id).is_some_and(|(w, _)| {
        w.parts
            .iter()
            .all(|part| part_avoids_bashpid(unit, part, state, bashpid))
    })
}

fn modifier_avoids_bashpid(
    unit: &HirUnit,
    modifier: &ZshModifier,
    state: &ShellState,
    bashpid: Option<osh_core::Symbol>,
) -> bool {
    match modifier {
        ZshModifier::Repeat { inner, .. } | ZshModifier::WordApply { inner, .. } => {
            modifier_avoids_bashpid(unit, inner, state, bashpid)
        }
        ZshModifier::Substitute {
            pattern,
            replacement,
            ..
        } => {
            word_avoids_bashpid(unit, *pattern, state, bashpid)
                && word_avoids_bashpid(unit, *replacement, state, bashpid)
        }
        _ => true,
    }
}

fn param_avoids_bashpid(
    unit: &HirUnit,
    param: &ParamExpand,
    state: &ShellState,
    bashpid: Option<osh_core::Symbol>,
) -> bool {
    let target_ok = match &param.target {
        ParamTarget::Indirect(_) => false,
        ParamTarget::Named(sym) => {
            bashpid != Some(*sym) && state.core.scopes.lookup_nameref_cell(*sym).is_none()
        }
        ParamTarget::Nested(inner) => param_avoids_bashpid(unit, inner, state, bashpid),
        ParamTarget::Positional(_) | ParamTarget::Special(_) => true,
    };
    if !target_ok {
        return false;
    }
    let sub_ok = match &param.subscript {
        Some(Subscript::Key(w)) => word_avoids_bashpid(unit, *w, state, bashpid),
        _ => true,
    };
    sub_ok
        && param
            .modifiers
            .iter()
            .all(|m| modifier_avoids_bashpid(unit, m, state, bashpid))
        && match &param.op {
            ParamOp::Default { word, .. }
            | ParamOp::Alternate { word, .. }
            | ParamOp::Trim { pattern: word, .. } => {
                word_avoids_bashpid(unit, *word, state, bashpid)
            }
            ParamOp::Replace {
                pattern,
                replacement,
                ..
            } => {
                word_avoids_bashpid(unit, *pattern, state, bashpid)
                    && word_avoids_bashpid(unit, *replacement, state, bashpid)
            }
            _ => true,
        }
}

fn part_avoids_bashpid(
    unit: &HirUnit,
    part: &WordPart,
    state: &ShellState,
    bashpid: Option<osh_core::Symbol>,
) -> bool {
    match part {
        WordPart::DoubleQuoted(inner) => inner
            .iter()
            .all(|p| part_avoids_bashpid(unit, p, state, bashpid)),
        WordPart::Param(p) => param_avoids_bashpid(unit, p, state, bashpid),
        _ => true,
    }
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
                && p.flags().is_pure()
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
