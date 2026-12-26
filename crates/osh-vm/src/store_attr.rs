//! How the attributes of a variable change the text stored in it.
//!
//! `declare -i` evaluates every text assigned to the variable or to an element, whichever command
//! assigns it, and Bash converts the case then as well. Zsh converts the case when it reads a
//! scalar, and its arrays have no such attributes.

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{CaseMap, ShellState, Value, VarFlags, adopt_text_base};
use osh_sys::OsWorld;

use crate::arith::{ArithVal, signed_int_constant};
use crate::error::VmError;
use crate::traits::EvalHost;

/// What happens to text on its way into a variable.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum StoreAttr {
    Plain,
    Integer,
    Float,
    Case(CaseMap),
}

impl StoreAttr {
    /// The conversion for a scalar that has `flags`.
    #[must_use]
    pub fn of(flags: VarFlags, dialect: DialectId) -> Self {
        if flags.contains(VarFlags::INTEGER) {
            Self::Integer
        } else if flags.contains(VarFlags::FLOAT) {
            Self::Float
        } else if dialect == DialectId::Zsh {
            Self::Plain
        } else {
            CaseMap::of(flags, dialect).map_or(Self::Plain, Self::Case)
        }
    }

    /// The conversion for the elements of an array that has `flags`.
    #[must_use]
    pub fn of_elements(flags: VarFlags, dialect: DialectId) -> Self {
        if dialect == DialectId::Zsh {
            Self::Plain
        } else {
            Self::of(flags, dialect)
        }
    }

    /// The flags of the visible variable `sym`.
    pub(crate) fn flags_of(state: &ShellState, sym: Symbol) -> VarFlags {
        state
            .core
            .scopes
            .get(sym)
            .map_or(VarFlags::empty(), |slot| slot.flags)
    }

    /// Returns `true` if the variable holds a number.
    #[must_use]
    pub const fn is_numeric(self) -> bool {
        matches!(self, Self::Integer | Self::Float)
    }

    /// Converts `text` to the value of a scalar, evaluating an expression with `eval`.
    ///
    /// # Errors
    ///
    /// Returns the error of `eval`.
    pub fn scalar(
        self,
        text: SmallBytes,
        eval: impl FnOnce(&[u8]) -> Result<ArithVal, VmError>,
    ) -> Result<Value, VmError> {
        let number = || {
            let raw = text.as_bytes();
            if raw.iter().all(u8::is_ascii_whitespace) {
                Ok(ArithVal::Int(0))
            } else if let Some(n) = plain_decimal(raw) {
                Ok(ArithVal::Int(n))
            } else {
                eval(raw)
            }
        };
        Ok(match self {
            Self::Plain => Value::Scalar(text),
            Self::Case(map) => Value::Scalar(map.apply(&text)),
            Self::Integer => Value::Integer(number()?.to_int()),
            Self::Float => Value::Float(number()?.to_float()),
        })
    }

    /// Converts `text` to the value of an array element, like [`Self::scalar`].
    ///
    /// # Errors
    ///
    /// Returns the error of `eval`.
    pub fn element(
        self,
        text: SmallBytes,
        eval: impl FnOnce(&[u8]) -> Result<ArithVal, VmError>,
    ) -> Result<SmallBytes, VmError> {
        if self == Self::Plain {
            return Ok(text);
        }
        Ok(match self.scalar(text, eval)? {
            Value::Scalar(text) => text,
            number => number.to_scalar_bytes(b' '),
        })
    }

    /// The text that `+=` leaves in an element: the sum for `-i`, the joined text otherwise.
    /// `new` has been converted already.
    #[must_use]
    pub fn append(self, old: &SmallBytes, new: &SmallBytes) -> SmallBytes {
        if self == Self::Integer {
            let int = |text: &SmallBytes| signed_int_constant(text.as_bytes()).unwrap_or(0);
            return SmallBytes::from(int(old).wrapping_add(int(new)).to_string());
        }
        let mut joined = Vec::with_capacity(old.len() + new.len());
        joined.extend_from_slice(old.as_bytes());
        joined.extend_from_slice(new.as_bytes());
        let joined = SmallBytes::from(joined);
        match self {
            Self::Case(map) => map.apply(&joined),
            _ => joined,
        }
    }
}

