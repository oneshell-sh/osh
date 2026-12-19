//! Indexed array element access inside Tier-2 OSR loops: eligibility, lowering, and the hand-off
//! of array storage between `ShellState` and native code.
//!
//! Element writes mutate the array in place. A deoptimization replays the current iteration in
//! Tier-1, so the runtime journals writes and rolls back those made since the last iteration
//! boundary (`ArrayCommit`).

use osh_core::{ArrayBase, SmallBytes, Symbol};
use osh_hir::{
    ArithAssignOp, ArithExpr, ArithId, ParamExpand, ParamTarget, WordId, WordPart, literal_text,
};
use osh_jit_forge::OsrArray;
use osh_mir::MirVal;
use osh_state::{ScopeCell, ScopeStack, Value, VarFlags, VarSlot};

use crate::osr::analyze::Analyzer;
use crate::osr::analyze_helpers::{
    has_no_param_mods, is_plain_named_param, unwrap_single_part, word_has_subscript_flags,
};
use crate::osr::expanded_text::element_index;
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::lower_stmt::{LiveState, MirLowerCtx};
use crate::osr::plan::{OsrArrayVar, OsrBytesExpr, OsrIntExpr, OsrStmt};

/// Attributes that make an element write more than a plain store.
const ARRAY_WRITE_REJECT_FLAGS: VarFlags = VarFlags::READONLY
    .union(VarFlags::UNIQUE)
    .union(VarFlags::EXPORT)
    .union(VarFlags::INTEGER)
    .union(VarFlags::LOWERCASE)
    .union(VarFlags::UPPERCASE);

const ARRAY_REJECT_FLAGS: VarFlags = VarFlags::SPECIAL
    .union(VarFlags::FLOAT)
    .union(VarFlags::LEFT_JUSTIFY)
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL);

impl Analyzer<'_> {
    /// Analyzes `var[index]=rhs` for an associative or indexed array.
    pub(super) fn analyze_subscript_assign(
        &mut self,
        var: Symbol,
        index: WordId,
        rhs: WordId,
    ) -> Option<OsrStmt> {
        if word_has_subscript_flags(self.unit, index) {
            return None;
        }
        match self.runtime_value_kind(var)? {
            Value::AssocArray(_) => {
                let key = self.analyze_assign_bytes_word(index)?;
                let val = self.analyze_assign_bytes_word(rhs)?;
                let assoc_slot = self.use_assoc_var(var, true)?;
                self.has_assoc_set = true;
                Some(OsrStmt::AssocSet {
                    assoc_slot,
                    var_sym: var,
                    key,
                    val,
                })
            }
            Value::DenseArray(_) | Value::SparseArray(_) => {
                let val = self.analyze_assign_bytes_word(rhs)?;
                let index = self.analyze_index_word(index)?;
                let arr_slot = self.use_array_var(var, true)?;
                self.has_fallible_arith = true;
                Some(OsrStmt::ArraySet {
                    arr_slot,
                    index,
                    val,
                })
            }
            _ => None,
        }
    }

    /// Analyzes assignment subscript text, which Tier-1 expands and then evaluates as arithmetic.
    fn analyze_index_word(&mut self, wid: WordId) -> Option<OsrIntExpr> {
        let parts = &self.unit.word(wid)?.0.parts;
        if let Some(lit) = literal_text(parts) {
            let text = lit.as_bytes();
            if let Some(n) = parse_canonical_decimal(text) {
                return Some(OsrIntExpr::Const(n));
            }
            let is_name = text.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
                && !text.first()?.is_ascii_digit();
            if is_name {
                let sym = self.state.interner.lookup(text)?;
                return self
                    .use_int_var(sym, true, false, false)
                    .map(OsrIntExpr::Var);
            }
        } else {
            match unwrap_single_part(parts) {
                Some(WordPart::Arith(aid)) => {
                    self.check_arith(*aid)?;
                    return Some(OsrIntExpr::Arith(*aid));
                }
                Some(WordPart::Param(p)) if is_plain_named_param(p) => {
                    let ParamTarget::Named(sym) = p.target else {
                        return None;
                    };
                    return self.read_int_text(sym).map(OsrIntExpr::Var);
                }
                _ => {}
            }
        }
        let arith = self.unit.subscript_arith_for(wid)?;
        self.check_expanded_text(arith)?;
        self.check_arith(arith)?;
        Some(OsrIntExpr::Arith(arith))
    }

    /// Checks `${a[i]}` read as an integer inside arithmetic.
    pub(super) fn check_element_expansion(&mut self, p: &ParamExpand) -> Option<()> {
        let ParamTarget::Named(var) = p.target else {
            return None;
        };
        if !has_no_param_mods(p) {
            return None;
        }
        self.check_element(var, element_index(p)?, true, false)
    }

    fn check_element(
        &mut self,
        var: Symbol,
        index: ArithId,
        reads: bool,
        writes: bool,
    ) -> Option<()> {
        if !matches!(
            self.runtime_value_kind(var)?,
            Value::DenseArray(_) | Value::SparseArray(_)
        ) {
            return None;
        }
        self.check_arith(index)?;
        self.use_array_var(var, writes)?;
        self.has_array_index_get |= reads;
        self.has_fallible_arith = true;
        Some(())
    }

    /// Checks element reads and writes inside arithmetic (`a[i]`, `a[i]=x`, `a[i]+=x`, `a[i]++`).
    pub(super) fn check_arith_element(&mut self, id: ArithId) -> Option<()> {
        let (var, index, reads, writes) = match self.unit.native_arith(id)?.0 {
            ArithExpr::Subscript { var, index } => (var, index, true, false),
            ArithExpr::Assign {
                op,
                target,
                index: Some(index),
                value,
            } => {
                if !is_supported_assign_op(op) {
                    return None;
                }
                self.check_arith(value)?;
                (target, index, !matches!(op, ArithAssignOp::Assign), true)
            }
            ArithExpr::PreInc {
                var,
                index: Some(index),
            }
            | ArithExpr::PreDec {
                var,
                index: Some(index),
            }
            | ArithExpr::PostInc {
                var,
                index: Some(index),
            }
            | ArithExpr::PostDec {
                var,
                index: Some(index),
            } => (var, index, true, true),
            _ => return None,
        };
        self.check_element(var, index, reads, writes)
    }
}

