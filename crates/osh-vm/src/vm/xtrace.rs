//! Zsh `XTRACE` (`set -x` / `setopt xtrace` / `functions -t`/`-T`) trace emission.

use osh_core::{Fd, SmallBytes};
use osh_hir::{CondExpr, CondId, HirUnit};
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::expand::{expand_prompt, expand_word_pattern, expand_word_scalar};
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

const DEFAULT_PS4: &[u8] = b"+%N:%i> ";

/// Returns `true` if `XTRACE` output is currently enabled.
#[inline]
#[must_use]
pub(crate) fn is_xtrace_active(state: &ShellState) -> bool {
    state.hot_opt(osh_state::HotOptions::XTRACE)
}

/// Expands `$PS4` (default `+%N:%i> `) via Zsh prompt expansion.
fn expand_ps4<W: OsWorld>(state: &ShellState, world: &W) -> SmallBytes {
    let raw = state
        .interner
        .lookup(b"PS4")
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '));
    let ps4 = raw.as_ref().map_or(DEFAULT_PS4, SmallBytes::as_bytes);
    expand_prompt(ps4, state, world)
}

/// Formats a single word for `xtrace` stderr output using Zsh-style quoting.
pub(crate) fn quote_xtrace_word(word: &[u8], out: &mut Vec<u8>) {
    if word.is_empty() {
        out.extend_from_slice(b"''");
        return;
    }
    let safe = word.iter().all(|&b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'-' | b',' | b'='
            )
    });
    if safe {
        out.extend_from_slice(word);
        return;
    }
    out.push(b'\'');
    for &b in word {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
}

/// Emits a raw trace line (`$PS4` + `body` + `\n`) to `Fd::STDERR` if `XTRACE` is active.
pub(crate) fn emit_xtrace_line<W: OsWorld>(state: &ShellState, world: &mut W, body: &[u8]) {
    if !is_xtrace_active(state) {
        return;
    }
    let ps4 = expand_ps4(state, world);
    let mut line = Vec::with_capacity(ps4.len() + body.len() + 1);
    line.extend_from_slice(ps4.as_bytes());
    line.extend_from_slice(body);
    line.push(b'\n');
    let out_fd = state.xtrace_fd.unwrap_or(Fd::STDERR);
    let _ = write_all_fd(world, out_fd, &line);
}

/// Emits an `xtrace` line for a simple command's expanded `argv` (and optional prefix assigns).
pub(crate) fn emit_xtrace_argv<W: OsWorld>(state: &ShellState, world: &mut W, argv: &[SmallBytes]) {
    if !is_xtrace_active(state) || argv.is_empty() {
        return;
    }
    let ps4 = expand_ps4(state, world);
    let mut line = Vec::with_capacity(ps4.len() + argv.len() * 12 + 2);
    line.extend_from_slice(ps4.as_bytes());
    for (idx, word) in argv.iter().enumerate() {
        if idx > 0 {
            line.push(b' ');
        }
        quote_xtrace_word(word.as_bytes(), &mut line);
    }
    line.push(b'\n');
    let out_fd = state.xtrace_fd.unwrap_or(Fd::STDERR);
    let _ = write_all_fd(world, out_fd, &line);
}

/// Emits an `xtrace` line for a `[[ ... ]]` conditional command.
pub(crate) fn emit_xtrace_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cond_id: CondId,
) {
    if !is_xtrace_active(ctx.state) {
        return;
    }
    let mut body = Vec::with_capacity(64);
    body.extend_from_slice(b"[[ ");
    format_cond_trace(ctx, unit, cond_id, &mut body);
    body.extend_from_slice(b" ]]");
    emit_xtrace_line(ctx.state, ctx.world, &body);
}

fn format_cond_trace<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: CondId,
    out: &mut Vec<u8>,
) {
    let Some((expr, _)) = unit.cond(id) else {
        return;
    };
    let expr = expr.clone();
    match expr {
        CondExpr::WordNonEmpty(w) => {
            if let Ok(s) = expand_word_scalar(ctx, unit, w) {
                quote_xtrace_word(s.as_bytes(), out);
            }
        }
        CondExpr::Not(inner) => {
            out.extend_from_slice(b"! ");
            format_cond_trace(ctx, unit, inner, out);
        }
        CondExpr::And(lhs, rhs) => {
            format_cond_trace(ctx, unit, lhs, out);
            out.extend_from_slice(b" && ");
            format_cond_trace(ctx, unit, rhs, out);
        }
        CondExpr::Or(lhs, rhs) => {
            format_cond_trace(ctx, unit, lhs, out);
            out.extend_from_slice(b" || ");
            format_cond_trace(ctx, unit, rhs, out);
        }
        CondExpr::Unary { op, arg } => {
            out.extend_from_slice(op.as_bytes());
            out.push(b' ');
            if let Ok(s) = expand_word_scalar(ctx, unit, arg) {
                quote_xtrace_word(s.as_bytes(), out);
            }
        }
        CondExpr::Binary { op, lhs, rhs } => {
            if let Ok(s) = expand_word_scalar(ctx, unit, lhs) {
                quote_xtrace_word(s.as_bytes(), out);
            }
            out.push(b' ');
            out.extend_from_slice(op.as_bytes());
            out.push(b' ');
            let rhs_bytes = if matches!(op.as_bytes(), b"=" | b"==" | b"!=") {
                expand_word_pattern(ctx, unit, rhs).ok()
            } else {
                expand_word_scalar(ctx, unit, rhs).ok()
            };
            if let Some(s) = rhs_bytes {
                quote_xtrace_word(s.as_bytes(), out);
            }
        }
    }
}
