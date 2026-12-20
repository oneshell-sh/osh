//! Lowers a whole shell function.

use osh_core::{ArrayBase, DialectId, SmallBytes, Symbol};
use osh_hir::HirUnit;
use osh_mir::{DeoptPoint, MirBuilder, MirFunction};
use smallvec::SmallVec;

use crate::osr::layout::{ControlSlots, SlotLayout, VarTable};
use crate::osr::lower_ctx::{LiveState, LowerCtx, PatternTable};
use crate::osr::plan::{BytesOrigin, FuncPlan, IntOrigin, MAX_SCRATCH, NativeStmt};

/// `DeoptPointId` of [`NativeStmt::DeoptFallback`].
pub(super) const DEOPT_FALLBACK_ID: u32 = 1;

/// Lowers a [`FuncPlan`] into verified SSA MIR plus its slot layout.
pub(super) fn build_func_mir(
    unit: &HirUnit,
    plan: &FuncPlan,
    func_name: Symbol,
    dialect: DialectId,
    array_base: ArrayBase,
) -> Option<(MirFunction, SlotLayout)> {
    let span = plan.span;
    let footprint = &plan.footprint;
    let mut b = MirBuilder::new(Some(func_name), dialect);
    let vars = VarTable::allocate(&mut b, footprint);
    let control = ControlSlots::allocate(&mut b);

    let entry = b.create_block();
    let return_bb = b.create_block();

    let [deopt_entry, deopt_fallback, deopt_loop] = [0, 1, 2].map(|tier1_pc| {
        b.add_deopt_point(DeoptPoint {
            tier1_pc,
            live_mappings: SmallVec::new(),
        })
    });
    debug_assert_eq!(deopt_fallback.0, DEOPT_FALLBACK_ID);

    b.switch_to_block(entry);
    let expected_epoch = b.load_local_int(control.epoch, span);
    b.guard_epoch(expected_epoch, deopt_entry, span);

    let zero_const = b.const_int(0, span);
    let one_const = b.const_int(1, span);
    let init_status = if matches!(plan.body, NativeStmt::Empty) {
        zero_const
    } else {
        b.load_local_int(control.status, span)
    };

    let mut patterns = PatternTable::default();
    let ints = vars
        .ints
        .iter()
        .map(|var| match var.origin {
            IntOrigin::Local(_) => zero_const,
            _ => b.load_local_int(var.slot, span),
        })
        .collect();
    let bytes = vars
        .bytes
        .iter()
        .map(|var| match var.origin {
            BytesOrigin::Local(_) => {
                let empty = patterns.literal(&mut b, &SmallBytes::empty());
                b.const_bytes(empty, span)
            }
            _ => b.load_local_bytes(var.slot, span),
        })
        .collect();

    let mut ctx = LowerCtx {
        b: &mut b,
        unit,
        vars: &vars,
        exists: &plan.exists,
        array_vars: &footprint.array_vars,
        array_slots: None,
        assoc_slots: None,
        array_base,
        has_fallible: footprint.has_fallible_arith,
        copies_scratch: plan.has_loops || plan.body.scratch_uses() > MAX_SCRATCH,
        args_split: footprint.unquoted_args == Some(true),
        has_iter: false,
        has_rem: false,
        end_bb: return_bb,
        loop_stack: Vec::new(),
        expected_epoch,
        deopt_fallback,
        deopt_loop,
        span,
        patterns,
    };

    let return_state = ctx.add_state_params(return_bb, false);
    let entry_state = LiveState {
        ints,
        bytes,
        dirty: vec![zero_const; vars.dirty_slots.len()],
        status: init_status,
        iter: None,
        rem: None,
    };
    if let Some(after_body) = ctx.lower_stmt(&plan.body, entry_state) {
        ctx.b.jump(return_bb, after_body.to_args(false));
    }

    ctx.b.switch_to_block(return_bb);
    ctx.store_outputs(&return_state, None, control.status);
    ctx.b.store_local_int(control.body_ran, one_const, span);
    let ok_status = ctx.b.int_to_status(one_const, span);
    ctx.b.ret(ok_status);

    let patterns = ctx.patterns;
    let mir = b.build_verified().ok()?;
    Some((mir, SlotLayout::new(footprint, vars, control, patterns)))
}
