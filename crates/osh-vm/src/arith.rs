//! Full Zsh/POSIX arithmetic expression evaluator (`(( ... ))`, `$(( ... ))`, subscripts).

pub(crate) mod mathfunc;
pub(crate) mod parse;
mod str_eval;

use osh_core::{SmallBytes, Symbol};
use osh_hir::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, HirUnit, WordId, WordPart,
};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;

pub use crate::arith::mathfunc::eval_math_func;
use crate::arith::mathfunc::{
    eval_math_func_with_raw, format_wrong_arity, format_zsh_arith_float, format_zsh_arith_int,
};
use crate::arith::parse::{
    SubscriptLoc, eval_char_literal, eval_subscript_loc, read_char_code_var, read_subscript_arith,
    read_subscript_at_loc, read_var_arith, write_arith_target, write_arith_target_at_loc,
};
pub(crate) use crate::arith::parse::{coerce_scalar_to_arith, eval_assoc_key};
pub(crate) use crate::arith::str_eval::eval_rand48;
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluated numeric value inside a shell arithmetic expression.
#[derive(Copy, Clone, PartialEq, Debug)]
pub enum ArithVal {
    Int(i64),
    Float(f64),
    FormattedInt {
        value: i64,
        base: u8,
        no_radix: bool,
        sep_group: u8,
        c_bases: bool,
        octal_zeroes: bool,
    },
    FormattedFloat {
        value: f64,
        sep_group: u8,
    },
}

impl ArithVal {
    /// Returns `true` when this value is floating-point.
    #[inline]
    #[must_use]
    pub const fn is_float(self) -> bool {
        matches!(self, Self::Float(_) | Self::FormattedFloat { .. })
    }

    /// Returns `true` when the value is non-zero.
    #[inline]
    #[must_use]
    pub fn is_truthy(self) -> bool {
        match self {
            Self::Int(n) | Self::FormattedInt { value: n, .. } => n != 0,
            Self::Float(f) | Self::FormattedFloat { value: f, .. } => f != 0.0,
        }
    }

    /// Coerces the value to a 64-bit signed integer.
    #[inline]
    #[must_use]
    pub const fn to_int(self) -> i64 {
        match self {
            Self::Int(n) | Self::FormattedInt { value: n, .. } => n,
            Self::Float(f) | Self::FormattedFloat { value: f, .. } => f as i64,
        }
    }

    /// Coerces the value to a 64-bit IEEE-754 float.
    #[inline]
    #[must_use]
    pub const fn to_float(self) -> f64 {
        match self {
            Self::Int(n) | Self::FormattedInt { value: n, .. } => n as f64,
            Self::Float(f) | Self::FormattedFloat { value: f, .. } => f,
        }
    }

    /// Converts this arithmetic result into a [`Value`].
    #[inline]
    #[must_use]
    pub const fn to_value(self) -> Value {
        match self {
            Self::Int(n) | Self::FormattedInt { value: n, .. } => Value::Integer(n),
            Self::Float(f) | Self::FormattedFloat { value: f, .. } => Value::Float(f),
        }
    }

    /// Formats this arithmetic result as shell scalar bytes.
    #[must_use]
    pub fn to_small_bytes(self) -> SmallBytes {
        match self {
            Self::Int(n) => SmallBytes::from(n.to_string()),
            Self::Float(f) => format_zsh_arith_float(f, 0),
            Self::FormattedInt {
                value,
                base,
                no_radix,
                sep_group,
                c_bases,
                octal_zeroes,
            } => format_zsh_arith_int(value, base, no_radix, sep_group, c_bases, octal_zeroes),
            Self::FormattedFloat { value, sep_group } => format_zsh_arith_float(value, sep_group),
        }
    }
}

