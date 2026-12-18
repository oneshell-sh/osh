//! Zsh `XTRACE` (`set -x` / `setopt xtrace` / `functions -t`/`-T`) trace emission.

use std::sync::Arc;

use osh_core::{DialectId, Fd, SmallBytes};
use osh_hir::{ArithId, CondExpr, CondId, HirUnit, LoopStmt, Stmt, StmtId, WordPart, ZshParamFlag};
use osh_state::{HotOptions, ScopeKind, ShellState};
use osh_sys::OsWorld;

use crate::bytecode::{BytecodeChunk, Op, compile_hir_subroot};
use crate::error::VmError;
use crate::vm::{CallFrame, ShellVm};

use crate::expand::{expand_prompt, expand_word_pattern, expand_word_scalar};
use crate::redir::write_all_fd;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::is_zsh_decl_builtin;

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
    let is_decl = is_zsh_decl_builtin(argv[0].as_bytes());
    for (idx, word) in argv.iter().enumerate() {
        if idx > 0 {
            line.push(b' ');
        }
        let bytes = word.as_bytes();
        if idx > 0
            && is_decl
            && let Some(eq) = bytes.iter().position(|&b| b == b'=')
            && is_decl_assign_lhs(&bytes[..eq])
        {
            line.extend_from_slice(&bytes[..=eq]);
            quote_xtrace_word(&bytes[eq + 1..], &mut line);
        } else {
            quote_xtrace_word(bytes, &mut line);
        }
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
            if matches!(op.as_bytes(), b"=" | b"==" | b"!=") {
                if let Ok(s) = expand_word_pattern(ctx, unit, rhs) {
                    quote_xtrace_pattern(s.as_bytes(), out);
                }
            } else if let Ok(s) = expand_word_scalar(ctx, unit, rhs) {
                quote_xtrace_word(s.as_bytes(), out);
            }
        }
    }
}

fn is_decl_assign_lhs(lhs: &[u8]) -> bool {
    let Some(&first) = lhs.first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && lhs[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Formats a pattern RHS of `[[ ... =/==/!= pat ]]` with Zsh-style backslash escaping.
fn quote_xtrace_pattern(pat: &[u8], out: &mut Vec<u8>) {
    if pat.is_empty() {
        out.extend_from_slice(b"''");
        return;
    }
    let mut i = 0;
    while i < pat.len() {
        let b = pat[i];
        if b == b'\\' && i + 1 < pat.len() {
            out.push(b'\\');
            out.push(pat[i + 1]);
            i += 2;
            continue;
        }
        if matches!(
            b,
            b' ' | b'\t' | b'\n' | b'\'' | b'"' | b';' | b'&' | b'<' | b'>' | b'$' | b'`'
        ) {
            out.push(b'\\');
        }
        out.push(b);
        i += 1;
    }
}

/// Formats raw bytes using Zsh `nicezputs` / `nicechar` visible escaping for error messages.
pub(crate) fn format_zsh_visible_bytes(state: &ShellState, raw: &[u8]) -> Vec<u8> {
    let utf8_locale =
        state.hot_opt(HotOptions::MULTIBYTE) && crate::expand::locale::is_utf8_locale_state(state);
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if utf8_locale && b >= 0x80 {
            match std::str::from_utf8(&raw[i..]) {
                Ok(s) => {
                    if let Some(ch) = s.chars().next() {
                        let len = ch.len_utf8();
                        out.extend_from_slice(&raw[i..i + len]);
                        i += len;
                        continue;
                    }
                }
                Err(e) if e.valid_up_to() > 0 => {
                    let valid = e.valid_up_to();
                    out.extend_from_slice(&raw[i..i + valid]);
                    i += valid;
                    continue;
                }
                Err(_) => {}
            }
        }
        push_nice_byte(b, &mut out);
        i += 1;
    }
    out
}

fn push_nice_byte(b: u8, out: &mut Vec<u8>) {
    if b >= 0x80 {
        out.extend_from_slice(b"\\M-");
        let lo = b & 0x7f;
        if lo < 0x20 {
            out.push(b'^');
            out.push(lo + 0x40);
        } else if lo == 0x7f {
            out.extend_from_slice(b"^?");
        } else {
            out.push(lo);
        }
    } else if b < 0x20 {
        out.push(b'^');
        out.push(b + 0x40);
    } else if b == 0x7f {
        out.extend_from_slice(b"^?");
    } else {
        out.push(b);
    }
}

/// Returns `true` when `stmt_id` is a simple/decl command that may read `%_` via `print -P` or `${(%)}`.
pub(crate) fn stmt_might_expand_prompt(unit: &HirUnit, stmt_id: StmtId) -> bool {
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return false;
    };
    let Stmt::Simple(sc) = stmt else {
        return false;
    };
    let words: &[osh_hir::WordId] = &sc.args;
    if let Some(&first) = words.first()
        && let Some((w, _)) = unit.word(first)
        && matches!(
            w.parts.as_slice(),
            [WordPart::Literal { bytes, .. }] if bytes.as_bytes() == b"print"
        )
    {
        return true;
    }
    words.iter().any(|&wid| {
        unit.word(wid).is_some_and(|(w, _)| {
            w.parts.iter().any(|p| {
                matches!(
                    p,
                    WordPart::Param(pe)
                        if pe.zsh_flags.iter().any(|f| matches!(
                            f,
                            ZshParamFlag::Raw(r) if r.as_bytes() == b"%" || r.as_bytes() == b"%%"
                        ))
                )
            })
        })
    })
}

