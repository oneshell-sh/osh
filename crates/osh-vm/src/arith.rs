//! Full Zsh/POSIX arithmetic expression evaluator (`(( ... ))`, `$(( ... ))`, subscripts).

mod bash_dynamic;
mod bash_dynamic_str;
mod element;
pub(crate) mod mathfunc;
mod ops;
pub(crate) mod parse;
pub(crate) mod store;
pub(crate) mod str_eval;

use osh_core::{SmallBytes, Symbol};
use osh_hir::{ArithAssignOp, ArithBinOp, ArithExpr, ArithId, ArithUnaryOp, HirUnit, WordId};
use osh_state::number_format::{format_zsh_arith_float, format_zsh_arith_int};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;

use crate::arith::element::{
    SubscriptLoc, eval_subscript_loc, read_subscript_arith, read_subscript_at_loc,
    write_arith_target_at_loc,
};
pub use crate::arith::mathfunc::eval_math_func;
use crate::arith::mathfunc::{eval_math_func_with_raw, format_wrong_arity};
use crate::arith::ops::eval_binary_op;
pub(crate) use crate::arith::parse::{coerce_scalar_to_arith, eval_assoc_key};
use crate::arith::parse::{
    eval_char_literal, read_char_code_var, read_var_arith, write_arith_target,
};
use crate::arith::store::format_number;
pub(crate) use crate::arith::str_eval::{eval_rand48, signed_int_constant, stored_int};
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Expands `word_id` as an arithmetic operand word (preserving Bash associative-array
/// subscripts such as `assoc[$key]` across single-pass expansion) and evaluates it,
/// returning `(expanded_display_bytes, arith_result)`.
pub(crate) fn expand_arith_string<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<(SmallBytes, Result<ArithVal, VmError>), VmError> {
    if ctx.state.core.options.dialect == osh_core::DialectId::Bash {
        bash_dynamic::expand_and_eval_bash_arith_word(ctx, unit, word_id)
    } else {
        let text = expand_word_scalar(ctx, unit, word_id)?;
        let res = coerce_scalar_to_arith(ctx, text.as_bytes(), 0);
        Ok((text, res))
    }
}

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

    /// The form in which the shell remembers the last result for user math functions.
    pub(crate) const fn as_last_result(self) -> (i64, bool, f64) {
        (
            self.to_int(),
            matches!(self, Self::Float(_)),
            self.to_float(),
        )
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
            Self::Int(n) => {
                let mut buf = [0u8; 24];
                let mut pos = buf.len();
                let mut v = n.unsigned_abs();
                if v == 0 {
                    pos -= 1;
                    buf[pos] = b'0';
                } else {
                    while v > 0 {
                        pos -= 1;
                        buf[pos] = b'0' + (v % 10) as u8;
                        v /= 10;
                    }
                }
                if n < 0 {
                    pos -= 1;
                    buf[pos] = b'-';
                }
                SmallBytes::from_slice(&buf[pos..])
            }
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
        && ctx.state.core.options.get(osh_core::OptId::CPrecedences)
    {
        unit.c_prec_arith_for(id).unwrap_or(id)
    } else {
        id
    };
    let (expr, _) = unit
        .arith(id)
        .ok_or_else(|| VmError::Runtime(format!("invalid arith handle {id}")))?;
    let force_float = ctx.state.core.options.get(osh_core::OptId::ForceFloat);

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
            if ctx.state.core.options.dialect == osh_core::DialectId::Bash {
                bash_dynamic::eval_bash_arith_dynamic(ctx, unit, *word_id)
            } else {
                let expanded = expand_word_scalar(ctx, unit, *word_id)?;
                str_eval::eval_arith_str_strict(ctx, expanded.as_bytes(), 0)
            }
        }
        ArithExpr::LeadingZeroInt(raw) => {
            let val = str_eval::eval_leading_zero_int(
                raw.as_bytes(),
                ctx.state.core.options.get(osh_core::OptId::OctalZeroes),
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
        ArithExpr::Format { output, expr } => {
            let v = eval_arith(ctx, unit, *expr)?;
            Ok(format_number(ctx.state, v, *output))
        }
        ArithExpr::Error(msg) => Err(str_eval::syntax_error(
            ctx.state,
            &String::from_utf8_lossy(msg.as_bytes()),
        )),
        ArithExpr::Call {
            name,
            args,
            raw_args,
        } => eval_math_call(ctx, unit, *name, args, raw_args.as_ref()),
        ArithExpr::Unary { op, expr } => eval_unary(ctx, unit, *op, *expr),
        ArithExpr::Binary { op, lhs, rhs } => eval_binary(ctx, unit, id, *op, *lhs, *rhs),
        ArithExpr::Assign {
            op,
            target,
            index,
            value,
        } => eval_assign(ctx, unit, id, *op, *target, *index, *value),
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
        ArithExpr::PreInc { var, index } => eval_inc_dec(ctx, unit, id, *var, *index, 1, true),
        ArithExpr::PreDec { var, index } => eval_inc_dec(ctx, unit, id, *var, *index, -1, true),
        ArithExpr::PostInc { var, index } => eval_inc_dec(ctx, unit, id, *var, *index, 1, false),
        ArithExpr::PostDec { var, index } => eval_inc_dec(ctx, unit, id, *var, *index, -1, false),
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

/// Returns the builtin a command runs when its name is fixed and no function shadows it.
pub(crate) fn pure_builtin_head<'a>(
    unit: &HirUnit,
    args: &'a [WordId],
    state: &ShellState,
) -> Option<osh_hir::CommandHead<'a>> {
    let head = unit.command_head(args)?;
    let name = head.name.as_bytes();
    let shadowed = || {
        state.core.disabled_builtins.contains(name)
            || state.core.interner.lookup(name).is_some_and(|s| {
                state.core.functions.contains(s) || state.session.autoloads.contains(s)
            })
    };
    (head.forced_builtin || !shadowed()).then_some(head)
}

fn eval_math_call<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    name: Symbol,
    arg_ids: &[ArithId],
    raw_args: Option<&SmallBytes>,
) -> Result<ArithVal, VmError> {
    let fn_name = ctx
        .state
        .core
        .interner
        .try_resolve(name)
        .unwrap_or(b"")
        .to_vec();
    if let Some(spec) = ctx
        .state
        .session
        .math_funcs
        .get(fn_name.as_slice())
        .cloned()
    {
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
                        Some((ArithExpr::Var(sym), _)) => ctx
                            .state
                            .core
                            .interner
                            .try_resolve(*sym)
                            .unwrap_or(b"")
                            .to_vec(),
                        _ => {
                            return Err(VmError::Arith("not an identifier: rand48".to_owned()));
                        }
                    },
                    None => {
                        return Err(VmError::Arith(format_wrong_arity(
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
    Err(VmError::Arith(format!(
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
        return Err(VmError::Arith(format!(
            "wrong number of arguments: {}({})",
            String::from_utf8_lossy(fn_name),
            raw_args.map_or_else(String::new, |r| String::from_utf8_lossy(r.as_bytes())
                .into_owned()),
        )));
    }
    let is_function = |state: &ShellState| {
        state
            .core
            .interner
            .lookup(spec.shell_func.as_bytes())
            .is_some_and(|sym| {
                state.core.functions.contains(sym) || state.session.autoloads.contains(sym)
            })
    };
    if !is_function(ctx.state) {
        return Err(VmError::Arith(format!(
            "no such function: {}",
            String::from_utf8_lossy(spec.shell_func.as_bytes())
        )));
    }
    let prev_arith = ctx.state.core.last_arith_val;
    ctx.state.core.next_arg0 = Some(SmallBytes::from_slice(fn_name));
    ctx.state.core.last_arith_val = (0, false, 0.0);
    let res = ctx
        .host
        .call_function(ctx.state, ctx.world, spec.shell_func.as_bytes(), &str_args);
    let result_tuple = ctx.state.core.last_arith_val;
    ctx.state.core.next_arg0 = None;
    ctx.state.core.last_arith_val = prev_arith;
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
                Err(VmError::Arith(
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
    id: ArithId,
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
    eval_binary_op(unit, id, op, lhs, rhs)
}

fn eval_assign<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: ArithId,
    op: ArithAssignOp,
    target: Symbol,
    index: Option<ArithId>,
    value_id: ArithId,
) -> Result<ArithVal, VmError> {
    if index.is_none() && parse::is_zsh_inf_or_nan_ident(ctx.state, target) {
        return Err(VmError::Arith(
            "bad math expression: lvalue required".to_owned(),
        ));
    }
    if let Some(index) = index
        && unit.reads_value_before_subscript(op)
    {
        let value = eval_arith(ctx, unit, value_id)?;
        let loc = eval_subscript_loc(ctx, unit, target, index)?;
        return write_arith_target_at_loc(ctx, unit, (id, target, index), loc, value);
    }
    let loc = index
        .map(|index| eval_subscript_loc(ctx, unit, target, index))
        .transpose()?;
    let current = |ctx: &mut ExecCtx<'_, W, B>| match &loc {
        Some(l) => read_subscript_at_loc(ctx, target, l),
        None => read_var_arith(ctx, target, 0),
    };
    let short_circuit = match op {
        ArithAssignOp::LogAndAssign => Some(false),
        ArithAssignOp::LogOrAssign => Some(true),
        _ => None,
    };
    let reads_first = short_circuit.is_some()
        || (op != ArithAssignOp::Assign && unit.reads_assign_target_first());
    let before = if reads_first {
        Some(current(ctx)?)
    } else {
        None
    };
    let rhs = match before {
        // The result does not depend on the value then.
        Some(val) if short_circuit == Some(val.is_truthy()) => val,
        _ => eval_arith(ctx, unit, value_id)?,
    };
    let result = match op.binary() {
        None => rhs,
        Some(binary) => {
            let current = match before {
                Some(val) => val,
                None => current(ctx)?,
            };
            eval_binary_op(unit, id, binary, current, rhs)?
        }
    };
    match loc.zip(index) {
        Some((loc, index)) => {
            write_arith_target_at_loc(ctx, unit, (id, target, index), loc, result)
        }
        None => write_arith_target(ctx, target, result, unit.arith_format(id)),
    }
}

fn eval_inc_dec<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    id: ArithId,
    var: Symbol,
    index: Option<ArithId>,
    delta: i64,
    is_pre: bool,
) -> Result<ArithVal, VmError> {
    let loc: Option<SubscriptLoc> = match index {
        Some(idx_id) => Some(eval_subscript_loc(ctx, unit, var, idx_id)?),
        None => {
            if parse::is_zsh_inf_or_nan_ident(ctx.state, var) {
                return Err(VmError::Arith(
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
    let stored = match loc.zip(index) {
        Some((loc, index)) => write_arith_target_at_loc(ctx, unit, (id, var, index), loc, next)?,
        None => write_arith_target(ctx, var, next, unit.arith_format(id))?,
    };
    Ok(if is_pre { stored } else { cur })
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