/// Evaluates an [`ArithExpr`] in `unit` using Zsh/POSIX integer and floating-point semantics.
///
/// # Errors
///
/// Returns [`VmError`] on division/remainder by zero, overflow, invalid bitwise float use,
/// readonly variable assignment, unknown math function, or invalid HIR handle.
pub fn eval_arith<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: ArithId,
) -> Result<ArithVal, VmError> {
    let id = if !unit.arith_c_prec.is_empty()
        && ctx.state.hot_opt(osh_state::HotOptions::C_PRECEDENCES)
    {
        unit.c_prec_arith_for(id).unwrap_or(id)
    } else {
        id
    };
    let (expr, _) = unit
        .arith(id)
        .ok_or_else(|| VmError::Runtime(format!("invalid arith handle {id}")))?;
    let force_float = ctx.state.hot_opt(osh_state::HotOptions::FORCE_FLOAT);

    match expr {
        ArithExpr::Int(n) => Ok(if force_float {
            ArithVal::Float(*n as f64)
        } else {
            ArithVal::Int(*n)
        }),
        ArithExpr::Float(f) => Ok(ArithVal::Float(*f)),
        ArithExpr::Var(sym) => {
            let v = read_var_arith(ctx, *sym, 0)?;
            Ok(if force_float {
                ArithVal::Float(v.to_float())
            } else {
                v
            })
        }
        ArithExpr::Subscript { var, index } => {
            let v = read_subscript_arith(ctx, unit, *var, *index)?;
            Ok(if force_float {
                ArithVal::Float(v.to_float())
            } else {
                v
            })
        }
        ArithExpr::Word(word_id) => {
            let expanded = expand_word_scalar(ctx, unit, *word_id)?;
            coerce_scalar_to_arith(ctx, expanded.as_bytes(), 0)
        }
        ArithExpr::Dynamic(word_id) => {
            let expanded = expand_word_scalar(ctx, unit, *word_id)?;
            str_eval::eval_arith_str_strict(ctx, expanded.as_bytes(), 0)
        }
        ArithExpr::LeadingZeroInt(raw) => {
            let val = str_eval::eval_leading_zero_int(
                raw.as_bytes(),
                ctx.state.hot_opt(osh_state::HotOptions::OCTAL_ZEROES),
            )?;
            Ok(if force_float {
                ArithVal::Float(val as f64)
            } else {
                ArithVal::Int(val)
            })
        }
        ArithExpr::CharCode(sym) => Ok(ArithVal::Int(read_char_code_var(ctx, *sym))),
        ArithExpr::CharLiteral { raw, next_byte } => {
            eval_char_literal(ctx, raw.as_bytes(), *next_byte).map(ArithVal::Int)
        }
        ArithExpr::Format {
            base,
            no_radix,
            sep_group,
            expr: inner,
        } => {
            let v = eval_arith(ctx, unit, *inner)?;
            let c_bases = ctx.state.hot_opt(osh_state::HotOptions::C_BASES);
            let octal_zeroes = ctx.state.hot_opt(osh_state::HotOptions::OCTAL_ZEROES);
            let group = sep_group.unwrap_or(0);
            if v.is_float() {
                Ok(ArithVal::FormattedFloat {
                    value: v.to_float(),
                    sep_group: group,
                })
            } else {
                Ok(ArithVal::FormattedInt {
                    value: v.to_int(),
                    base: base.unwrap_or(10),
                    no_radix: *no_radix,
                    sep_group: group,
                    c_bases,
                    octal_zeroes,
                })
            }
        }
        ArithExpr::Error(msg) => Err(VmError::Runtime(str_eval::format_arith_error(
            &String::from_utf8_lossy(msg.as_bytes()),
        ))),
        ArithExpr::Call {
            name,
            args,
            raw_args,
        } => eval_math_call(ctx, unit, *name, args, raw_args.as_ref()),
        ArithExpr::Unary { op, expr } => eval_unary(ctx, unit, *op, *expr),
        ArithExpr::Binary { op, lhs, rhs } => eval_binary(ctx, unit, *op, *lhs, *rhs),
        ArithExpr::Assign {
            op,
            target,
            index,
            value,
        } => eval_assign(ctx, unit, *op, *target, *index, *value),
        ArithExpr::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            if eval_arith(ctx, unit, *cond)?.is_truthy() {
                eval_arith(ctx, unit, *then_expr)
            } else {
                eval_arith(ctx, unit, *else_expr)
            }
        }
        ArithExpr::Comma { lhs, rhs } => {
            let _ = eval_arith(ctx, unit, *lhs)?;
            eval_arith(ctx, unit, *rhs)
        }
        ArithExpr::PreInc { var, index } => eval_inc_dec(ctx, unit, *var, *index, 1, true),
        ArithExpr::PreDec { var, index } => eval_inc_dec(ctx, unit, *var, *index, -1, true),
        ArithExpr::PostInc { var, index } => eval_inc_dec(ctx, unit, *var, *index, 1, false),
        ArithExpr::PostDec { var, index } => eval_inc_dec(ctx, unit, *var, *index, -1, false),
    }
}

