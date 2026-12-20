//! Traces `((…))` and the heads of loops and `case`.

use osh_core::{SmallBytes, Symbol};
use osh_hir::{ArithExpr, ArithId, HirUnit, LoopStmt, Stmt, StmtId, WordId};
use osh_state::ShellState;
use osh_sys::OsWorld;

use super::assign::source_of_word;
use super::{emit_line, is_xtrace_active, is_zsh, quote_xtrace_pattern};
use crate::arith::{ArithVal, arith_is_pure, eval_arith, str_eval};
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::ExecCtx;

/// Where an arithmetic expression stands, which decides how its trace looks.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ArithPlace {
    Command,
    ForClause,
}

/// Evaluates an arithmetic command or a clause of `for ((…))` and traces it.
pub(crate) fn eval_traced_arith<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    expr: ArithId,
    place: ArithPlace,
) -> Result<ArithVal, VmError> {
    if !is_xtrace_active(ctx.state) {
        return eval_arith(ctx, unit, expr);
    }
    let Some((node, span)) = unit.arith(expr) else {
        return eval_arith(ctx, unit, expr);
    };
    let expanded = match node {
        ArithExpr::Dynamic(word) => Some(expand_word_scalar(ctx, unit, *word)?),
        _ => None,
    };
    let text = match &expanded {
        Some(text) => text.clone(),
        None => {
            let source = SmallBytes::from_slice(unit.source_slice(*span).unwrap_or_default());
            if is_zsh(ctx.state) && source.as_bytes().contains(&b'$') && arith_is_pure(unit, expr) {
                ctx.host.expand_text(ctx.state, ctx.world, source)?
            } else {
                source
            }
        }
    };
    let text = match place {
        ArithPlace::Command => text.as_bytes(),
        ArithPlace::ForClause => text.as_bytes().trim_ascii_start(),
    };
    let body = if place == ArithPlace::ForClause && is_zsh(ctx.state) {
        text.to_vec()
    } else {
        [b"(( ", text, b" ))"].concat()
    };
    emit_line(ctx.state, ctx.world, ctx.host, &body);
    match expanded {
        Some(text) => str_eval::eval_arith_str_strict(ctx, text.as_bytes(), 0),
        None => eval_arith(ctx, unit, expr),
    }
}

/// Traces the head of `for` before each round, or that of `select`.
pub(crate) fn trace_loop_head<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    unit: &HirUnit,
    stmt: StmtId,
) {
    if !is_xtrace_active(state) || is_zsh(state) {
        return;
    }
    let (keyword, var, items) = match unit.stmt(stmt) {
        Some((Stmt::Loop(LoopStmt::ForIn { var, items, .. }), _)) => {
            (b"for ".as_slice(), var, items)
        }
        Some((Stmt::Loop(LoopStmt::Select { var, items, .. }), _)) => {
            (b"select ".as_slice(), var, items)
        }
        _ => return,
    };
    let mut body = keyword.to_vec();
    body.extend_from_slice(state.core.interner.try_resolve(*var).unwrap_or_default());
    body.extend_from_slice(b" in");
    match items {
        None => body.extend_from_slice(b" \"$@\""),
        Some(words) => {
            for &word in words {
                body.push(b' ');
                body.extend_from_slice(source_of_word(unit, word));
            }
        }
    }
    emit_line(state, world, host, &body);
}

/// Traces what Zsh assigns to a loop variable.
pub(crate) fn trace_loop_value<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    var: Symbol,
    value: &[u8],
) {
    if !is_xtrace_active(state) || !is_zsh(state) {
        return;
    }
    let mut body = state
        .core
        .interner
        .try_resolve(var)
        .unwrap_or_default()
        .to_vec();
    body.push(b'=');
    body.extend_from_slice(value);
    emit_line(state, world, host, &body);
}

/// Traces the head of `case` as Bash does.
pub(crate) fn trace_case_head<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word: WordId,
) {
    if !is_xtrace_active(ctx.state) || is_zsh(ctx.state) {
        return;
    }
    let body = [b"case ", source_of_word(unit, word), b" in"].concat();
    emit_line(ctx.state, ctx.world, ctx.host, &body);
}

/// Traces the arm of a `case` that Zsh tries.
pub(crate) fn trace_case_arm<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    word: &[u8],
    patterns: &[SmallBytes],
) {
    if !is_xtrace_active(ctx.state) || !is_zsh(ctx.state) {
        return;
    }
    let mut body = [b"case ", word, b" ("].concat();
    for (i, pattern) in patterns.iter().enumerate() {
        if i > 0 {
            body.push(b'|');
        }
        quote_xtrace_pattern(pattern.as_bytes(), &mut body);
    }
    body.push(b')');
    emit_line(ctx.state, ctx.world, ctx.host, &body);
}
