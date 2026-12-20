//! Zsh `(e)` parameter expansion flag (`${(e)var}`): expansion of text held in a value.
//!
//! The frontend parses the text, so it means the same as if it had been written in a
//! here-document.

use std::sync::Arc;

use osh_core::SmallBytes;
use osh_hir::{HirUnit, WordId};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::zsh_flags::ParamVal;
use crate::expand::{GlobMode, expand_word_fields_with_glob, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Performs the parameter, command and arithmetic expansions in `val`.
///
/// Outside double quotes, command substitutions split into words.
pub(super) fn eval_zsh_e_flag<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    in_double_quotes: bool,
) -> Result<ParamVal, VmError> {
    Ok(match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(text) if !has_expansion(&text) => ParamVal::Scalar(text),
        ParamVal::Scalar(text) => {
            let mut fields = eval_fields(ctx, &text, in_double_quotes)?;
            if in_double_quotes && fields.len() < 2 {
                ParamVal::Scalar(fields.pop().unwrap_or_default())
            } else {
                ParamVal::Array(fields)
            }
        }
        ParamVal::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for elem in elems {
                let fields = eval_fields(ctx, &elem, in_double_quotes)?;
                if fields.is_empty() {
                    out.push(SmallBytes::empty());
                } else {
                    out.extend(fields);
                }
            }
            ParamVal::Array(out)
        }
        ParamVal::Assoc(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k, eval_e_string(ctx, v)?));
            }
            ParamVal::Assoc(out)
        }
    })
}

/// Performs the expansions in `text` as if it were double-quoted.
pub(crate) fn eval_e_string<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: SmallBytes,
) -> Result<SmallBytes, VmError> {
    match parse(ctx, &text, true)? {
        Some((unit, word)) => expand_word_scalar(ctx, &unit, word),
        None => Ok(text),
    }
}

fn eval_fields<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: &SmallBytes,
    quoted: bool,
) -> Result<Vec<SmallBytes>, VmError> {
    match parse(ctx, text, quoted)? {
        Some((unit, word)) => expand_word_fields_with_glob(ctx, &unit, word, GlobMode::Disabled),
        None => Ok(vec![text.clone()]),
    }
}

/// Parses `text`, unless it stands for itself.
fn parse<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: &SmallBytes,
    quoted: bool,
) -> Result<Option<(HirUnit, WordId)>, VmError> {
    if !has_expansion(text) {
        return Ok(None);
    }
    let dialect = ctx.state.core.options.dialect;
    let Some(parser) = ctx.vm.runtime_parser.map(|select| select(dialect)) else {
        return Ok(None);
    };
    let opts = ctx.state.syntax_view();
    let interner = Arc::make_mut(&mut ctx.state.core.interner);
    (parser.text)(interner, &opts, text.as_bytes(), quoted)
        .map(Some)
        .map_err(|_| VmError::Runtime("bad substitution".to_owned()))
}

fn has_expansion(text: &SmallBytes) -> bool {
    text.as_bytes()
        .iter()
        .any(|b| matches!(b, b'$' | b'`' | b'\\'))
}