const fn is_supported_assign_op(op: ArithAssignOp) -> bool {
    matches!(
        op,
        ArithAssignOp::Assign
            | ArithAssignOp::AddAssign
            | ArithAssignOp::SubAssign
            | ArithAssignOp::MulAssign
            | ArithAssignOp::DivAssign
            | ArithAssignOp::RemAssign
    )
}

impl MirLowerCtx<'_> {
    /// Lowers `arr[index]=val`, expanding `val` before `index` as Tier-1 does.
    pub(super) fn lower_array_set(
        &mut self,
        arr_slot: u16,
        index: &OsrIntExpr,
        val: &OsrBytesExpr,
        live: LiveState,
    ) -> Option<LiveState> {
        let (v, live) = self.lower_bytes_expr(val, live)?;
        let (i, mut live) = self.lower_int_expr(index, live)?;
        let one_based = self.arrays_one_based();
        self.b.array_set(arr_slot, i, v, one_based, self.span);
        live.status = self.b.const_int(0, self.span);
        Some(live)
    }

    /// Lowers the element forms accepted by [`Analyzer::check_arith_element`].
    pub(super) fn lower_arith_element(
        &mut self,
        id: ArithId,
        cur_ints: &mut [MirVal],
        cur_bytes: &[MirVal],
        cur_dirty: &mut [MirVal],
    ) -> Option<MirVal> {
        let one_based = self.arrays_one_based();
        let expr = &self.unit.native_arith(id)?.0;
        let (var, index) = match *expr {
            ArithExpr::Subscript { var, index }
            | ArithExpr::Assign {
                target: var,
                index: Some(index),
                ..
            }
            | ArithExpr::PreInc {
                var,
                index: Some(index),
            }
            | ArithExpr::PreDec {
                var,
                index: Some(index),
            }
            | ArithExpr::PostInc {
                var,
                index: Some(index),
            }
            | ArithExpr::PostDec {
                var,
                index: Some(index),
            } => (var, index),
            _ => return None,
        };
        let arr = self.array_vars.iter().find(|a| a.sym == var)?.arr_slot;
        // A plain assignment in Bash evaluates its value before the subscript.
        let early_value = match *expr {
            ArithExpr::Assign { op, value, .. } if self.unit.reads_value_before_subscript(op) => {
                Some(self.lower_arith_val(value, cur_ints, cur_bytes, cur_dirty)?)
            }
            _ => None,
        };
        let i = self.lower_arith_val(index, cur_ints, cur_bytes, cur_dirty)?;

        let (next, result) = match *expr {
            ArithExpr::Subscript { .. } => {
                return Some(self.b.array_get_int(arr, i, one_based, true, self.span));
            }
            ArithExpr::Assign { op, value, .. } => {
                let is_plain = matches!(op, ArithAssignOp::Assign);
                let before = (!is_plain && self.unit.reads_assign_target_first())
                    .then(|| self.b.array_get_int(arr, i, one_based, true, self.span));
                let rhs = match early_value {
                    Some(rhs) => rhs,
                    None => self.lower_arith_val(value, cur_ints, cur_bytes, cur_dirty)?,
                };
                let next = if is_plain {
                    rhs
                } else {
                    let old = before.unwrap_or_else(|| {
                        self.b.array_get_int(arr, i, one_based, true, self.span)
                    });
                    self.apply_assign_op(op, old, rhs)?
                };
                (next, next)
            }
            _ => {
                let old = self.b.array_get_int(arr, i, one_based, true, self.span);
                let one = self.b.const_int(1, self.span);
                let is_inc = matches!(expr, ArithExpr::PreInc { .. } | ArithExpr::PostInc { .. });
                let next = if is_inc {
                    self.b.iadd(old, one, self.span)
                } else {
                    self.b.isub(old, one, self.span)
                };
                let is_pre = matches!(expr, ArithExpr::PreInc { .. } | ArithExpr::PreDec { .. });
                (next, if is_pre { next } else { old })
            }
        };
        let text = self.b.int_to_bytes(next, self.span);
        self.b.array_set(arr, i, text, one_based, self.span);
        Some(result)
    }

    /// Lowers `${a[i]}` read as an integer, deoptimizing unless the element is one.
    pub(super) fn lower_element_expansion(
        &mut self,
        p: &ParamExpand,
        empty_is_zero: bool,
        cur_ints: &mut [MirVal],
        cur_bytes: &[MirVal],
        cur_dirty: &mut [MirVal],
    ) -> Option<MirVal> {
        let ParamTarget::Named(var) = p.target else {
            return None;
        };
        let arr = self.array_vars.iter().find(|a| a.sym == var)?.arr_slot;
        let i = self.lower_arith_val(element_index(p)?, cur_ints, cur_bytes, cur_dirty)?;
        let one_based = self.arrays_one_based();
        Some(
            self.b
                .array_get_int(arr, i, one_based, empty_is_zero, self.span),
        )
    }

    /// Computes the value stored by `lhs op= rhs`.
    pub(super) fn apply_assign_op(
        &mut self,
        op: ArithAssignOp,
        lhs: MirVal,
        rhs: MirVal,
    ) -> Option<MirVal> {
        Some(match op {
            ArithAssignOp::Assign => rhs,
            ArithAssignOp::AddAssign => self.b.iadd(lhs, rhs, self.span),
            ArithAssignOp::SubAssign => self.b.isub(lhs, rhs, self.span),
            ArithAssignOp::MulAssign => self.b.imul(lhs, rhs, self.span),
            ArithAssignOp::DivAssign => self.b.idiv(lhs, rhs, self.span),
            ArithAssignOp::RemAssign => {
                let q = self.b.idiv(lhs, rhs, self.span);
                let prod = self.b.imul(q, rhs, self.span);
                self.b.isub(lhs, prod, self.span)
            }
            _ => return None,
        })
    }

    fn arrays_one_based(&self) -> bool {
        matches!(self.array_base, ArrayBase::OneBased)
    }
}

