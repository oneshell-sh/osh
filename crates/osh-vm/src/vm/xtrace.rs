//! The trace of `set -x`, `setopt xtrace` and `functions -t`/`-T`.

mod assign;
mod bash;
mod compound;
mod cond;

pub(crate) use assign::{
    Element, Recorder, begin_rhs, end_assigns, end_rhs, is_recording, record_array, record_scalar,
    trace_assigns,
};
pub(crate) use compound::{
    ArithPlace, eval_traced_arith, trace_case_arm, trace_case_head, trace_loop_head,
    trace_loop_value,
};
pub(crate) use cond::{begin_cond, cond_operator, cond_term, end_cond};

use std::sync::Arc;

use osh_core::{DialectId, Fd, SmallBytes};
use osh_hir::{ArithId, CondId, HirUnit, LoopStmt, Stmt, StmtId, WordPart};
use osh_state::{OptId, ScopeKind, ShellState, TraceSink};
use osh_sys::{OsWorld, write_all_fd};

use crate::bytecode::{BytecodeChunk, Op, compile_hir_subroot};
use crate::error::VmError;
use crate::vm::{CallFrame, ShellVm};

use crate::expand::expand_prompt;
use crate::traits::EvalHost;
use crate::vm::exec::is_zsh_decl_builtin;

const DEFAULT_PS4: &[u8] = b"+%N:%i> ";

/// Returns `true` if `XTRACE` output is currently enabled.
#[inline]
#[must_use]
pub(crate) fn is_xtrace_active(state: &ShellState) -> bool {
    state.core.options.get(osh_core::OptId::Xtrace)
}

/// Computes the active source-file absolute line number for `%I` in `$PS4`.
fn active_source_lineno(state: &ShellState) -> u32 {
    if state
        .core
        .eval_context
        .last()
        .is_some_and(|tok| tok.as_bytes() == b"shfunc")
        && let Some(fn_sym) = state
            .core
            .scopes
            .frames
            .iter()
            .rev()
            .find_map(|f| match f.kind {
                ScopeKind::Function { name, .. } => Some(name),
                _ => None,
            })
        && let Some(entry) = state.core.functions.get(fn_sym)
        && entry.source_line > 0
    {
        return entry.source_line.saturating_add(state.core.current_lineno);
    }
    state.core.current_lineno
}

/// Rewrites unescaped `%I` escapes in `ps4` to the source-file absolute line number.
fn rewrite_ps4_source_line(ps4: &[u8], abs_line: u32) -> SmallBytes {
    if !ps4.windows(2).any(|w| w == b"%I") {
        return SmallBytes::from_slice(ps4);
    }
    let line_str = abs_line.to_string();
    let mut out = Vec::with_capacity(ps4.len() + 8);
    let mut i = 0;
    while i < ps4.len() {
        if ps4[i] == b'%' && i + 1 < ps4.len() {
            if ps4[i + 1] == b'%' {
                out.extend_from_slice(b"%%");
                i += 2;
                continue;
            }
            if ps4[i + 1] == b'I' {
                out.extend_from_slice(line_str.as_bytes());
                i += 2;
                continue;
            }
        }
        out.push(ps4[i]);
        i += 1;
    }
    SmallBytes::from(out)
}

/// Expands `$PS4` (default `+%N:%i> `) via Zsh prompt expansion.
fn expand_ps4<W: OsWorld>(state: &ShellState, world: &W) -> SmallBytes {
    let raw = state
        .core
        .interner
        .lookup(b"PS4")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '));
    let ps4 = raw.as_ref().map_or(DEFAULT_PS4, SmallBytes::as_bytes);
    let rewritten = rewrite_ps4_source_line(ps4, active_source_lineno(state));
    expand_prompt(rewritten.as_bytes(), state, world)
}

/// Starts a line of the trace with the prompt.
fn start_line<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Vec<u8> {
    if is_zsh(state) {
        expand_ps4(state, world).as_bytes().to_vec()
    } else {
        bash::prompt(state, world, host)
    }
}

fn write_line<W: OsWorld>(state: &ShellState, world: &mut W, line: &[u8]) {
    let out_fd = match &state.core.xtrace_fd {
        TraceSink::CurrentStderr => bash_xtrace_fd(state).or(Some(Fd::STDERR)),
        TraceSink::Saved(h) => bash_xtrace_fd(state).or_else(|| h.current()),
        TraceSink::Closed => bash_xtrace_fd(state),
    };
    if let Some(fd) = out_fd {
        let _ = write_all_fd(world, fd, line);
    }
}