#[derive(Copy, Clone)]
pub(crate) enum CmdStackTarget {
    Stmt(StmtId),
    Cond(CondId),
    Arith(ArithId),
}

/// Formats a command-not-found / ENOENT / exec diagnostic line respecting dialect word order.
pub(crate) fn format_exec_stderr_msg(state: &ShellState, cmd: &[u8], msg: &str) -> Vec<u8> {
    if state.policy.dialect != DialectId::Zsh {
        return [b"osh: ", cmd, b": ", msg.as_bytes(), b"\n"].concat();
    }
    let mut buf = Vec::with_capacity(cmd.len() + msg.len() + 24);
    if state
        .eval_context
        .last()
        .is_some_and(|t| t.as_bytes() == b"shfunc")
        && let Some(fn_name) = state.scopes.frames.iter().rev().find_map(|f| match f.kind {
            ScopeKind::Function { name, .. } => state.interner.try_resolve(name),
            _ => None,
        })
    {
        buf.extend_from_slice(fn_name);
        buf.extend_from_slice(b": ");
    } else if let Some(ref sf) = state.current_source_file
        && !sf.is_empty()
    {
        buf.extend_from_slice(sf.as_bytes());
        if state.current_lineno > 0 {
            buf.push(b':');
            buf.extend_from_slice(state.current_lineno.to_string().as_bytes());
        }
        buf.extend_from_slice(b": ");
    } else {
        buf.extend_from_slice(b"osh: ");
    }
    let vis = format_zsh_visible_bytes(state, cmd);
    let msg_first = matches!(
        msg,
        "command not found" | "no such file or directory" | "is a directory" | "permission denied"
    );
    if msg_first {
        buf.extend_from_slice(msg.as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(&vis);
    } else {
        buf.extend_from_slice(&vis);
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(msg.as_bytes());
    }
    buf.push(b'\n');
    buf
}

/// Clears `pc_lines` for braceless single-statement functions (`f() g`) so `LINENO` inherits caller line.
pub(crate) fn adjust_braceless_fn_chunk(
    chunk: Arc<BytecodeChunk>,
    root: StmtId,
) -> Arc<BytecodeChunk> {
    if matches!(chunk.unit.stmt(root), Some((Stmt::Block { .. }, _))) {
        return chunk;
    }
    let mut cloned = (*chunk).clone();
    cloned.pc_lines.clear();
    Arc::new(cloned)
}

/// Recompiles an anonymous function frame with relative `func_line_base` and preserves caller `LINENO`.
pub(crate) fn patch_anon_frame_lines(
    vm: &mut ShellVm,
    frames: &mut [CallFrame],
    pre_len: usize,
    unit: &Arc<HirUnit>,
    stmt_id: StmtId,
    caller_lineno: u32,
) -> Result<(), VmError> {
    if frames.len() > pre_len
        && let Some((Stmt::AnonFunc { body, .. }, span)) = unit.stmt(stmt_id)
    {
        let base = vm.file_line_at_offset_cached(unit, span.start);
        let chunk = compile_hir_subroot(Arc::clone(unit), *body, base, None)?;
        if let Some(cf) = frames.last_mut() {
            cf.chunk = chunk;
            cf.saved_lineno = Some(caller_lineno);
        }
    }
    Ok(())
}

/// Captures `(active_fn_name, in_eval)` when a Zsh runtime error unwinds out of a shell function.
pub(crate) fn active_zsh_fn_err_ctx(state: &ShellState) -> Option<(String, bool)> {
    if state.policy.dialect != DialectId::Zsh
        || !state
            .eval_context
            .last()
            .is_some_and(|t| t.as_bytes() == b"shfunc")
    {
        return None;
    }
    let fn_name = state
        .scopes
        .frames
        .iter()
        .rev()
        .find_map(|f| match f.kind {
            ScopeKind::Function { name, .. } => state
                .interner
                .try_resolve(name)
                .map(|b| String::from_utf8_lossy(b).into_owned()),
            _ => None,
        })?;
    let in_eval = state.eval_context.iter().any(|t| t.as_bytes() == b"eval");
    Some((fn_name, in_eval))
}

/// Updates `state.prompt_cmdstack` for `op` when `XTRACE` is active or the statement may expand `%_`.
pub(crate) fn maybe_enter_cmdstack(
    state: &mut ShellState,
    unit: &HirUnit,
    op: Op,
) -> Option<Vec<&'static str>> {
    let target = match op {
        Op::ExecSimple(id) | Op::ExecDecl(id) => {
            if !is_xtrace_active(state) && !stmt_might_expand_prompt(unit, id) {
                return None;
            }
            CmdStackTarget::Stmt(id)
        }
        Op::ExecPipeline(id) | Op::CallAnonFunc(id) | Op::Flow(id) => {
            if !is_xtrace_active(state) {
                return None;
            }
            CmdStackTarget::Stmt(id)
        }
        Op::ExecCondCmd(cid) => {
            if !is_xtrace_active(state) {
                return None;
            }
            CmdStackTarget::Cond(cid)
        }
        Op::ExecArithCmd(aid) => {
            if !is_xtrace_active(state) {
                return None;
            }
            CmdStackTarget::Arith(aid)
        }
        _ => return None,
    };
    Some(push_cmdstack_for(state, unit, target))
}