/// Returns `true` when arithmetic expression `id` cannot invoke user functions or command substs.
pub(crate) fn arith_is_pure(unit: &HirUnit, id: ArithId) -> bool {
    arith_is_pure_rec(unit, id, 0)
}

fn arith_is_pure_rec(unit: &HirUnit, id: ArithId, depth: u8) -> bool {
    if depth > 32 {
        return false;
    }
    let Some((expr, _)) = unit.arith(id) else {
        return false;
    };
    match expr {
        ArithExpr::Int(_)
        | ArithExpr::Float(_)
        | ArithExpr::Var(_)
        | ArithExpr::LeadingZeroInt(_)
        | ArithExpr::CharCode(_)
        | ArithExpr::CharLiteral { .. }
        | ArithExpr::Error(_) => true,
        ArithExpr::Word(w) => crate::vm::word_is_pure_no_side_effect(unit, *w),
        ArithExpr::Subscript { index, .. } => arith_is_pure_rec(unit, *index, depth + 1),
        ArithExpr::Unary { expr, .. } | ArithExpr::Format { expr, .. } => {
            arith_is_pure_rec(unit, *expr, depth + 1)
        }
        ArithExpr::Binary { lhs, rhs, .. } | ArithExpr::Comma { lhs, rhs } => {
            arith_is_pure_rec(unit, *lhs, depth + 1) && arith_is_pure_rec(unit, *rhs, depth + 1)
        }
        ArithExpr::Assign { index, value, .. } => {
            index.is_none_or(|i| arith_is_pure_rec(unit, i, depth + 1))
                && arith_is_pure_rec(unit, *value, depth + 1)
        }
        ArithExpr::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            arith_is_pure_rec(unit, *cond, depth + 1)
                && arith_is_pure_rec(unit, *then_expr, depth + 1)
                && arith_is_pure_rec(unit, *else_expr, depth + 1)
        }
        ArithExpr::PreInc { index, .. }
        | ArithExpr::PreDec { index, .. }
        | ArithExpr::PostInc { index, .. }
        | ArithExpr::PostDec { index, .. } => {
            index.is_none_or(|i| arith_is_pure_rec(unit, i, depth + 1))
        }
        ArithExpr::Call { .. } | ArithExpr::Dynamic(_) => false,
    }
}

pub(crate) fn static_literal_bytes(unit: &HirUnit, wid: WordId) -> Option<&[u8]> {
    match unit.word(wid)?.0.parts.as_slice() {
        [WordPart::Literal { bytes, .. }] => Some(bytes.as_bytes()),
        _ => None,
    }
}

pub(crate) fn pure_builtin_head<'a>(
    unit: &'a HirUnit,
    args: &[WordId],
    state: &ShellState,
) -> Option<(&'a [u8], usize, bool)> {
    let first = static_literal_bytes(unit, *args.first()?)?;
    let (cmd, idx, forced) = if first == b"builtin" {
        (static_literal_bytes(unit, *args.get(1)?)?, 1usize, true)
    } else {
        (first, 0usize, false)
    };
    if !forced
        && (state.disabled_builtins.contains(cmd)
            || state
                .interner
                .lookup(cmd)
                .is_some_and(|s| state.functions.contains(s) || state.autoloads.contains(s)))
    {
        return None;
    }
    Some((cmd, idx, forced))
}

