//! Dynamic Zsh arithmetic string evaluation delegated to the canonical frontend parser.

use std::sync::Arc;

use osh_sys::OsWorld;

use crate::arith::{ArithVal, eval_arith};
use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Maximum nested dynamic arithmetic string evaluation depth.
const MAX_ARITH_STR_DEPTH: u8 = 16;

/// Evaluates an arbitrary Zsh arithmetic expression string strictly, returning `Err` on syntax error.
pub(super) fn eval_arith_str_strict<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    depth: u8,
) -> Result<ArithVal, VmError> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(ArithVal::Int(0));
    }
    match eval_arith_str(ctx, raw, depth)? {
        Some(v) => Ok(v),
        None => {
            if raw.contains(&b')') {
                Err(VmError::Runtime(
                    "bad math expression: unexpected ')'".to_owned(),
                ))
            } else {
                Err(VmError::Runtime(format!(
                    "bad math expression: {}",
                    String::from_utf8_lossy(raw)
                )))
            }
        }
    }
}

/// Evaluates an arbitrary Zsh arithmetic expression string using the canonical parser and evaluator.
/// Returns `Ok(None)` when the string is not syntactically an arithmetic expression.
pub(super) fn eval_arith_str<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    depth: u8,
) -> Result<Option<ArithVal>, VmError> {
    if depth >= MAX_ARITH_STR_DEPTH || ctx.vm.arith_str_depth >= MAX_ARITH_STR_DEPTH {
        return Ok(Some(ArithVal::Int(0)));
    }
    let Some(parser) = ctx.vm.arith_parser else {
        return Ok(None);
    };
    let opts = ctx.state.syntax;
    let Ok((unit, aid)) = parser(Arc::make_mut(&mut ctx.state.interner), &opts, raw) else {
        return Ok(None);
    };
    ctx.vm.arith_str_depth += 1;
    let res = eval_arith(ctx, &unit, aid);
    ctx.vm.arith_str_depth -= 1;
    res.map(Some)
}
