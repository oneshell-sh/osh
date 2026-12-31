//! Dynamic Zsh arithmetic string evaluation, diagnostic formatting, and module math-function helpers.

use osh_core::{DialectId, Fd, int_constant_len, is_valid_ident, parse_int_constant};
use std::sync::Arc;

use osh_hir::ArithText;
use osh_state::zsh_tables::ModuleFeatureKind;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;

use crate::arith::mathfunc::{
    decode_rand48_seed, encode_rand48_seed, format_wrong_arity, step_rand48,
};
use crate::arith::parse::{parse_zsh_number, read_var_arith};
use crate::arith::{ArithVal, eval_arith};
use crate::error::VmError;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::mod_autoload::{ModAutoloadOutcome, try_autoload_module_feature};
use crate::vm::{ExecCtx, ShellVm};

/// Maximum nested dynamic arithmetic string evaluation depth.
const MAX_ARITH_STR_DEPTH: u8 = 16;

/// Maximum number of values that refer to each other in Bash. It is even, like Bash's own larger
/// limit, so that the error names the same variable of a pair.
const MAX_SH_VALUE_DEPTH: u8 = 62;

/// Words the syntax error `msg` of the parser.
pub(super) fn syntax_error(state: &ShellState, msg: &str) -> VmError {
    VmError::Arith(if state.core.options.dialect == DialectId::Zsh {
        format_arith_error(msg)
    } else {
        msg.to_owned()
    })
}

/// Evaluates the value of a Bash or POSIX variable, or an argument that must be a number.
pub(super) fn eval_sh_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> Result<ArithVal, VmError> {
    let text = raw.trim_ascii();
    if text.is_empty() {
        return Ok(ArithVal::Int(0));
    }
    if let Some(n) = signed_int_constant(text) {
        return Ok(ArithVal::Int(n));
    }
    if ctx.vm.arith_str_depth >= MAX_SH_VALUE_DEPTH {
        let msg = ArithText::describe_at(raw, 0, "expression recursion level exceeded");
        return Err(VmError::Arith(msg));
    }
    if !is_valid_ident(text) {
        return eval_arith_str_strict(ctx, raw, 0);
    }
    let sym = ctx.state.intern(text);
    ctx.vm.arith_str_depth += 1;
    let val = read_var_arith(ctx, sym, 0);
    ctx.vm.arith_str_depth -= 1;
    val
}

/// Reads an optionally signed integer constant, the usual form of a number in Bash.
pub(crate) fn signed_int_constant(text: &[u8]) -> Option<i64> {
    if text == b"0" {
        return Some(0);
    }
    if !text.is_empty()
        && text.len() <= 18
        && matches!(text[0], b'1'..=b'9')
        && text.iter().all(u8::is_ascii_digit)
    {
        let mut n = 0i64;
        for &b in text {
            n = n * 10 + i64::from(b - b'0');
        }
        return Some(n);
    }
    let (negative, digits) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    if digits.is_empty() || int_constant_len(digits) != digits.len() {
        return None;
    }
    let n = parse_int_constant(digits).ok()?;
    Some(if negative { n.wrapping_neg() } else { n })
}

/// Reads the integer a variable holds, if its text is a plain number in the active dialect.
pub(crate) fn stored_int(state: &ShellState, text: &[u8]) -> Option<i64> {
    if state.core.options.dialect == DialectId::Zsh {
        match parse_zsh_number(text)? {
            ArithVal::Int(n) => Some(n),
            _ => None,
        }
    } else {
        signed_int_constant(text.trim_ascii())
    }
}

impl ShellVm {
    /// Evaluates the arithmetic expression `text`, which has been expanded already.
    ///
    /// # Errors
    ///
    /// Returns [`VmError::Arith`] if the expression is malformed or has no value.
    pub fn eval_arith_text<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
        text: &[u8],
    ) -> Result<ArithVal, VmError> {
        let mut ctx = ExecCtx::new(state, world, builtins, host, self);
        let val = eval_arith_str_strict(&mut ctx, text, 0)?;
        ctx.state.core.last_arith_val = val.as_last_result();
        Ok(val)
    }
}

/// Formats a parser/evaluator arithmetic diagnostic using Zsh's prefix rules.
///
/// Zsh omits `bad math expression: ` for `invalid base (...)` and `bad base syntax`.
pub(crate) fn format_arith_error(msg: &str) -> String {
    if msg.starts_with("bad math expression:")
        || msg.starts_with("invalid base (")
        || matches!(msg, "bad base syntax" | "bad output format specification")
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
            VmError::Arith(format!(
                "bad math expression: operator expected at `{rest}'"
            ))
        })
    } else {
        s.parse::<i64>()
            .map_err(|_| VmError::Arith(format!("bad math expression: {s}")))
    }
}