fn eval_math_call<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    name: Symbol,
    arg_ids: &[ArithId],
    raw_args: Option<&SmallBytes>,
) -> Result<ArithVal, VmError> {
    let fn_name = ctx.state.interner.try_resolve(name).unwrap_or(b"").to_vec();
    if let Some(spec) = ctx.state.math_funcs.get(fn_name.as_slice()).cloned() {
        return eval_user_math_func(ctx, unit, &fn_name, &spec, arg_ids, raw_args);
    }
    let raw_bytes = raw_args.map(SmallBytes::as_bytes);
    for attempt in 0..2 {
        if fn_name.as_slice() == b"systell"
            && str_eval::is_module_math_func_enabled(ctx.state, b"zsh/system", b"systell")
        {
            let mut vals = Vec::with_capacity(arg_ids.len());
            for &aid in arg_ids {
                vals.push(eval_arith(ctx, unit, aid)?);
            }
            return str_eval::eval_systell(ctx, &vals, raw_bytes);
        }
        if str_eval::is_module_math_func_enabled(ctx.state, b"zsh/example", &fn_name) {
            if fn_name.as_slice() == b"sum" {
                let mut is_float = false;
                let (mut isum, mut fsum) = (0i64, 0.0f64);
                for &aid in arg_ids {
                    match eval_arith(ctx, unit, aid)? {
                        ArithVal::Int(n) | ArithVal::FormattedInt { value: n, .. } => {
                            isum = isum.wrapping_add(n);
                            fsum += n as f64;
                        }
                        ArithVal::Float(f) | ArithVal::FormattedFloat { value: f, .. } => {
                            is_float = true;
                            fsum += f;
                        }
                    }
                }
                return Ok(if is_float {
                    ArithVal::Float(fsum)
                } else {
                    ArithVal::Int(isum)
                });
            }
            if fn_name.as_slice() == b"length" {
                return Ok(ArithVal::Int(raw_bytes.map_or(0, <[u8]>::len) as i64));
            }
        }
        if str_eval::is_module_math_func_enabled(ctx.state, b"zsh/mathfunc", &fn_name) {
            if fn_name.as_slice() == b"rand48" {
                let raw_arg = match raw_args {
                    Some(raw) => raw.as_bytes().to_vec(),
                    None if arg_ids.is_empty() => Vec::new(),
                    None if arg_ids.len() == 1 => match unit.arith(arg_ids[0]) {
                        Some((ArithExpr::Var(sym), _)) => {
                            ctx.state.interner.try_resolve(*sym).unwrap_or(b"").to_vec()
                        }
                        _ => {
                            return Err(VmError::Runtime("not an identifier: rand48".to_owned()));
                        }
                    },
                    None => {
                        return Err(VmError::Runtime(format_wrong_arity(
                            b"rand48",
                            &[],
                            raw_bytes,
                        )));
                    }
                };
                return eval_rand48(ctx, &raw_arg);
            }
            let mut vals = Vec::with_capacity(arg_ids.len());
            for &aid in arg_ids {
                vals.push(eval_arith(ctx, unit, aid)?);
            }
            return eval_math_func_with_raw(&fn_name, &vals, raw_bytes);
        }
        if attempt == 0 && str_eval::try_autoload_math_func(ctx, &fn_name)? {
            continue;
        }
        break;
    }
    Err(VmError::Runtime(format!(
        "unknown function: {}",
        String::from_utf8_lossy(&fn_name)
    )))
}

