//! Moves integers between shell variables and native code, for loops and for functions.

use osh_core::Symbol;
use osh_hir::{ArithId, AssignScope};
use osh_state::{ShellState, Value, VarFlags};

use crate::arith::store::{NumberStore, creates_number};
use crate::arith::{ArithVal, stored_int};
use crate::error::VmError;
use crate::osr::analyze::Analyzer;
use crate::osr::func_analyze::FuncAnalyzer;
use crate::osr::int_text::int_text_is_exact;

/// Attributes that change the text of a value when it is read.
pub(super) const JUSTIFY_FLAGS: VarFlags = VarFlags::LEFT_JUSTIFY
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL);

/// What native code does with an integer variable.
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug)]
pub(super) struct IntUse {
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
        self.read_before_write |= is_read && !self.written;
        self.written |= write_arith || write_scalar;
        self.written_as_arith |= write_arith;
        self.written_as_scalar |= write_scalar;
    }
}

/// Reads the integer `sym` holds, or `None` if native code must not run with it.
pub(super) fn load_int(state: &ShellState, sym: Symbol, uses: IntUse) -> Option<i64> {
    let slot = state.scopes.try_get(sym, state.policy.scope_mode).ok()?;
    if uses.str_read && !int_text_is_exact(slot, uses.str_entry) {
        return None;
    }
    // The first write decides whether the variable becomes a number or a scalar.
    let takes_new_base = uses.literal_base && uses.written_as_arith;
    let is_ambiguous = uses.written_as_arith && uses.written_as_scalar;
    if (takes_new_base || is_ambiguous) && creates_number(state, slot) {
        return None;
    }
    let Some(slot) = slot else {
        return (!state.policy.nounset || !uses.read_before_write).then_some(0);
    };
    let flags = slot.flags;
    if flags.intersects(JUSTIFY_FLAGS | VarFlags::SPECIAL | VarFlags::FLOAT) {
        return None;
    }
    let fixed = VarFlags::READONLY | VarFlags::LOWERCASE | VarFlags::UPPERCASE;
    if uses.written && (slot.tied_peer.is_some() || flags.intersects(fixed)) {
        return None;
    }
    if takes_new_base && flags.contains(VarFlags::INTEGER) && flags.int_base().is_none() {
        return None;
    }
    match &slot.value {
        None => Some(0),
        Some(Value::Integer(n)) => Some(*n),
        Some(Value::Scalar(text)) => {
            let text = text.as_bytes();
            if text.iter().all(u8::is_ascii_whitespace) {
                Some(0)
            } else {
                stored_int(state, text)
            }
        }
        Some(_) => None,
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

/// Records that the arithmetic node `id` writes the variable `sym`.
macro_rules! impl_use_arith_target {
    ($($analyzer:ident),*) => {$(
        impl $analyzer<'_> {
            pub(super) fn use_arith_target(
                &mut self,
                id: ArithId,
                sym: Symbol,
                is_read: bool,
            ) -> Option<()> {
                let format = self.unit.arith_format(id);
                if format.is_some_and(|f| f.output.is_some()) {
                    return None;
                }
                let idx = self.use_int_var(sym, is_read, true, false)?;
                self.int_vars[idx].uses.literal_base |= format.is_some();
                Some(())
            }
        }
    )*};
}

impl_use_arith_target!(Analyzer, FuncAnalyzer);