impl StoreAttr {
    /// Like [`Self::append`] for an `old` text that the attribute did not convert yet, which a
    /// later `declare -i` leaves alone. Evaluates it with `eval`.
    ///
    /// # Errors
    ///
    /// Returns the error of `eval`.
    pub fn join(
        self,
        old: SmallBytes,
        new: &SmallBytes,
        eval: impl FnOnce(&[u8]) -> Result<ArithVal, VmError>,
    ) -> Result<SmallBytes, VmError> {
        let old = if self == Self::Integer && signed_int_constant(old.as_bytes()).is_none() {
            self.element(old, eval)?
        } else {
            old
        };
        Ok(self.append(&old, new))
    }
}

/// Reads a decimal number without a sign, which needs no evaluation in any dialect. A leading zero
/// may mean octal.
fn plain_decimal(raw: &[u8]) -> Option<i64> {
    let is_plain = raw == b"0" || raw.first().is_some_and(|b| matches!(b, b'1'..=b'9'));
    if !is_plain || !raw.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(raw).ok()?.parse().ok()
}

/// Assigns `text` to the variable `sym` as `name=text` would, for commands that take the name of
/// a variable.
///
/// # Errors
///
/// Returns an error if the variable is read-only or if its value is not a valid expression.
pub fn store_text<W: OsWorld, H: EvalHost<W> + ?Sized>(
    sym: Symbol,
    text: SmallBytes,
    state: &mut ShellState,
    world: &mut W,
    host: &mut H,
) -> Result<(), VmError> {
    let text = match state.core.scopes.try_set_plain_scalar(
        sym,
        text,
        AssignScope::Default,
        &state.core.options,
    )? {
        None => {
            state.sync_zle_line_var(sym);
            return Ok(());
        }
        Some(t) => t,
    };
    let attr = StoreAttr::of(StoreAttr::flags_of(state, sym), state.core.options.dialect);
    let value = attr.scalar(text, |raw| {
        let number = host.eval_arith(state, world, raw)?;
        adopt_text_base(state, sym, raw);
        Ok(number)
    })?;
    state
        .core
        .scopes
        .set_var(sym, value, AssignScope::Default, &state.core.options)?;
    state.sync_zle_line_var(sym);
    Ok(())
}

/// Converts `text` for an element of the array `sym`, for commands that take the name of a
/// variable.
///
/// # Errors
///
/// Returns an error if the array has the integer attribute and `text` is not a valid expression.
pub fn element_text<W: OsWorld, H: EvalHost<W> + ?Sized>(
    sym: Symbol,
    text: SmallBytes,
    state: &mut ShellState,
    world: &mut W,
    host: &mut H,
) -> Result<SmallBytes, VmError> {
    let attr = StoreAttr::of_elements(StoreAttr::flags_of(state, sym), state.core.options.dialect);
    attr.element(text, |raw| host.eval_arith(state, world, raw))
}

pub(crate) fn eval_store_value<W: OsWorld, H: EvalHost<W> + ?Sized>(
    flags: VarFlags,
    for_elements: bool,
    old_append: Option<SmallBytes>,
    text: SmallBytes,
    state: &mut ShellState,
    world: &mut W,
    host: &mut H,
) -> Result<Value, VmError> {
    let dialect = state.core.options.dialect;
    let attr = if for_elements {
        StoreAttr::of_elements(flags, dialect)
    } else {
        StoreAttr::of(flags, dialect)
    };
    let mut eval = |raw: &[u8]| host.eval_arith(state, world, raw);
    let joined = match old_append {
        Some(old) => attr
            .element(text, &mut eval)
            .and_then(|new| attr.join(old, &new, &mut eval))?,
        None => text,
    };
    attr.scalar(joined, eval)
}

pub(crate) fn eval_element_value<W: OsWorld, H: EvalHost<W> + ?Sized>(
    flags: VarFlags,
    old_append: Option<SmallBytes>,
    text: SmallBytes,
    state: &mut ShellState,
    world: &mut W,
    host: &mut H,
) -> Result<SmallBytes, VmError> {
    let attr = StoreAttr::of_elements(flags, state.core.options.dialect);
    let mut eval = |raw: &[u8]| host.eval_arith(state, world, raw);
    match old_append {
        Some(old) => attr.join(old, &text, &mut eval),
        None => attr.element(text, eval),
    }
}
