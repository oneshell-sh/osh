//! Canonical Zsh syntax text formatter for HIR statements (used for `ZSH_DEBUG_CMD` and traces).

use osh_core::Interner;

use crate::ids::StmtId;
use crate::stmt::{AssignRhs, BlockScopeKind, HirUnit, ListOp, LoopStmt, Stmt};

/// Formats a HIR statement into canonical Zsh command text matching Zsh's `getpermtext()` style.
#[must_use]
pub fn format_zsh_stmt(unit: &HirUnit, stmt_id: StmtId, interner: &Interner) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    fmt_stmt(unit, stmt_id, interner, 0, &mut out);
    out
}

fn push_indent(out: &mut Vec<u8>, depth: usize) {
    for _ in 0..depth {
        out.push(b'\t');
    }
}

fn fmt_word(unit: &HirUnit, word_id: crate::WordId, out: &mut Vec<u8>) {
    if let Some((_, span)) = unit.word(word_id)
        && let Some(slice) = unit.source_slice(*span)
    {
        out.extend_from_slice(slice);
    }
}

fn fmt_stmt(unit: &HirUnit, stmt_id: StmtId, interner: &Interner, depth: usize, out: &mut Vec<u8>) {
    let Some((stmt, span)) = unit.stmt(stmt_id) else {
        return;
    };
    match stmt {
        Stmt::Empty => {}
        Stmt::Simple(sc) => {
            let mut need_space = false;
            for assign in &sc.assigns {
                if need_space {
                    out.push(b' ');
                }
                match &assign.target {
                    crate::AssignTarget::Var(sym) => {
                        if let Some(name) = interner.try_resolve(*sym) {
                            out.extend_from_slice(name);
                        }
                    }
                    crate::AssignTarget::Subscript { var, index } => {
                        if let Some(name) = interner.try_resolve(*var) {
                            out.extend_from_slice(name);
                        }
                        out.push(b'[');
                        fmt_word(unit, *index, out);
                        out.push(b']');
                    }
                }
                if assign.append {
                    out.extend_from_slice(b"+=");
                } else {
                    out.push(b'=');
                }
                match &assign.rhs {
                    AssignRhs::Scalar(w) => fmt_word(unit, *w, out),
                    AssignRhs::Array(items) => {
                        out.push(b'(');
                        for (idx, item) in items.iter().enumerate() {
                            if idx > 0 {
                                out.push(b' ');
                            }
                            match item {
                                crate::ArrayInitItem::Value(w) => fmt_word(unit, *w, out),
                                crate::ArrayInitItem::Keyed { key, value, append } => {
                                    out.push(b'[');
                                    fmt_word(unit, *key, out);
                                    if *append {
                                        out.extend_from_slice(b"]+=");
                                    } else {
                                        out.extend_from_slice(b"]=");
                                    }
                                    fmt_word(unit, *value, out);
                                }
                            }
                        }
                        out.push(b')');
                    }
                }
                // Zsh `text.c` appends a trailing space after simple-command assignments.
                out.push(b' ');
                need_space = false;
            }
            for (idx, &w) in sc.args.iter().enumerate() {
                if idx > 0 {
                    out.push(b' ');
                }
                fmt_word(unit, w, out);
            }
            for &rid in &sc.redirs {
                if let Some((_, rspan)) = unit.redir(rid)
                    && let Some(slice) = unit.source_slice(*rspan)
                {
                    if !out.is_empty() && !out.ends_with(b" ") {
                        out.push(b' ');
                    }
                    out.extend_from_slice(slice);
                }
            }
        }
        Stmt::Pipeline {
            stages,
            pipe_stderr,
            negated,
            timed,
        } => {
            if *timed {
                out.extend_from_slice(b"time ");
            }
            if *negated {
                out.extend_from_slice(b"! ");
            }
            for (idx, &stage) in stages.iter().enumerate() {
                if idx > 0 {
                    let is_err = pipe_stderr.get(idx - 1).copied().unwrap_or(false);
                    if is_err {
                        out.extend_from_slice(b" 2>&1 | ");
                    } else {
                        out.extend_from_slice(b" | ");
                    }
                }
                fmt_stmt(unit, stage, interner, depth, out);
            }
        }
        Stmt::List { first, op, second } => {
            fmt_stmt(unit, *first, interner, depth, out);
            match op {
                ListOp::Seq => {
                    out.push(b'\n');
                    push_indent(out, depth);
                }
                ListOp::And => out.extend_from_slice(b" && "),
                ListOp::Or => out.extend_from_slice(b" || "),
                ListOp::Async => out.extend_from_slice(b" & "),
                ListOp::Disown => out.extend_from_slice(b" &! "),
            }
            fmt_stmt(unit, *second, interner, depth, out);
        }
        Stmt::FuncDef { names, body, .. } => {
            for (idx, &w) in names.iter().enumerate() {
                if idx > 0 {
                    out.push(b' ');
                }
                fmt_word(unit, w, out);
            }
            out.extend_from_slice(b" () {\n");
            let inner = match unit.stmt(*body) {
                Some((
                    Stmt::Block {
                        body: b,
                        scope: BlockScopeKind::Shared,
                        redirs,
                    },
                    _,
                )) if redirs.is_empty() => *b,
                _ => *body,
            };
            push_indent(out, depth + 1);
            fmt_stmt(unit, inner, interner, depth + 1, out);
            out.push(b'\n');
            push_indent(out, depth);
            out.push(b'}');
        }
        Stmt::Block { body, .. } => {
            out.extend_from_slice(b"{\n");
            push_indent(out, depth + 1);
            fmt_stmt(unit, *body, interner, depth + 1, out);
            out.push(b'\n');
            push_indent(out, depth);
            out.push(b'}');
        }
        Stmt::Subshell { body, .. } => {
            out.extend_from_slice(b"(\n");
            push_indent(out, depth + 1);
            fmt_stmt(unit, *body, interner, depth + 1, out);
            out.push(b'\n');
            push_indent(out, depth);
            out.push(b')');
        }
        Stmt::If { .. }
        | Stmt::Loop(
            LoopStmt::While { .. }
            | LoopStmt::Until { .. }
            | LoopStmt::ForIn { .. }
            | LoopStmt::CFor { .. }
            | LoopStmt::Repeat { .. }
            | LoopStmt::Select { .. },
        )
        | Stmt::Case { .. }
        | Stmt::AnonFunc { .. }
        | Stmt::ArithCmd { .. }
        | Stmt::CondCmd { .. }
        | Stmt::TryAlways { .. }
        | Stmt::Coproc { .. }
        | Stmt::Flow(_) => {
            if let Some(slice) = unit.source_slice(*span) {
                out.extend_from_slice(slice.trim_ascii());
            }
        }
    }
}