fn eval_user_math_func<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    fn_name: &[u8],
    spec: &osh_state::MathFuncSpec,
    arg_ids: &[ArithId],
    raw_args: Option<&SmallBytes>,
) -> Result<ArithVal, VmError> {
    let str_args: Vec<SmallBytes> = if spec.string_arg {
        let raw = raw_args.map_or(b"".as_slice(), SmallBytes::as_bytes);
        if raw.is_empty() && spec.min_args == 0 {
            Vec::new()
        } else {
            vec![SmallBytes::from_slice(raw)]
        }
    } else {
        let mut out = Vec::with_capacity(arg_ids.len());
        for &aid in arg_ids {
            out.push(eval_arith(ctx, unit, aid)?.to_small_bytes());
        }
        out
    };
    let argc = str_args.len() as u32;
    if argc < spec.min_args || spec.max_args.is_some_and(|m| argc > m) {
        return Err(VmError::Runtime(format!(
            "wrong number of arguments: {}({})",
            String::from_utf8_lossy(fn_name),
            raw_args.map_or_else(String::new, |r| String::from_utf8_lossy(r.as_bytes())
                .into_owned()),
        )));
    }
    let mut cmd = Vec::with_capacity(spec.shell_func.len() + 32);
    cmd.extend_from_slice(spec.shell_func.as_bytes());
    for arg in &str_args {
        cmd.push(b' ');
        cmd.push(b'\'');
        for &b in arg.as_bytes() {
            if b == b'\'' {
                cmd.extend_from_slice(b"'\\''");
            } else {
                cmd.push(b);
            }
        }
        cmd.push(b'\'');
    }
    let prev_arith = ctx.state.last_arith_val;
    let prev_arg0 = std::mem::replace(&mut ctx.state.arg0, SmallBytes::from_slice(fn_name));
    let prev_farg0 = ctx.state.hot_opt(osh_state::HotOptions::FUNCTION_ARGZERO);
    let _ = ctx.state.set_zsh_option("functionargzero", false);
    ctx.state.last_arith_val = (0, false, 0.0);
    let dialect = ctx.state.policy.dialect;
    let res = ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &cmd);
    let result_tuple = ctx.state.last_arith_val;
    ctx.state.arg0 = prev_arg0;
    let _ = ctx.state.set_zsh_option("functionargzero", prev_farg0);
    ctx.state.last_arith_val = prev_arith;
    res?;
    Ok(if result_tuple.1 {
        ArithVal::Float(result_tuple.2)
    } else {
        ArithVal::Int(result_tuple.0)
    })
}

fn eval_unary<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: ArithUnaryOp,
    expr: ArithId,
) -> Result<ArithVal, VmError> {
    let v = eval_arith(ctx, unit, expr)?;
    match op {
        ArithUnaryOp::Plus => Ok(v),
        ArithUnaryOp::Neg => Ok(if v.is_float() {
            ArithVal::Float(-v.to_float())
        } else {
            ArithVal::Int(v.to_int().wrapping_neg())
        }),
        ArithUnaryOp::BitNot => {
            if v.is_float() {
                Err(VmError::Runtime(
                    "bitwise complement requires integer operand".to_owned(),
                ))
            } else {
                Ok(ArithVal::Int(!v.to_int()))
            }
        }
        ArithUnaryOp::LogNot => Ok(ArithVal::Int(i64::from(!v.is_truthy()))),
    }
}

fn eval_binary<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: ArithBinOp,
    lhs_id: ArithId,
    rhs_id: ArithId,
) -> Result<ArithVal, VmError> {
    match op {
        ArithBinOp::LogAnd => {
            let l = eval_arith(ctx, unit, lhs_id)?;
            if !l.is_truthy() {
                return Ok(ArithVal::Int(0));
            }
            let r = eval_arith(ctx, unit, rhs_id)?;
            return Ok(ArithVal::Int(i64::from(r.is_truthy())));
        }
        ArithBinOp::LogOr => {
            let l = eval_arith(ctx, unit, lhs_id)?;
            if l.is_truthy() {
                return Ok(ArithVal::Int(1));
            }
            let r = eval_arith(ctx, unit, rhs_id)?;
            return Ok(ArithVal::Int(i64::from(r.is_truthy())));
        }
        _ => {}
    }

    let lhs = eval_arith(ctx, unit, lhs_id)?;
    let rhs = eval_arith(ctx, unit, rhs_id)?;
    apply_binary_op(op, lhs, rhs)
}