/// Checks on OSR entry that native code can read, and write when `written`, the array in `slot`.
pub(super) fn array_slot_allows_osr(slot: &VarSlot, written: bool, check_ascii: bool) -> bool {
    if slot.flags.intersects(ARRAY_REJECT_FLAGS)
        || (written
            && (slot.tied_peer.is_some() || slot.flags.intersects(ARRAY_WRITE_REJECT_FLAGS)))
    {
        return false;
    }
    let is_ascii = |e: &SmallBytes| !check_ascii || e.as_bytes().is_ascii();
    match &slot.value {
        Some(Value::DenseArray(elems)) => elems.iter().all(is_ascii),
        Some(Value::SparseArray(map)) => map.values().all(is_ascii),
        _ => false,
    }
}

/// Moves every written or sparse array out of its scope slot. Dense arrays that are only read
/// stay in place and are borrowed.
pub(super) fn take_owned_arrays(
    vars: &[OsrArrayVar],
    locs: &[(usize, usize)],
    scopes: &mut ScopeStack,
) -> Vec<Option<OsrArray>> {
    let is_borrowed = |scopes: &ScopeStack, var: &OsrArrayVar, (frame, slot): (usize, usize)| {
        !var.written
            && matches!(
                &scopes.frames[frame].slots[slot],
                ScopeCell::Slot(s) if matches!(s.value, Some(Value::DenseArray(_)))
            )
    };
    if vars
        .iter()
        .zip(locs)
        .all(|(var, &loc)| is_borrowed(scopes, var, loc))
    {
        return Vec::new();
    }
    vars.iter()
        .zip(locs)
        .map(|(var, &(frame, slot))| {
            if is_borrowed(scopes, var, (frame, slot)) {
                return None;
            }
            let ScopeCell::Slot(cell) = &mut scopes.frames[frame].slots[slot] else {
                unreachable!("validated array slot must be ScopeCell::Slot");
            };
            match cell.value.take() {
                Some(Value::DenseArray(elems)) => Some(OsrArray::Dense(elems)),
                Some(Value::SparseArray(map)) => Some(OsrArray::Sparse(map)),
                _ => unreachable!("validated array slot must hold an indexed array"),
            }
        })
        .collect()
}

/// Returns arrays taken by [`take_owned_arrays`] to their scope slots.
pub(super) fn restore_owned_arrays(
    arrays: Vec<Option<OsrArray>>,
    locs: &[(usize, usize)],
    scopes: &mut ScopeStack,
) {
    for (array, &(frame, slot)) in arrays.into_iter().zip(locs) {
        let Some(array) = array else { continue };
        let ScopeCell::Slot(cell) = &mut scopes.frames[frame].slots[slot] else {
            unreachable!("validated array slot must be ScopeCell::Slot");
        };
        cell.value = Some(match array {
            OsrArray::Dense(elems) => Value::DenseArray(elems),
            OsrArray::Sparse(map) => Value::SparseArray(map),
        });
    }
}
