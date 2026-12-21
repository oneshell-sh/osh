//! Traces `[[ … ]]`.

use osh_sys::OsWorld;

use super::{emit_line, is_xtrace_active, is_zsh, quote_xtrace_pattern, quote_xtrace_word};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

#[derive(Default, Debug)]
pub(crate) struct CondTrace {
    /// The terms evaluated so far, which Zsh shows together.
    text: Vec<u8>,
    /// Whether `!` applies to the next term, which Bash shows with it.
    negated: bool,
}

/// Starts the trace of a conditional. Returns what to give to [`end_cond`].
pub(crate) fn begin_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Option<CondTrace> {
    let trace = is_xtrace_active(ctx.state).then(CondTrace::default);
    std::mem::replace(&mut ctx.vm.xtrace.cond, trace)
}

/// Ends the trace of a conditional that started when [`begin_cond`] returned `outer`.
pub(crate) fn end_cond<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    outer: Option<CondTrace>,
) {
    let trace = std::mem::replace(&mut ctx.vm.xtrace.cond, outer);
    if let Some(CondTrace { text, .. }) = trace
        && !text.is_empty()
    {
        let body = [b"[[ ", &text[..], b" ]]"].concat();
        emit_line(ctx.state, ctx.world, ctx.host, &body);
    }
}

/// Notes `&&`, `||` or `!` before the term that follows it.
pub(crate) fn cond_operator<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    operator: &[u8],
) {
    let zsh = is_zsh(ctx.state);
    let Some(trace) = &mut ctx.vm.xtrace.cond else {
        return;
    };
    if zsh {
        trace.text.extend_from_slice(operator);
    } else {
        trace.negated = operator == b"! " && !trace.negated;
    }
}

/// Traces a term with its expanded operands.
pub(crate) fn cond_term<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    lhs: Option<&[u8]>,
    operator: &[u8],
    rhs: &[u8],
) {
    let zsh = is_zsh(ctx.state);
    let Some(trace) = &mut ctx.vm.xtrace.cond else {
        return;
    };
    if zsh {
        let out = &mut trace.text;
        if let Some(lhs) = lhs {
            quote_xtrace_word(lhs, out);
            out.push(b' ');
        }
        out.extend_from_slice(match operator {
            b"=~" => b"-regex-match",
            _ => operator,
        });
        out.push(b' ');
        if lhs.is_some() && matches!(operator, b"=" | b"==" | b"!=") {
            quote_xtrace_pattern(rhs, out);
        } else {
            quote_xtrace_word(rhs, out);
        }
        return;
    }
    let mut body = b"[[ ".to_vec();
    if std::mem::take(&mut trace.negated) {
        body.extend_from_slice(b"! ");
    }
    if let Some(lhs) = lhs {
        push_operand(lhs, &mut body);
        body.push(b' ');
    }
    body.extend_from_slice(operator);
    body.push(b' ');
    push_operand(rhs, &mut body);
    body.extend_from_slice(b" ]]");
    emit_line(ctx.state, ctx.world, ctx.host, &body);
}

/// Traces a two-operand prefix module condition such as `[[ -len foo 3 ]]`.
pub(crate) fn cond_prefix_two<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    operator: &[u8],
    arg1: &[u8],
    arg2: &[u8],
) {
    let zsh = is_zsh(ctx.state);
    let Some(trace) = &mut ctx.vm.xtrace.cond else {
        return;
    };
    if zsh {
        let out = &mut trace.text;
        out.extend_from_slice(operator);
        out.push(b' ');
        quote_xtrace_word(arg1, out);
        out.push(b' ');
        quote_xtrace_word(arg2, out);
    }
}

/// Bash does not quote the operands.
fn push_operand(operand: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(if operand.is_empty() { b"''" } else { operand });
}
