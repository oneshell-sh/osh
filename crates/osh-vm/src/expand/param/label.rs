//! What error messages call a parameter and its elements.

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::{ArithExpr, ArithId, HirUnit, ParamExpand, ParamTarget, SpecialParam, Subscript};
use osh_state::{ShellState, StateError};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::vm::diag::write_diag_stderr;

/// The parameter that `param` expands: `name`, `name[subscript]`, `1` or `!name`.
///
/// `sym` is the variable the target turned out to be. Returns `None` for a special parameter
/// without a subscript.
pub(in crate::expand) fn param_label(
    state: &ShellState,
    unit: &HirUnit,
    sym: Option<Symbol>,
    param: &ParamExpand,
) -> Option<String> {
    let mut name = match &param.target {
        ParamTarget::Indirect(inner) if state.core.options.dialect != DialectId::Zsh => {
            let sym = match inner.target {
                ParamTarget::Named(sym) => Some(sym),
                _ => None,
            };
            format!("!{}", param_label(state, unit, sym, inner)?)
        }
        ParamTarget::Positional(n)
            if state.core.options.dialect == DialectId::Bash && !param.braced =>
        {
            format!("${n}")
        }
        ParamTarget::Positional(n) => n.to_string(),
        ParamTarget::Special(SpecialParam::AllAt) if param.subscript.is_none() => "@".to_owned(),
        ParamTarget::Special(SpecialParam::AllStar) if param.subscript.is_none() => "*".to_owned(),
        ParamTarget::Special(SpecialParam::ArgCount) if param.subscript.is_none() => "#".to_owned(),
        ParamTarget::Special(SpecialParam::Status) if param.subscript.is_none() => "?".to_owned(),
        ParamTarget::Special(SpecialParam::Pid) if param.subscript.is_none() => "$".to_owned(),
        ParamTarget::Special(SpecialParam::LastBgPid) if param.subscript.is_none() => {
            "!".to_owned()
        }
        ParamTarget::Special(SpecialParam::Flags) if param.subscript.is_none() => "-".to_owned(),
        ParamTarget::Special(SpecialParam::Arg0) if param.subscript.is_none() => "0".to_owned(),
        ParamTarget::Special(SpecialParam::LastArg) if param.subscript.is_none() => "_".to_owned(),
        target => {
            let sym = match target {
                ParamTarget::Named(named) => {
                    if state.core.options.dialect != DialectId::Zsh {
                        Some(*named)
                    } else {
                        sym.or(Some(*named))
                    }
                }
                _ => sym,
            };
            String::from_utf8_lossy(state.core.interner.try_resolve(sym?)?).into_owned()
        }
    };
    if let Some(subscript) = &param.subscript {
        let source = subscript_source(state, unit, subscript);
        name.push_str(&format!("[{}]", String::from_utf8_lossy(source.as_bytes())));
    }
    Some(name)
}

/// Names an expansion that may have followed a reference: `written` is what the source says and
/// `param` what it led to. Bash shows the former, Zsh the latter.
pub(in crate::expand) fn evaluated_label(
    state: &ShellState,
    written: (&HirUnit, &ParamExpand),
    param: (&HirUnit, &ParamExpand),
    sym: Option<Symbol>,
) -> Option<String> {
    let (unit, shown) = match state.core.options.dialect {
        DialectId::Zsh => param,
        _ => written,
    };
    param_label(state, unit, sym, shown)
}

/// A subscript as it was written.
pub(crate) fn subscript_source(
    state: &ShellState,
    unit: &HirUnit,
    subscript: &Subscript,
) -> SmallBytes {
    match subscript {
        Subscript::At => SmallBytes::from("@"),
        Subscript::Star => SmallBytes::from("*"),
        Subscript::Index(index) => arith_subscript_source(state, unit, *index),
        Subscript::Key(key)
        | Subscript::IndexOrKey { key, .. }
        | Subscript::Slice {
            raw_key: Some(key), ..
        } => SmallBytes::from_slice(unit.written_text(*key)),
        Subscript::Slice { raw_key: None, .. } => SmallBytes::empty(),
    }
}

/// The subscript `index` of an arithmetic operand as it was written.
pub(crate) fn arith_subscript_source(
    state: &ShellState,
    unit: &HirUnit,
    index: ArithId,
) -> SmallBytes {
    if let Some(source) = unit.arith_text(index) {
        return source.text.clone();
    }
    match unit.arith(index) {
        Some((ArithExpr::Var(sym), _)) => state.core.interner.resolve_small(*sym).clone(),
        Some((ArithExpr::Int(n), _)) => SmallBytes::from(n.to_string()),
        _ => SmallBytes::empty(),
    }
}

/// Warns that a negative subscript of `name` lies before the first element, which reads as unset.
pub(crate) fn warn_bad_subscript<W: OsWorld>(state: &ShellState, world: &mut W, name: &[u8]) {
    write_diag_stderr(
        state,
        world,
        None,
        &[name, b": bad array subscript"].concat(),
    );
}

/// Names the element that a write was meant for in `err`, which comes from the array.
pub(crate) fn name_element(err: StateError, name: &[u8], subscript: &[u8]) -> VmError {
    match err {
        StateError::BadSubscript => VmError::Runtime(format!(
            "{}[{}]: {err}",
            String::from_utf8_lossy(name),
            String::from_utf8_lossy(subscript),
        )),
        err => VmError::State(err),
    }
}