/// Computes and sets `state.prompt_cmdstack` for `target` inside `unit`, returning the prior stack.
pub(crate) fn push_cmdstack_for(
    state: &mut ShellState,
    unit: &HirUnit,
    target: CmdStackTarget,
) -> Vec<&'static str> {
    let mut stack = Vec::new();
    let _ = find_cmdstack_path(unit, unit.root, target, &mut stack);
    std::mem::replace(&mut state.prompt_cmdstack, stack)
}

fn find_cmdstack_path(
    unit: &HirUnit,
    cur: StmtId,
    target: CmdStackTarget,
    stack: &mut Vec<&'static str>,
) -> bool {
    let Some((stmt, _)) = unit.stmt(cur) else {
        return false;
    };
    match target {
        CmdStackTarget::Stmt(id) if cur == id => return true,
        CmdStackTarget::Cond(cid) if matches!(stmt, Stmt::CondCmd { expr, .. } if *expr == cid) => {
            return true;
        }
        CmdStackTarget::Arith(aid) if matches!(stmt, Stmt::ArithCmd { expr, .. } if *expr == aid) =>
        {
            return true;
        }
        _ => {}
    }
    match stmt {
        Stmt::List { first, second, .. } => {
            find_cmdstack_path(unit, *first, target, stack)
                || find_cmdstack_path(unit, *second, target, stack)
        }
        Stmt::Pipeline { stages, .. } => stages
            .iter()
            .any(|&s| find_cmdstack_path(unit, s, target, stack)),
        Stmt::Block { body, .. } | Stmt::Coproc { body, .. } => {
            find_cmdstack_path(unit, *body, target, stack)
        }
        Stmt::Subshell { body, .. } => {
            stack.push("subsh");
            if find_cmdstack_path(unit, *body, target, stack) {
                return true;
            }
            stack.pop();
            false
        }
        Stmt::If {
            branches,
            else_body,
            ..
        } => {
            for (idx, &(cond, then_body)) in branches.iter().enumerate() {
                stack.push(if idx == 0 { "if" } else { "elif" });
                if find_cmdstack_path(unit, cond, target, stack) {
                    return true;
                }
                stack.pop();
                stack.push(if idx == 0 { "then" } else { "elif-then" });
                if find_cmdstack_path(unit, then_body, target, stack) {
                    return true;
                }
                stack.pop();
            }
            if let Some(eb) = else_body {
                stack.push("else");
                if find_cmdstack_path(unit, *eb, target, stack) {
                    return true;
                }
                stack.pop();
            }
            false
        }
        Stmt::Loop(ls) => match ls {
            LoopStmt::While { cond, body, .. } => {
                stack.push("while");
                if find_cmdstack_path(unit, *cond, target, stack)
                    || find_cmdstack_path(unit, *body, target, stack)
                {
                    return true;
                }
                stack.pop();
                false
            }
            LoopStmt::Until { cond, body, .. } => {
                stack.push("until");
                if find_cmdstack_path(unit, *cond, target, stack)
                    || find_cmdstack_path(unit, *body, target, stack)
                {
                    return true;
                }
                stack.pop();
                false
            }
            LoopStmt::ForIn { body, .. } | LoopStmt::CFor { body, .. } => {
                stack.push("for");
                if find_cmdstack_path(unit, *body, target, stack) {
                    return true;
                }
                stack.pop();
                false
            }
            LoopStmt::Select { body, .. } => {
                stack.push("select");
                if find_cmdstack_path(unit, *body, target, stack) {
                    return true;
                }
                stack.pop();
                false
            }
            LoopStmt::Repeat { body, .. } => {
                stack.push("repeat");
                if find_cmdstack_path(unit, *body, target, stack) {
                    return true;
                }
                stack.pop();
                false
            }
        },
        Stmt::Case { arms, .. } => {
            stack.push("case");
            for arm in arms {
                if find_cmdstack_path(unit, arm.body, target, stack) {
                    return true;
                }
            }
            stack.pop();
            false
        }
        Stmt::TryAlways {
            try_body,
            always_body,
        } => {
            find_cmdstack_path(unit, *try_body, target, stack)
                || find_cmdstack_path(unit, *always_body, target, stack)
        }
        Stmt::FuncDef { body, .. } | Stmt::AnonFunc { body, .. } => {
            let mut inner = Vec::new();
            if find_cmdstack_path(unit, *body, target, &mut inner) {
                *stack = inner;
                return true;
            }
            false
        }
        _ => false,
    }
}
