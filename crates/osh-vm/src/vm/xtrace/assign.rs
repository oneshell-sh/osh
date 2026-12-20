//! Traces assignments.

use osh_hir::{ArrayInitItem, AssignRhs, AssignTarget, Assignment, HirUnit, WordId};
use osh_sys::OsWorld;

use super::{emit_line, is_xtrace_active, is_zsh, quote_xtrace_word, start_line, write_line};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// What the evaluator tells the trace about the command it runs.
///
/// Words are expanded once, so the trace must learn their values from whoever expands them.
#[derive(Default, Debug)]
pub(crate) struct Recorder {
    /// The current assignment.
    pub(super) rhs: Option<Rhs>,
    /// The terms of the current `[[ … ]]`.
    pub(super) cond: Option<super::cond::CondTrace>,
}

/// The right-hand side of an assignment.
#[derive(Default, Debug)]
pub(crate) struct Rhs {
    /// What was heard of it, quoted.
    text: Vec<u8>,
    /// The left-hand side, if the line must be out as soon as the value is known. Bash shows an
    /// assignment before it evaluates the subscript and stores the value.
    target: Option<Vec<u8>>,
}

/// An element of an array initializer with its key, if it was given one.
pub(crate) struct Element<'a> {
    pub(crate) key: Option<&'a [u8]>,
    pub(crate) append: bool,
    pub(crate) value: &'a [u8],
}

impl<'a> Element<'a> {
    pub(crate) const fn plain(value: &'a [u8]) -> Self {
        Self {
            key: None,
            append: false,
            value,
        }
    }
}

/// Starts listening for a right-hand side. Returns what to give to [`end_rhs`].
pub(crate) fn begin_rhs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Option<Rhs> {
    ctx.vm.xtrace.rhs.replace(Rhs::default())
}

/// Returns the right-hand side heard since [`begin_rhs`], which returned `outer`.
pub(crate) fn end_rhs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    outer: Option<Rhs>,
) -> Vec<u8> {
    std::mem::replace(&mut ctx.vm.xtrace.rhs, outer)
        .unwrap_or_default()
        .text
}

pub(crate) const fn is_recording<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> bool {
    ctx.vm.xtrace.rhs.is_some()
}

pub(crate) fn record_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    value: &[u8],
) {
    if ctx.vm.xtrace.rhs.is_none() {
        return;
    }
    let zsh = is_zsh(ctx.state);
    let quoter = (!zsh).then(|| ctx.state.bash_quoter());
    let Some(rhs) = &mut ctx.vm.xtrace.rhs else {
        return;
    };
    rhs.text.clear();
    if zsh {
        quote_xtrace_word(value, &mut rhs.text);
    } else if !value.is_empty()
        && let Some(q) = quoter
    {
        q.word(value, &mut rhs.text);
    }
    if let Some(mut line) = rhs.target.take() {
        line.extend_from_slice(&rhs.text);
        emit_line(ctx.state, ctx.world, ctx.host, &line);
    }
}

pub(crate) fn record_array<'a, W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    elements: impl Iterator<Item = Element<'a>>,
) {
    if ctx.vm.xtrace.rhs.is_none() {
        return;
    }
    let zsh = is_zsh(ctx.state);
    let quoter = (!zsh).then(|| ctx.state.bash_quoter());
    let Some(rhs) = &mut ctx.vm.xtrace.rhs else {
        return;
    };
    let rhs = &mut rhs.text;
    let quote = |text: &[u8], out: &mut Vec<u8>| {
        if let Some(q) = quoter {
            q.single(text, out);
        } else {
            quote_xtrace_word(text, out);
        }
    };
    rhs.clear();
    rhs.push(b'(');
    if zsh {
        rhs.push(b' ');
    }
    for (i, element) in elements.enumerate() {
        if i > 0 && !zsh {
            rhs.push(b' ');
        }
        if let Some(key) = element.key {
            rhs.push(b'[');
            quote(key, rhs);
            rhs.extend_from_slice(if element.append { b"]+=" } else { b"]=" });
        }
        quote(element.value, rhs);
        if zsh {
            rhs.push(b' ');
        }
    }
    rhs.push(b')');
}

