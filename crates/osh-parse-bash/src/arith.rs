//! Bash/POSIX arithmetic parsing bridge into [`osh_hir::HirUnit`].

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{ArithExpr, ArithId, HirUnit};
use smallvec::SmallVec;

use crate::word::{WordCtx, parse_arith_dynamic_word};

/// Parses a Bash/POSIX arithmetic expression, deferring runtime syntax errors into
/// [`ArithExpr::Error`] (matching Bash `(( ... ))` / `$(( ... ))` runtime error behavior).
pub(crate) fn parse_arith_deferred(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    match parse_arith_expr(input, span, ctx) {
        Ok(id) => Ok(id),
        Err(diag) => Ok(ctx
            .unit
            .alloc_arith(ArithExpr::Error(SmallBytes::from(diag.message)), span)),
    }
}

/// Parses a Bash/POSIX arithmetic expression into `ctx.unit`.
///
/// Expressions containing `$`, `` ` ``, quotes, or backslashes lower through
/// [`ArithExpr::Dynamic`] with the Bash word expander so Bash parameter expansions
/// (`${#arr[@]}`, `${var:0:2}`, `${var:-0}`, `$(...)`) expand before math evaluation.
/// Pure arithmetic expressions compile directly to static [`ArithExpr`] nodes with
/// C operator precedence so Tier-2 Forge OSR can JIT hot loops.
pub(crate) fn parse_arith_expr(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    let trimmed = trim_ws(input);
    if trimmed.is_empty() {
        return Ok(ctx.unit.alloc_arith(ArithExpr::Int(0), span));
    }
    if needs_bash_word_expansion(trimmed) {
        let word = parse_arith_dynamic_word(trimmed, span, ctx)?;
        let wid = ctx.unit.alloc_word(word, span);
        let dynamic = ctx.unit.alloc_arith(ArithExpr::Dynamic(wid), span);
        if has_only_plain_expansions(trimmed)
            && let Ok(fixed) = osh_parse_zsh::parse_c_arith_into(
                ctx.interner,
                ctx.view.options,
                ctx.unit,
                trimmed,
                span,
            )
        {
            ctx.unit.expanded_ariths.push((dynamic, fixed));
        }
        return Ok(dynamic);
    }
    let (sub_unit, root_id) =
        osh_parse_zsh::parse_arith_str(ctx.interner, ctx.view.options, trimmed)
            .map_err(|msg| Diagnostic::new(span, msg))?;
    // Bash and POSIX always use C operator precedence; prefer the C-precedence root if present.
    let eff_root = sub_unit.c_prec_arith_for(root_id).unwrap_or(root_id);
    if !sub_unit.words.is_empty() {
        let word = parse_arith_dynamic_word(trimmed, span, ctx)?;
        let wid = ctx.unit.alloc_word(word, span);
        return Ok(ctx.unit.alloc_arith(ArithExpr::Dynamic(wid), span));
    }
    Ok(splice_pure_arith(&sub_unit, eff_root, span, ctx.unit))
}

/// Returns `true` when every `$` starts `$name`, `$1`, `${name}`, `${name[..]}`, or `${#name}`,
/// which the Zsh parser reads the same way as Bash.
fn has_only_plain_expansions(bytes: &[u8]) -> bool {
    let is_name = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let mut rest = bytes;
    while let Some((&b, tail)) = rest.split_first() {
        rest = tail;
        if b != b'$' {
            if !is_name(&b) && !b" \t\n()[]{}+-*/%<>=!&|,".contains(&b) {
                return false;
            }
            continue;
        }
        if let Some(inner) = tail.strip_prefix(b"{") {
            rest = inner.strip_prefix(b"#").unwrap_or(inner);
            if !rest.first().is_some_and(is_name) {
                return false;
            }
        } else if let Some(first) = tail.first().filter(|b| is_name(b)) {
            // `$12` is `${1}2`, and `$a[1]` subscripts only in Zsh.
            let len = tail.iter().take_while(|b| is_name(b)).count();
            if (first.is_ascii_digit() && len > 1) || tail.get(len) == Some(&b'[') {
                return false;
            }
            rest = &tail[len..];
        } else {
            return false;
        }
    }
    true
}

fn needs_bash_word_expansion(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| matches!(b, b'$' | b'`' | b'"' | b'\'' | b'\\'))
}

