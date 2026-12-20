//! Moves integers between shell variables and native code, for loops and for functions.

use osh_core::Symbol;
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, VarFlags};

use crate::arith::ArithVal;
use crate::arith::store::NumberStore;
use crate::error::VmError;

/// Attributes that change the text of a value when it is read.
pub(super) const JUSTIFY_FLAGS: VarFlags = VarFlags::LEFT_JUSTIFY
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL);

/// What native code does with an integer variable.
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub(super) struct IntUse {
    pub(super) read: bool,
    pub(super) written: bool,
    /// By an arithmetic expression.
    pub(super) written_as_arith: bool,
    /// By `x=text`.
    pub(super) written_as_scalar: bool,
    pub(super) read_before_write: bool,
    /// Read as text (`r=$i`, `"x$i"`); the variable must not carry a display format.
    pub(super) str_read: bool,
    /// The text read may see the value at entry, which must be canonical decimal text.
    pub(super) str_entry: bool,
    /// Written by an expression with a number like `0xff`, whose base a new Zsh integer takes.
    pub(super) literal_base: bool,
}

impl IntUse {
    /// Adds what another part of the code does.
    pub(super) const fn note(&mut self, is_read: bool, write_arith: bool, write_scalar: bool) {
        self.read |= is_read;
        self.read_before_write |= is_read && !self.written;
        self.written |= write_arith || write_scalar;
        self.written_as_arith |= write_arith;
        self.written_as_scalar |= write_scalar;
    }
}

/// Stores the integer that native code left for `sym`.
pub(super) fn store_int(
    state: &mut ShellState,
    sym: Symbol,
    val: i64,
    uses: IntUse,
) -> Result<(), VmError> {
    let val = ArithVal::Int(val);
    if uses.written_as_scalar && !uses.written_as_arith {
        let text = Value::Scalar(val.to_small_bytes());
        state
            .scopes
            .set_var(sym, text, AssignScope::Default, &state.policy)?;
        return Ok(());
    }
    NumberStore::plan(state, sym, val, None)?.commit(state, sym, val)?;
    Ok(())
}