fn apply_binary_op(op: ArithBinOp, lhs: ArithVal, rhs: ArithVal) -> Result<ArithVal, VmError> {
    if lhs.is_float() || rhs.is_float() {
        let a = lhs.to_float();
        let b = rhs.to_float();
        return match op {
            ArithBinOp::Add => Ok(ArithVal::Float(a + b)),
            ArithBinOp::Sub => Ok(ArithVal::Float(a - b)),
            ArithBinOp::Mul => Ok(ArithVal::Float(a * b)),
            ArithBinOp::Div => Ok(ArithVal::Float(a / b)),
            ArithBinOp::Rem => Ok(ArithVal::Float(a % b)),
            ArithBinOp::Pow => Ok(ArithVal::Float(a.powf(b))),
            ArithBinOp::Eq => Ok(ArithVal::Int(i64::from(a == b))),
            ArithBinOp::Ne => Ok(ArithVal::Int(i64::from(a != b))),
            ArithBinOp::Lt => Ok(ArithVal::Int(i64::from(a < b))),
            ArithBinOp::Le => Ok(ArithVal::Int(i64::from(a <= b))),
            ArithBinOp::Gt => Ok(ArithVal::Int(i64::from(a > b))),
            ArithBinOp::Ge => Ok(ArithVal::Int(i64::from(a >= b))),
            ArithBinOp::Shl
            | ArithBinOp::Shr
            | ArithBinOp::BitAnd
            | ArithBinOp::BitXor
            | ArithBinOp::BitOr => Err(VmError::Runtime(
                "bitwise operation requires integer operands".to_owned(),
            )),
            ArithBinOp::LogAnd | ArithBinOp::LogOr => {
                unreachable!("short-circuit logical ops handled earlier")
            }
        };
    }

    let a = lhs.to_int();
    let b = rhs.to_int();
    match op {
        ArithBinOp::Add => Ok(ArithVal::Int(a.wrapping_add(b))),
        ArithBinOp::Sub => Ok(ArithVal::Int(a.wrapping_sub(b))),
        ArithBinOp::Mul => Ok(ArithVal::Int(a.wrapping_mul(b))),
        ArithBinOp::Div => {
            if b == 0 {
                Err(VmError::Runtime("division by zero".to_owned()))
            } else {
                Ok(ArithVal::Int(a.wrapping_div(b)))
            }
        }
        ArithBinOp::Rem => {
            if b == 0 {
                Err(VmError::Runtime("division by zero".to_owned()))
            } else {
                Ok(ArithVal::Int(a.wrapping_rem(b)))
            }
        }
        ArithBinOp::Pow => {
            if b < 0 {
                return Err(VmError::Runtime(
                    "negative exponent in integer power".to_owned(),
                ));
            }
            Ok(ArithVal::Int(int_pow_wrapping(a, b as u64)))
        }
        ArithBinOp::Shl => Ok(ArithVal::Int(a.wrapping_shl((b & 63) as u32))),
        ArithBinOp::Shr => Ok(ArithVal::Int(a.wrapping_shr((b & 63) as u32))),
        ArithBinOp::BitAnd => Ok(ArithVal::Int(a & b)),
        ArithBinOp::BitXor => Ok(ArithVal::Int(a ^ b)),
        ArithBinOp::BitOr => Ok(ArithVal::Int(a | b)),
        ArithBinOp::Eq => Ok(ArithVal::Int(i64::from(a == b))),
        ArithBinOp::Ne => Ok(ArithVal::Int(i64::from(a != b))),
        ArithBinOp::Lt => Ok(ArithVal::Int(i64::from(a < b))),
        ArithBinOp::Le => Ok(ArithVal::Int(i64::from(a <= b))),
        ArithBinOp::Gt => Ok(ArithVal::Int(i64::from(a > b))),
        ArithBinOp::Ge => Ok(ArithVal::Int(i64::from(a >= b))),
        ArithBinOp::LogAnd | ArithBinOp::LogOr => {
            unreachable!("short-circuit logical ops handled earlier")
        }
    }
}