/// The descriptor in `BASH_XTRACEFD`, where Bash writes the trace.
fn bash_xtrace_fd(state: &ShellState) -> Option<Fd> {
    if state.core.options.dialect != DialectId::Bash {
        return None;
    }
    let sym = state.core.interner.lookup(b"BASH_XTRACEFD")?;
    let slot = state.core.scopes.get(sym)?;
    let text = slot.value.as_ref()?.to_scalar_bytes(b' ');
    Fd::new(std::str::from_utf8(text.as_bytes()).ok()?.parse().ok()?).ok()
}

#[inline]
fn is_zsh(state: &ShellState) -> bool {
    state.core.options.dialect == DialectId::Zsh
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
                b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'-' | b',' | b'!'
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

/// Writes a line of the trace, if the trace is on.
pub(crate) fn emit_line<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    body: &[u8],
) {
    if !is_xtrace_active(state) {
        return;
    }
    let mut line = start_line(state, world, host);
    line.extend_from_slice(body);
    line.push(b'\n');
    write_line(state, world, &line);
}

/// Traces the expanded words of a command.
pub(crate) fn emit_argv<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    argv: &[SmallBytes],
) {
    let Some(command) = argv.first().filter(|_| is_xtrace_active(state)) else {
        return;
    };
    let is_decl = is_zsh(state) && is_zsh_decl_builtin(command.as_bytes());
    let mut body = Vec::with_capacity(argv.len() * 12);
    for (idx, word) in argv.iter().enumerate() {
        if idx > 0 {
            body.push(b' ');
        }
        quote_operand(state, word.as_bytes(), is_decl && idx > 0, &mut body);
    }
    emit_line(state, world, host, &body);
    if is_zsh(state) || !matches!(command.as_bytes(), b"export" | b"readonly") {
        return;
    }
    // These two assign like a command of their own.
    for word in &argv[1..] {
        if let Some((name, value)) = split_decl_assign(word.as_bytes()) {
            let mut body = name.to_vec();
            if !value.is_empty() {
                state.bash_quoter().word(value, &mut body);
            }
            emit_line(state, world, host, &body);
        }
    }
}

/// Quotes a word of a command. The name in the operand of a Zsh declaration stays bare.
pub(crate) fn quote_operand(state: &ShellState, word: &[u8], is_decl: bool, out: &mut Vec<u8>) {
    if !is_zsh(state) {
        state.bash_quoter().word(word, out);
    } else if is_decl && let Some((name, value)) = split_decl_assign(word) {
        out.extend_from_slice(name);
        quote_xtrace_word(value, out);
    } else {
        quote_xtrace_word(word, out);
    }
}

/// Splits `name=value` after the `=`.
fn split_decl_assign(word: &[u8]) -> Option<(&[u8], &[u8])> {
    let eq = word.iter().position(|&b| b == b'=')?;
    is_decl_assign_lhs(&word[..eq]).then(|| word.split_at(eq + 1))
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
    let utf8_locale = state.core.options.get(OptId::Multibyte) && state.is_utf8_locale();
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
    if words.first().is_some_and(|&w| unit.arg_is(w, b"print")) {
        return true;
    }
    words.iter().any(|&wid| {
        unit.word(wid).is_some_and(|(w, _)| {
            w.parts.iter().any(|p| {
                matches!(
                    p,
                    WordPart::Param(pe)
                        if pe.flags().prompt.is_some()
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

/// Updates `state.prompt_cmdstack` for `op` when `XTRACE` is active or the statement may expand `%_`.
pub(crate) fn maybe_enter_cmdstack(
    state: &mut ShellState,
    unit: &HirUnit,
    op: Op,
) -> Option<Vec<&'static str>> {
    let target = match op {
        Op::ExecSimple(id) | Op::ExecDecl(id) => {
            if !is_xtrace_active(state)
                && (state.core.options.dialect != DialectId::Zsh
                    || !stmt_might_expand_prompt(unit, id))
            {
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
    std::mem::replace(&mut state.core.prompt_cmdstack, stack)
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
            LoopStmt::ForIn { body, .. }
            | LoopStmt::CFor { body, .. }
            | LoopStmt::Select { body, .. }
            | LoopStmt::Repeat { body, .. } => {
                let label = match ls {
                    LoopStmt::Select { .. } => "select",
                    LoopStmt::Repeat { .. } => "repeat",
                    _ => "for",
                };
                stack.push(label);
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
