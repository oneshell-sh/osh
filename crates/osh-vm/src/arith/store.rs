//! What arithmetic leaves in a variable. The interpreter and native code both store through here.
//!
//! Bash keeps the attributes a variable has. Zsh makes a number out of a variable that did not
//! exist or held an array, and remembers the base its first value was written in.

use osh_core::{DialectId, SmallBytes, Symbol, int_constant_len};
use osh_hir::{ArithNumberFormat, ArithOutput, AssignScope};
use osh_state::{OptId, ShellState, Value, VarFlags, VarSlot};

use crate::arith::ArithVal;
use crate::error::VmError;

/// How a number is going to be stored in a variable.
pub(crate) struct NumberStore {
    pub(crate) value: Value,
    target: Target,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Target {
    /// The variable keeps its attributes.
    Kept,
    /// An integer without a base, which takes this one.
    Baseless(u8),
    /// A new number with the base in these flags.
    New(VarFlags),
}

/// Returns `true` if a number stored in the variable at `slot` replaces it by a new one, with the
/// attribute of its type.
pub(crate) fn creates_number(state: &ShellState, slot: Option<&VarSlot>) -> bool {
    state.core.options.dialect == DialectId::Zsh
        && !state.core.options.get(osh_core::OptId::PosixIdentifiers)
        && slot.is_none_or(|slot| {
            let is_array = match &slot.value {
                Some(value) => value.is_array(),
                None => slot.flags.intersects(VarFlags::ARRAY | VarFlags::ASSOC),
            };
            is_array
                && slot.tied_peer.is_none()
                && !slot
                    .flags
                    .intersects(VarFlags::SPECIAL | VarFlags::READONLY)
        })
}

impl NumberStore {
    /// Decides how to store `val` in the variable `sym`.
    pub(crate) fn plan(
        state: &ShellState,
        sym: Symbol,
        val: ArithVal,
        format: Option<&ArithNumberFormat>,
    ) -> Result<Self, VmError> {
        let slot = state.core.scopes.try_get(sym)?;
        let literal_base = format.and_then(|f| f.literal_base);
        let output = format.and_then(|f| f.output);
        if creates_number(state, slot) {
            let shown = match output {
                Some(ArithOutput {
                    base: Some(base),
                    no_radix,
                    ..
                }) => {
                    let prefix = if no_radix {
                        VarFlags::FIXED
                    } else {
                        VarFlags::empty()
                    };
                    VarFlags::of_int_base(base) | prefix
                }
                _ => literal_base.map_or(VarFlags::empty(), VarFlags::of_int_base),
            };
            let value = val.to_value();
            let base = match value {
                Value::Integer(_) => shown,
                _ => VarFlags::empty(),
            };
            return Ok(Self {
                value,
                target: Target::New(base),
            });
        }

        let is_zsh = state.core.options.dialect == DialectId::Zsh;
        let flags = slot.map_or(VarFlags::empty(), |s| s.flags);
        let mut target = Target::Kept;
        let value = if flags.contains(VarFlags::FLOAT) {
            Value::Float(val.to_float())
        } else if flags.contains(VarFlags::INTEGER) {
            if let Some(base) = literal_base
                && is_zsh
                && flags.int_base().is_none()
            {
                target = Target::Baseless(base);
            }
            Value::Integer(val.to_int())
        } else {
            let is_text = match slot.and_then(|s| s.value.as_ref()) {
                Some(Value::Scalar(_)) => true,
                // A tied array, such as `path`.
                Some(value) if is_zsh && value.is_array() => {
                    let value = Value::DenseArray(vec![number_text(state, val, output)]);
                    return Ok(Self { value, target });
                }
                _ => {
                    output.is_some()
                        || (flags.is_empty()
                            && state.core.options.get(osh_core::OptId::PosixIdentifiers))
                }
            };
            if is_text {
                Value::Scalar(number_text(state, val, output))
            } else {
                val.to_value()
            }
        };
        Ok(Self { value, target })
    }