fn trim_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn splice_pure_arith(src: &HirUnit, id: ArithId, span: Span, dst: &mut HirUnit) -> ArithId {
    let Some((expr, _)) = src.arith(id) else {
        return dst.alloc_arith(ArithExpr::Int(0), span);
    };
    let mapped = match expr {
        ArithExpr::Int(v) => ArithExpr::Int(*v),
        ArithExpr::Float(v) => ArithExpr::Float(*v),
        ArithExpr::Var(sym) => ArithExpr::Var(*sym),
        ArithExpr::Subscript { var, index } => {
            let idx = splice_pure_arith(src, *index, span, dst);
            ArithExpr::Subscript {
                var: *var,
                index: idx,
            }
        }
        ArithExpr::Unary { op, expr } => {
            let inner = splice_pure_arith(src, *expr, span, dst);
            ArithExpr::Unary {
                op: *op,
                expr: inner,
            }
        }
        ArithExpr::Binary { op, lhs, rhs } => {
            let l = splice_pure_arith(src, *lhs, span, dst);
            let r = splice_pure_arith(src, *rhs, span, dst);
            ArithExpr::Binary {
                op: *op,
                lhs: l,
                rhs: r,
            }
        }
        ArithExpr::Assign {
            op,
            target,
            index,
            value,
        } => {
            let idx = index.map(|i| splice_pure_arith(src, i, span, dst));
            let val = splice_pure_arith(src, *value, span, dst);
            ArithExpr::Assign {
                op: *op,
                target: *target,
                index: idx,
                value: val,
            }
        }
        ArithExpr::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            let c = splice_pure_arith(src, *cond, span, dst);
            let t = splice_pure_arith(src, *then_expr, span, dst);
            let e = splice_pure_arith(src, *else_expr, span, dst);
            ArithExpr::Ternary {
                cond: c,
                then_expr: t,
                else_expr: e,
            }
        }
        ArithExpr::Comma { lhs, rhs } => {
            let l = splice_pure_arith(src, *lhs, span, dst);
            let r = splice_pure_arith(src, *rhs, span, dst);
            ArithExpr::Comma { lhs: l, rhs: r }
        }
        ArithExpr::PreInc { var, index } => ArithExpr::PreInc {
            var: *var,
            index: index.map(|i| splice_pure_arith(src, i, span, dst)),
        },
        ArithExpr::PreDec { var, index } => ArithExpr::PreDec {
            var: *var,
            index: index.map(|i| splice_pure_arith(src, i, span, dst)),
        },
        ArithExpr::PostInc { var, index } => ArithExpr::PostInc {
            var: *var,
            index: index.map(|i| splice_pure_arith(src, i, span, dst)),
        },
        ArithExpr::PostDec { var, index } => ArithExpr::PostDec {
            var: *var,
            index: index.map(|i| splice_pure_arith(src, i, span, dst)),
        },
        ArithExpr::Call {
            name,
            args,
            raw_args,
        } => {
            let mut out_args: SmallVec<[ArithId; 2]> = SmallVec::with_capacity(args.len());
            for &a in args {
                out_args.push(splice_pure_arith(src, a, span, dst));
            }
            ArithExpr::Call {
                name: *name,
                args: out_args,
                raw_args: raw_args.clone(),
            }
        }
        ArithExpr::CharCode(sym) => ArithExpr::CharCode(*sym),
        ArithExpr::CharLiteral { raw, next_byte } => ArithExpr::CharLiteral {
            raw: raw.clone(),
            next_byte: *next_byte,
        },
        ArithExpr::LeadingZeroInt(raw) => ArithExpr::LeadingZeroInt(raw.clone()),
        ArithExpr::Format {
            base,
            no_radix,
            sep_group,
            expr,
        } => {
            let inner = splice_pure_arith(src, *expr, span, dst);
            ArithExpr::Format {
                base: *base,
                no_radix: *no_radix,
                sep_group: *sep_group,
                expr: inner,
            }
        }
        ArithExpr::Error(msg) => ArithExpr::Error(msg.clone()),
        ArithExpr::Word(_) | ArithExpr::Dynamic(_) => ArithExpr::Int(0),
    };
    dst.alloc_arith(mapped, span)
}
