//! Dynamic Zsh arithmetic string evaluation, diagnostic formatting, and module math-function helpers.

use std::sync::Arc;

use osh_core::Fd;
use osh_state::zsh_ext::ModuleFeatureKind;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;

use crate::arith::mathfunc::{
    decode_rand48_seed, encode_rand48_seed, format_wrong_arity, step_rand48,
};
use crate::arith::parse::{is_valid_ident, trim_ascii_whitespace};
use crate::arith::{ArithVal, eval_arith};
use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::mod_autoload::{ModAutoloadOutcome, try_autoload_module_feature};

/// Maximum nested dynamic arithmetic string evaluation depth.
const MAX_ARITH_STR_DEPTH: u8 = 16;

/// Formats a parser/evaluator arithmetic diagnostic using Zsh's prefix rules.
///
/// Zsh omits `bad math expression: ` for `invalid base (...)` and `bad base syntax`.
pub(crate) fn format_arith_error(msg: &str) -> String {
    if msg.starts_with("bad math expression:")
        || msg.starts_with("invalid base (")
        || msg == "bad base syntax"
    {
        msg.to_owned()
    } else {
        format!("bad math expression: {msg}")
    }
}

/// Evaluates a deferred leading-zero integer literal under the active `OCTAL_ZEROES` option.
pub(crate) fn eval_leading_zero_int(raw: &[u8], octal_zeroes: bool) -> Result<i64, VmError> {
    let (digits_bytes, err_rest) = match raw.iter().position(|&b| b == 0) {
        Some(pos) => (&raw[..pos], Some(&raw[pos + 1..])),
        None => (raw, None),
    };
    let s = std::str::from_utf8(digits_bytes).unwrap_or("0");
    if octal_zeroes {
        i64::from_str_radix(&s[1..], 8).map_err(|_| {
            let rest = match err_rest {
                Some(r) => String::from_utf8_lossy(r).into_owned(),
                None => {
                    let off = s
                        .bytes()
                        .position(|b| !matches!(b, b'0'..=b'7'))
                        .unwrap_or(0);
                    s[off..].to_owned()
                }
            };
            VmError::Runtime(format!(
                "bad math expression: operator expected at `{rest}'"
            ))
        })
    } else {
        s.parse::<i64>()
            .map_err(|_| VmError::Runtime(format!("bad math expression: {s}")))
    }
}

/// Evaluates an arbitrary Zsh arithmetic expression string strictly, returning `Err` on syntax error.
pub(super) fn eval_arith_str_strict<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    depth: u8,
) -> Result<ArithVal, VmError> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(ArithVal::Int(0));
    }
    if depth >= MAX_ARITH_STR_DEPTH || ctx.vm.arith_str_depth >= MAX_ARITH_STR_DEPTH {
        return Ok(ArithVal::Int(0));
    }
    let dialect = ctx.state.policy.dialect;
    let Some(parser) = ctx.vm.runtime_parser.map(|select| select(dialect)) else {
        return Err(VmError::Runtime(format!(
            "bad math expression: {}",
            String::from_utf8_lossy(raw)
        )));
    };
    let opts = ctx.state.syntax;
    let (unit, aid) = match (parser.arith)(Arc::make_mut(&mut ctx.state.interner), &opts, raw) {
        Ok(parsed) => parsed,
        Err(msg) => return Err(VmError::Runtime(format_arith_error(&msg))),
    };
    ctx.vm.arith_str_depth += 1;
    let res = eval_arith(ctx, &unit, aid);
    ctx.vm.arith_str_depth -= 1;
    res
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
    let dialect = ctx.state.policy.dialect;
    let Some(parser) = ctx.vm.runtime_parser.map(|select| select(dialect)) else {
        return Ok(None);
    };
    let opts = ctx.state.syntax;
    let Ok((unit, aid)) = (parser.arith)(Arc::make_mut(&mut ctx.state.interner), &opts, raw) else {
        return Ok(None);
    };
    ctx.vm.arith_str_depth += 1;
    let res = eval_arith(ctx, &unit, aid);
    ctx.vm.arith_str_depth -= 1;
    res.map(Some)
}

