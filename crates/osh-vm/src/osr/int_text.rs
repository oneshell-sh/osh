//! Tracks when the exact shell text of an integer-tracked variable is observable.
//!
//! Native code keeps `x` as an `i64`, but `r=$x` copies its text: `007`, `0x10`, ` 5 `, or an
//! empty value must not become `7`, `16`, `5`, or `0`. Every native write leaves canonical decimal
//! text, so only values that enter from `ShellState` (or a positional argument) need a guard.

use osh_core::Symbol;
use osh_hir::{ArithAssignOp, ArithExpr, ArithId, HirUnit};
use osh_state::{Value, VarFlags, VarSlot};

use crate::osr::analyze::Analyzer;
use crate::osr::func_analyze::FuncAnalyzer;
use crate::osr::func_plan::FuncIntOrigin;

/// Variable attributes whose `$var` text is not the plain decimal form of its integer value.
/// Bits 16..=21 hold a non-decimal `typeset -i N` output radix.
const INT_TEXT_REJECT_FLAGS: VarFlags = VarFlags::FLOAT
    .union(VarFlags::SPECIAL)
    .union(VarFlags::LEFT_JUSTIFY)
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL)
    .union(VarFlags::LOWERCASE)
    .union(VarFlags::UPPERCASE)
    .union(VarFlags::from_bits_retain(0x3f << 16));

/// Parses `b` only when it is exactly the shell's decimal rendering of an `i64` (`0`, `-5`, `42`).
pub(super) fn parse_canonical_decimal(b: &[u8]) -> Option<i64> {
    let n = std::str::from_utf8(b).ok()?.parse::<i64>().ok()?;
    (n.to_string().as_bytes() == b).then_some(n)
}

/// Returns `true` when `$var` is the plain decimal text of the tracked integer. `at_entry` also
/// requires the value currently stored in `slot` to satisfy this, not just later native writes.
pub(super) fn int_text_is_exact(slot: Option<&VarSlot>, at_entry: bool) -> bool {
    let Some(slot) = slot else {
        return !at_entry;
    };
    if slot.flags.intersects(INT_TEXT_REJECT_FLAGS) {
        return false;
    }
    !at_entry
        || match &slot.value {
            Some(Value::Integer(_)) => true,
            Some(Value::Scalar(s)) => parse_canonical_decimal(s.as_bytes()).is_some(),
            _ => false,
        }
}

/// Returns the variable a whole `(( x = e ))` statement always assigns.
fn arith_stmt_target(unit: &HirUnit, id: ArithId) -> Option<Symbol> {
    match unit.native_arith(id)?.0 {
        ArithExpr::Assign {
            op: ArithAssignOp::Assign,
            target,
            index: None,
            ..
        } => Some(target),
        _ => None,
    }
}

impl Analyzer<'_> {
    pub(super) fn is_int_sym(&self, sym: Symbol) -> bool {
        self.forced_int.contains(&sym) || self.int_index.contains_key(&sym)
    }

    /// Reads integer-tracked `$sym` as text.
    pub(super) fn read_int_text(&mut self, sym: Symbol) -> Option<usize> {
        let idx = self.use_int_var(sym, true, false, false)?;
        let at_entry = !self.int_assigned.contains(&idx);
        self.require_int_text(idx, at_entry)?;
        Some(idx)
    }

    /// Records a text read of `idx`, rejecting loops whose OSR entry guard would fail right away.
    pub(super) fn require_int_text(&mut self, idx: usize, at_entry: bool) -> Option<()> {
        let var = &mut self.int_vars[idx];
        var.str_read = true;
        var.str_entry |= at_entry;
        let slot = self
            .state
            .scopes
            .try_get(var.sym, self.state.policy.scope_mode)
            .ok()?;
        int_text_is_exact(slot, at_entry).then_some(())
    }

    pub(super) fn mark_arith_stmt_assigned(&mut self, id: ArithId) {
        if let Some(idx) = arith_stmt_target(self.unit, id).and_then(|s| self.int_index.get(&s)) {
            self.int_assigned.insert(*idx);
        }
    }
}

impl FuncAnalyzer<'_> {
    pub(super) fn is_int_sym(&self, sym: Symbol) -> bool {
        self.forced_int.contains(&sym) || self.int_index.contains_key(&sym)
    }

    pub(super) fn is_bytes_sym(&self, sym: Symbol) -> bool {
        self.forced_bytes.contains(&sym) || self.bytes_index.contains_key(&sym)
    }

    /// Reads integer-tracked `$sym` as text.
    pub(super) fn read_int_text(&mut self, sym: Symbol) -> Option<usize> {
        let idx = self.use_int_var(sym, true, false, false)?;
        self.note_text_read(idx);
        Some(idx)
    }

    pub(super) fn note_text_read(&mut self, idx: usize) {
        let at_entry = !self.int_assigned.contains(&idx);
        let var = &mut self.int_vars[idx];
        var.str_read = true;
        var.str_entry |= at_entry;
    }

    /// Records `dst=$src` between integer slots. A local `dst` only passes the requirement on to
    /// `src` if the text of `dst` is read later, so `local a=$1; (( r += a ))` still accepts `007`.
    pub(super) fn note_int_copy(&mut self, dst: usize, src: usize) {
        if matches!(self.int_vars[dst].origin, FuncIntOrigin::Local(_)) {
            let src_at_entry = !self.int_assigned.contains(&src);
            self.int_copies.push((dst, src, src_at_entry));
        } else {
            self.note_text_read(src);
        }
        self.int_assigned.insert(dst);
    }

    pub(super) fn mark_arith_stmt_assigned(&mut self, id: ArithId) {
        if let Some(idx) = arith_stmt_target(self.unit, id).and_then(|s| self.int_index.get(&s)) {
            self.int_assigned.insert(*idx);
        }
    }

    /// Propagates text reads through local copies. Fails when the empty text of a local declared
    /// without a value (`local x`) could be read.
    pub(super) fn resolve_text_reads(&mut self) -> Option<()> {
        let mut changed = true;
        while changed {
            changed = false;
            for &(dst, src, src_at_entry) in &self.int_copies {
                if !self.int_vars[dst].str_read {
                    continue;
                }
                let var = &mut self.int_vars[src];
                changed |= !var.str_read || (src_at_entry && !var.str_entry);
                var.str_read = true;
                var.str_entry |= src_at_entry;
            }
        }
        let reads_empty_local = self
            .int_vars
            .iter()
            .any(|v| v.str_entry && matches!(v.origin, FuncIntOrigin::Local(_)));
        (!reads_empty_local).then_some(())
    }
}