/// Runs `assign` for each of `assigns` and traces it. Stops if `assign` returns an error or says so.
///
/// Bash gives every assignment its own line. Zsh puts them on one line, which the caller ends with
/// [`end_assigns`] unless a command follows.
pub(crate) fn trace_assigns<W: OsWorld, B: BuiltinDispatcher<W>, T, E>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[Assignment],
    mut assign: impl FnMut(&mut ExecCtx<'_, W, B>, &Assignment) -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    let zsh = is_zsh(ctx.state);
    let mut line = if zsh {
        start_line(ctx.state, ctx.world, ctx.host)
    } else {
        Vec::new()
    };
    let mut result = Ok(None);
    for item in assigns {
        let target = target_text(ctx, unit, item);
        // Bash shows an initializer as it was written, before it is expanded.
        let source = match &item.rhs {
            AssignRhs::Array(items) if !zsh => Some(source_of_array(unit, items)),
            _ => None,
        };
        if let Some(source) = &source {
            emit_line(
                ctx.state,
                ctx.world,
                ctx.host,
                &[&target[..], source].concat(),
            );
        }
        let outer = begin_rhs(ctx);
        if let Some(rhs) = &mut ctx.vm.xtrace.rhs
            && !zsh
            && source.is_none()
        {
            rhs.target = Some(target.clone());
        }
        result = assign(ctx, item);
        let rhs = end_rhs(ctx, outer);
        if zsh {
            line.extend_from_slice(&target);
            line.extend_from_slice(&rhs);
            line.push(b' ');
        }
        if !matches!(result, Ok(None)) {
            break;
        }
    }
    if zsh {
        write_line(ctx.state, ctx.world, &line);
    }
    result
}

/// Ends the line of assignments that no command follows.
pub(crate) fn end_assigns<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    assigns: &[Assignment],
) {
    if is_xtrace_active(ctx.state) && is_zsh(ctx.state) && !assigns.is_empty() {
        write_line(ctx.state, ctx.world, b"\n");
    }
}

/// `name=`, `name+=` or `name[subscript]=` as it was written.
fn target_text<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assign: &Assignment,
) -> Vec<u8> {
    let (var, index) = match assign.target {
        AssignTarget::Var(var) => (var, None),
        AssignTarget::Subscript { var, index } => (var, Some(index)),
    };
    let mut out = ctx
        .state
        .core
        .interner
        .try_resolve(var)
        .unwrap_or_default()
        .to_vec();
    if let Some(index) = index {
        out.push(b'[');
        out.extend_from_slice(source_of_word(unit, index));
        out.push(b']');
    }
    if assign.append {
        out.push(b'+');
    }
    out.push(b'=');
    out
}

pub(super) fn source_of_word(unit: &HirUnit, word: WordId) -> &[u8] {
    unit.word(word)
        .and_then(|(_, span)| unit.source_slice(*span))
        .unwrap_or_default()
}

fn format_array_word_source(unit: &HirUnit, word: WordId, out: &mut Vec<u8>) {
    let raw = source_of_word(unit, word);
    if raw.starts_with(b"$'")
        && let Some((w, _)) = unit.word(word)
        && let [
            osh_hir::WordPart::Literal {
                bytes,
                quoted: true,
            },
        ] = w.parts.as_slice()
    {
        out.push(b'\'');
        for &b in bytes.as_bytes() {
            if b == b'\'' {
                out.extend_from_slice(b"'\\''");
            } else {
                out.push(b);
            }
        }
        out.push(b'\'');
        return;
    }
    out.extend_from_slice(raw);
}

fn source_of_array(unit: &HirUnit, items: &[ArrayInitItem]) -> Vec<u8> {
    let mut out = vec![b'('];
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        match item {
            ArrayInitItem::Value(word) => format_array_word_source(unit, *word, &mut out),
            ArrayInitItem::Keyed { key, value, append } => {
                out.push(b'[');
                out.extend_from_slice(source_of_word(unit, *key));
                out.extend_from_slice(if *append { b"]+=" } else { b"]=" });
                format_array_word_source(unit, *value, &mut out);
            }
        }
    }
    out.push(b')');
    out
}