/// Returns `true` if `module` is loaded and math function `func` is enabled via module features.
pub(super) fn is_module_math_func_enabled(state: &ShellState, module: &[u8], func: &[u8]) -> bool {
    if !state.modules.is_loaded(module) {
        return false;
    }
    match state.modules.features.enabled_features(module) {
        Some(list) => list.iter().any(|f| {
            f.kind == ModuleFeatureKind::MathFunc
                && (f.name.as_bytes() == func
                    || (module == b"zsh/mathfunc"
                        && ((func == b"atan2" && f.name.as_bytes() == b"atan")
                            || (func == b"tgamma" && f.name.as_bytes() == b"gamma"))))
        }),
        None => true,
    }
}

/// Evaluates `zsh/system`'s `systell(fd)` math function.
pub(super) fn eval_systell<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    args: &[ArithVal],
    raw_args: Option<&[u8]>,
) -> Result<ArithVal, VmError> {
    if args.len() != 1 {
        return Err(VmError::Runtime(format_wrong_arity(
            b"systell", args, raw_args,
        )));
    }
    let fd_num = args[0].to_int();
    if fd_num < 0 || fd_num > i64::from(i32::MAX) {
        return Err(VmError::Runtime("file descriptor out of range".to_owned()));
    }
    let Ok(fd) = Fd::new(fd_num as i32) else {
        return Err(VmError::Runtime("file descriptor out of range".to_owned()));
    };
    if !crate::vm::fd_ops::check_user_fd(ctx.state, fd) {
        return Ok(ArithVal::Int(-1));
    }
    match ctx.world.fstat_fd(fd) {
        Ok(meta) if meta.is_file => Ok(ArithVal::Int(0)),
        _ => Ok(ArithVal::Int(-1)),
    }
}

/// Attempts to autoload a math function module feature.
///
/// On failure, `try_autoload_module_feature` already emitted both Zsh autoload diagnostics to
/// stderr, so we unwind with exit status `2` (matching `exec.rs` and `cond.rs`).
pub(super) fn try_autoload_math_func<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    fn_name: &[u8],
) -> Result<bool, VmError> {
    match try_autoload_module_feature(ctx, ModuleFeatureKind::MathFunc, fn_name)? {
        ModAutoloadOutcome::Loaded => Ok(true),
        ModAutoloadOutcome::Failed => Err(VmError::Exit(osh_core::ExitStatus(2))),
        ModAutoloadOutcome::NotRegistered => Ok(false),
    }
}

/// Evaluates `zsh/mathfunc`'s `rand48([seed_var])` using the standard POSIX 48-bit LCG.
pub(crate) fn eval_rand48<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw_arg: &[u8],
) -> Result<ArithVal, VmError> {
    let trimmed = trim_ascii_whitespace(raw_arg);
    if trimmed.is_empty() {
        let (next, val) = step_rand48(ctx.state.rand48_seed);
        ctx.state.rand48_seed = next;
        return Ok(ArithVal::Float(val));
    }
    if !is_valid_ident(trimmed) {
        return Err(VmError::Runtime(format!(
            "not an identifier: {}",
            String::from_utf8_lossy(trimmed),
        )));
    }
    let sym = ctx.state.intern(trimmed);
    let mode = ctx.state.policy.scope_mode;
    let initial_seed = ctx
        .state
        .scopes
        .try_get(sym, mode)?
        .and_then(|slot| slot.value.as_ref())
        .and_then(|val| {
            let scalar = val.to_scalar_bytes(b' ');
            decode_rand48_seed(scalar.as_bytes())
        });
    let seed = match initial_seed {
        Some(s) => s,
        None => {
            let (fresh, _) = step_rand48(ctx.state.rand48_seed);
            ctx.state.rand48_seed = fresh;
            fresh
        }
    };
    let (next, val) = step_rand48(seed);
    let encoded = encode_rand48_seed(next);
    let policy = ctx.state.policy.clone();
    ctx.state.scopes.set_var(
        sym,
        Value::Scalar(encoded),
        osh_hir::AssignScope::Default,
        &policy,
    )?;
    Ok(ArithVal::Float(val))
}