fn eval_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    op: ArithAssignOp,
    target: Symbol,
    index: Option<ArithId>,
    value_id: ArithId,
) -> Result<ArithVal, VmError> {
    let loc: Option<SubscriptLoc> = match index {
        Some(idx_id) => Some(eval_subscript_loc(ctx, unit, target, idx_id)?),
        None => {
            if parse::is_zsh_inf_or_nan_ident(ctx.state, target) {
                return Err(VmError::Runtime(
                    "bad math expression: lvalue required".to_owned(),
                ));
            }
            None
        }
    };
    let rhs = eval_arith(ctx, unit, value_id)?;
    let result = match op {
        ArithAssignOp::Assign => rhs,
        other => {
            let cur = match &loc {
                Some(l) => read_subscript_at_loc(ctx, target, l)?,
                None => read_var_arith(ctx, target, 0)?,
            };
            let bin = match other {
                ArithAssignOp::AddAssign => ArithBinOp::Add,
                ArithAssignOp::SubAssign => ArithBinOp::Sub,
                ArithAssignOp::MulAssign => ArithBinOp::Mul,
                ArithAssignOp::DivAssign => ArithBinOp::Div,
                ArithAssignOp::RemAssign => ArithBinOp::Rem,
                ArithAssignOp::ShlAssign => ArithBinOp::Shl,
                ArithAssignOp::ShrAssign => ArithBinOp::Shr,
                ArithAssignOp::BitAndAssign => ArithBinOp::BitAnd,
                ArithAssignOp::BitXorAssign => ArithBinOp::BitXor,
                ArithAssignOp::BitOrAssign => ArithBinOp::BitOr,
                ArithAssignOp::Assign => unreachable!(),
            };
            apply_binary_op(bin, cur, rhs)?
        }
    };
    match loc {
        Some(l) => write_arith_target_at_loc(ctx, target, l, result),
        None => write_arith_target(ctx, unit, target, None, result),
    }
}

fn eval_inc_dec<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    var: Symbol,
    index: Option<ArithId>,
    delta: i64,
    is_pre: bool,
) -> Result<ArithVal, VmError> {
    let loc: Option<SubscriptLoc> = match index {
        Some(idx_id) => Some(eval_subscript_loc(ctx, unit, var, idx_id)?),
        None => {
            if parse::is_zsh_inf_or_nan_ident(ctx.state, var) {
                return Err(VmError::Runtime(
                    "bad math expression: lvalue required".to_owned(),
                ));
            }
            None
        }
    };
    let cur = match &loc {
        Some(l) => read_subscript_at_loc(ctx, var, l)?,
        None => read_var_arith(ctx, var, 0)?,
    };
    let next = if cur.is_float() {
        ArithVal::Float(cur.to_float() + delta as f64)
    } else {
        ArithVal::Int(cur.to_int().wrapping_add(delta))
    };
    let stored = match loc {
        Some(l) => write_arith_target_at_loc(ctx, var, l, next)?,
        None => write_arith_target(ctx, unit, var, None, next)?,
    };
    Ok(if is_pre { stored } else { cur })
}

fn int_pow_wrapping(mut base: i64, mut exp: u64) -> i64 {
    let mut acc: i64 = 1;
    while exp > 0 {
        if (exp & 1) != 0 {
            acc = acc.wrapping_mul(base);
        }
        exp >>= 1;
        if exp > 0 {
            base = base.wrapping_mul(base);
        }
    }
    acc
}

pub(crate) fn builtin_may_mutate_export_flags(argv: &[SmallBytes]) -> bool {
    let slice = if argv.first().map(SmallBytes::as_bytes) == Some(b"builtin") {
        &argv[1..]
    } else {
        argv
    };
    let Some((cmd_sb, rest)) = slice.split_first() else {
        return false;
    };
    let cmd = cmd_sb.as_bytes();
    if cmd == b"export" {
        return true;
    }
    if matches!(cmd, b"integer" | b"float") {
        return rest.iter().any(|a| {
            let b = a.as_bytes();
            !b.contains(&b'=')
                || (matches!(b.first(), Some(b'-' | b'+'))
                    && b[1..].iter().any(|&c| matches!(c, b'x' | b'T')))
        });
    }
    crate::vm::exec::is_zsh_decl_builtin(cmd)
        && rest
            .iter()
            .map(SmallBytes::as_bytes)
            .take_while(|&b| b != b"--")
            .any(|b| {
                b.len() >= 2
                    && matches!(b[0], b'-' | b'+')
                    && b[1..]
                        .iter()
                        .any(|&c| matches!(c, b'x' | b'i' | b'F' | b'E' | b'U' | b'T'))
            })
}
