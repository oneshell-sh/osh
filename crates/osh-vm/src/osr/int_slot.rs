//! Moves integers between shell variables and native code, for loops and for functions.

use osh_core::Symbol;
use osh_hir::AssignScope;
use osh_jit::osr::plan::IntUse;
use osh_state::{ShellState, Value};

use crate::arith::ArithVal;
use crate::arith::store::NumberStore;
use crate::error::VmError;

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
            .core
            .scopes
            .set_var(sym, text, AssignScope::Default, &state.core.options)?;
        return Ok(());
    }
    NumberStore::plan(state, sym, val, None)?.commit(state, sym, val)?;
    Ok(())
}