/// Evaluates an arbitrary Zsh arithmetic expression string strictly, returning `Err` on syntax error.
pub(crate) fn eval_arith_str_strict<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    depth: u8,
) -> Result<ArithVal, VmError> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(ArithVal::Int(0));
    }
    let dialect = ctx.state.core.options.dialect;
    if dialect == DialectId::Bash && raw.contains(&b'[') {
        let key_base = ctx.state.session.bash_arith_keys.len();
        let prep_res = crate::arith::bash_dynamic::preprocess_bash_arith_str(ctx, raw);
        let res = match prep_res {
            Ok(eff) => eval_arith_str_strict_preprocessed(ctx, &eff, depth),
            Err(err) => Err(err),
        };
        let res = match res {
            Err(VmError::Arith(mut msg)) if ctx.state.session.bash_arith_keys.len() > key_base => {
                for (offset, key) in ctx.state.session.bash_arith_keys[key_base..]
                    .iter()
                    .enumerate()
                {
                    let pat = format!("__oshk_{}", key_base + offset);
                    if msg.contains(&pat) {
                        msg = msg.replace(&pat, &String::from_utf8_lossy(key.as_bytes()));
                    }
                }
                Err(VmError::Arith(msg))
            }
            other => other,
        };
        ctx.state.session.bash_arith_keys.truncate(key_base);
        return res;
    }
    eval_arith_str_strict_preprocessed(ctx, raw, depth)
}

pub(crate) fn eval_arith_str_strict_preprocessed<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    eff_raw: &[u8],
    depth: u8,
) -> Result<ArithVal, VmError> {
    if eff_raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(ArithVal::Int(0));
    }
    let dialect = ctx.state.core.options.dialect;
    if dialect == DialectId::Zsh
        && (depth >= MAX_ARITH_STR_DEPTH || ctx.vm.arith_str_depth >= MAX_ARITH_STR_DEPTH)
    {
        return Ok(ArithVal::Int(0));
    }
    let Some(parser) = ctx.vm.runtime_parser.map(|select| select(dialect)) else {
        return Err(VmError::Arith(format!(
            "bad math expression: {}",
            String::from_utf8_lossy(eff_raw)
        )));
    };
    let opts = ctx.state.syntax_view();
    let (unit, aid) =
        match (parser.arith)(Arc::make_mut(&mut ctx.state.core.interner), &opts, eff_raw) {
            Ok(parsed) => parsed,
            Err(msg) => return Err(syntax_error(ctx.state, &msg)),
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
    let dialect = ctx.state.core.options.dialect;
    let Some(parser) = ctx.vm.runtime_parser.map(|select| select(dialect)) else {
        return Ok(None);
    };
    let opts = ctx.state.syntax_view();
    let Ok((unit, aid)) = (parser.arith)(Arc::make_mut(&mut ctx.state.core.interner), &opts, raw)
    else {
        return Ok(None);
    };
    ctx.vm.arith_str_depth += 1;
    let res = eval_arith(ctx, &unit, aid);
    ctx.vm.arith_str_depth -= 1;
    res.map(Some)
}

/// Returns `true` if `module` is loaded and math function `func` is enabled via module features.
pub(super) fn is_module_math_func_enabled(state: &ShellState, module: &[u8], func: &[u8]) -> bool {
    if !state.session.modules.is_loaded(module) {
        return false;
    }
    match state.session.modules.features.enabled_features(module) {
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
        return Err(VmError::Arith(format_wrong_arity(
            b"systell", args, raw_args,
        )));
    }
    let fd_num = args[0].to_int();
    if fd_num < 0 || fd_num > i64::from(i32::MAX) {
        return Err(VmError::Arith("file descriptor out of range".to_owned()));
    }
    let Ok(fd) = Fd::new(fd_num as i32) else {
        return Err(VmError::Arith("file descriptor out of range".to_owned()));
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
    let trimmed = raw_arg.trim_ascii();
    if trimmed.is_empty() {
        let (next, val) = step_rand48(ctx.state.core.rng.rand48_seed);
        ctx.state.core.rng.rand48_seed = next;
        return Ok(ArithVal::Float(val));
    }
    if !is_valid_ident(trimmed) {
        return Err(VmError::Arith(format!(
            "not an identifier: {}",
            String::from_utf8_lossy(trimmed),
        )));
    }
    let sym = ctx.state.intern(trimmed);
    let initial_seed = ctx
        .state
        .core
        .scopes
        .try_get(sym)?
        .and_then(|slot| slot.value.as_ref())
        .and_then(|val| {
            let scalar = val.to_scalar_bytes(b' ');
            decode_rand48_seed(scalar.as_bytes())
        });
    let seed = match initial_seed {
        Some(s) => s,
        None => {
            let (fresh, _) = step_rand48(ctx.state.core.rng.rand48_seed);
            ctx.state.core.rng.rand48_seed = fresh;
            fresh
        }
    };
    let (next, val) = step_rand48(seed);
    let encoded = encode_rand48_seed(next);
    let policy = ctx.state.core.options;
    ctx.state.core.scopes.set_var(
        sym,
        Value::Scalar(encoded),
        osh_hir::AssignScope::Default,
        &policy,
    )?;
    Ok(ArithVal::Float(val))
}