    /// Stores the number and returns the value that the assignment has.
    pub(crate) fn commit(
        self,
        state: &mut ShellState,
        sym: Symbol,
        val: ArithVal,
    ) -> Result<ArithVal, VmError> {
        let Self { value, target } = self;
        let stored = match value {
            Value::Integer(n) => ArithVal::Int(n),
            Value::Float(f) => ArithVal::Float(f),
            _ => val,
        };
        let policy = &state.core.options;
        if let Target::New(format) = target {
            state
                .core
                .scopes
                .create_number(sym, value, format, policy.allexport())?;
            return Ok(stored);
        }
        if let Target::Baseless(base) = target {
            state.core.scopes.adopt_int_base(sym, base);
        }
        state
            .core
            .scopes
            .set_var(sym, value, AssignScope::Default, policy)?;
        Ok(stored)
    }
}

/// The text of a number that goes into a scalar or an array element.
pub(crate) fn number_text(
    state: &ShellState,
    val: ArithVal,
    output: Option<ArithOutput>,
) -> SmallBytes {
    match output {
        // A base applies to integers only.
        Some(output) if output.base.is_some() => {
            format_number(state, ArithVal::Int(val.to_int()), output).to_small_bytes()
        }
        Some(output) => format_number(state, val, output).to_small_bytes(),
        None => val.to_small_bytes(),
    }
}

/// Attaches the output format of an expression to its value.
pub(crate) fn format_number(state: &ShellState, val: ArithVal, output: ArithOutput) -> ArithVal {
    if val.is_float() {
        ArithVal::FormattedFloat {
            value: val.to_float(),
            sep_group: output.sep_group,
        }
    } else {
        ArithVal::FormattedInt {
            value: val.to_int(),
            base: output.base.unwrap_or(10),
            no_radix: output.no_radix,
            sep_group: output.sep_group,
            c_bases: state.core.options.get(OptId::CBases),
            octal_zeroes: state.core.options.get(OptId::OctalZeroes),
        }
    }
}

/// Gives the Zsh integer `sym` the base of the last number in `text`, which was assigned to it.
pub fn adopt_text_base(state: &mut ShellState, sym: Symbol, text: &[u8]) {
    if state.core.options.dialect == DialectId::Zsh
        && let Some(base) = literal_base(text)
    {
        state.core.scopes.adopt_int_base(sym, base);
    }
}

/// Returns the base of the last number in `text` that is written with one, as in `1 + 0xff`.
fn literal_base(text: &[u8]) -> Option<u8> {
    let mut last = None;
    let mut depth = 0usize;
    let mut pos = 0;
    while let Some(&b) = text.get(pos) {
        let len = int_constant_len(&text[pos..]);
        if len == 0 {
            match b {
                // Subscripts are expressions of their own.
                b'[' => depth += 1,
                b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            let is_name = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
            let name = text[pos..].iter().take_while(|b| is_name(b)).count();
            pos += name.max(1);
            continue;
        }
        let number = &text[pos..pos + len];
        let base = match number {
            [b'0', b'x' | b'X', ..] => Some(16),
            [b'0', b'b' | b'B', ..] => Some(2),
            _ => number
                .iter()
                .position(|&b| b == b'#')
                .and_then(|at| std::str::from_utf8(&number[..at]).ok()?.parse().ok()),
        };
        if depth == 0 {
            last = base.or(last);
        }
        pos += len;
    }
    last
}

#[cfg(test)]
mod tests {
    use super::literal_base;

    #[test]
    fn the_last_number_with_a_base_counts() {
        for (text, base) in [
            (&b"255"[..], None),
            (b"0xff", Some(16)),
            (b"-0b11 + 4", Some(2)),
            (b"8#17 + 16#1", Some(16)),
            (b"a0x1 + x16", None),
            (b"a[0x1]", None),
            (b"", None),
        ] {
            assert_eq!(literal_base(text), base, "{}", text.escape_ascii());
        }
    }
}
