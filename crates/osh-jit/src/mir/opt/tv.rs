//! Bounded reference interpreter for Layer 2 Shell MIR translation validation.

use smallvec::SmallVec;

use crate::mir::ir::{MirFunction, MirInst, MirTerm};
use crate::mir::types::{CmpOp, DeoptPointId, MirBlockId, MirVal};

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum TvVal {
    Int(i64),
    Bool(bool),
    Status(i32),
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct TvEnv {
    pub(crate) slots: Vec<i64>,
    pub(crate) scope_epoch: i64,
    pub(crate) pending_signals: u64,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum TvDeoptKind {
    DivByZero,
    IntOverflow,
    ScopeEpochChanged,
    SignalPending,
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum TvOutcome {
    Returned {
        status: i32,
        slots: Vec<i64>,
    },
    Deopt {
        kind: TvDeoptKind,
        tier1_pc: Option<u32>,
        slots: Vec<i64>,
    },
    StepLimitExceeded,
}

pub(crate) fn interp_mir(
    func: &MirFunction,
    env: &TvEnv,
    max_steps: usize,
) -> Result<TvOutcome, String> {
    if func.blocks.is_empty() {
        return Err("cannot interpret empty MirFunction".to_owned());
    }
    if env.slots.len() != func.local_slots.len() {
        return Err(format!(
            "slot count mismatch: env has {}, func has {}",
            env.slots.len(),
            func.local_slots.len()
        ));
    }

    let mut vals: Vec<Option<TvVal>> = vec![None; func.val_types.len()];
    let mut slots = env.slots.clone();
    let mut cur_bb = MirBlockId(0);
    let mut steps = 0usize;

    loop {
        let block = func
            .blocks
            .get(cur_bb.index())
            .ok_or_else(|| format!("out-of-bounds block {cur_bb}"))?;

        for (inst, _) in &block.insts {
            if steps >= max_steps {
                return Ok(TvOutcome::StepLimitExceeded);
            }
            steps += 1;

            match *inst {
                MirInst::ConstInt { dst, val } => set_val(&mut vals, dst, TvVal::Int(val))?,
                MirInst::IAdd { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a.wrapping_add(b)))?;
                }
                MirInst::ISub { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a.wrapping_sub(b)))?;
                }
                MirInst::IMul { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a.wrapping_mul(b)))?;
                }
                MirInst::IBitAnd { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a & b))?;
                }
                MirInst::IBitOr { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a | b))?;
                }
                MirInst::IBitXor { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a ^ b))?;
                }
                MirInst::IShl { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a.wrapping_shl((b & 63) as u32)))?;
                }
                MirInst::IShr { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Int(a.wrapping_shr((b & 63) as u32)))?;
                }
                MirInst::IDiv { dst, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    if b == 0 {
                        return Ok(TvOutcome::Deopt {
                            kind: TvDeoptKind::DivByZero,
                            tier1_pc: None,
                            slots,
                        });
                    }
                    if a == i64::MIN && b == -1 {
                        return Ok(TvOutcome::Deopt {
                            kind: TvDeoptKind::IntOverflow,
                            tier1_pc: None,
                            slots,
                        });
                    }
                    set_val(&mut vals, dst, TvVal::Int(a / b))?;
                }
                MirInst::ICmp { dst, op, lhs, rhs } => {
                    let a = get_int(&vals, lhs)?;
                    let b = get_int(&vals, rhs)?;
                    set_val(&mut vals, dst, TvVal::Bool(eval_cmp(op, a, b)))?;
                }
                MirInst::BoolNot { dst, src } => {
                    let flag = get_bool(&vals, src)?;
                    set_val(&mut vals, dst, TvVal::Bool(!flag))?;
                }
                MirInst::IntToStatus { dst, src } => {
                    let v = get_int(&vals, src)?;
                    // Matches shell/JIT semantics: 0 -> exit 1 (falsy), non-zero -> exit 0 (truthy).
                    let status = i32::from(v == 0);
                    set_val(&mut vals, dst, TvVal::Status(status))?;
                }
                MirInst::LoadLocalInt { dst, slot } => {
                    let v = *slots
                        .get(slot.index())
                        .ok_or_else(|| format!("out-of-bounds {slot}"))?;
                    set_val(&mut vals, dst, TvVal::Int(v))?;
                }
                MirInst::StoreLocalInt { slot, val } => {
                    let v = get_int(&vals, val)?;
                    let dst = slots
                        .get_mut(slot.index())
                        .ok_or_else(|| format!("out-of-bounds {slot}"))?;
                    *dst = v;
                }
                MirInst::GuardEpoch {
                    expected_epoch_val,
                    deopt,
                } => {
                    let tier1_pc = check_deopt_live(func, &vals, deopt)?;
                    let expected = get_int(&vals, expected_epoch_val)?;
                    if env.scope_epoch != expected {
                        return Ok(TvOutcome::Deopt {
                            kind: TvDeoptKind::ScopeEpochChanged,
                            tier1_pc: Some(tier1_pc),
                            slots,
                        });
                    }
                }
                MirInst::Safepoint { deopt } => {
                    let tier1_pc = check_deopt_live(func, &vals, deopt)?;
                    if env.pending_signals != 0 {
                        return Ok(TvOutcome::Deopt {
                            kind: TvDeoptKind::SignalPending,
                            tier1_pc: Some(tier1_pc),
                            slots,
                        });
                    }
                }
                ref other => return Err(format!("unsupported MIR instruction in TV: {other:?}")),
            }
        }

        if steps >= max_steps {
            return Ok(TvOutcome::StepLimitExceeded);
        }
        steps += 1;

        match &block.term {
            MirTerm::Jump { target, args } => {
                cur_bb = transfer_edge(func, &mut vals, *target, args)?;
            }
            MirTerm::Branch {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                if get_bool(&vals, *cond)? {
                    cur_bb = transfer_edge(func, &mut vals, *then_bb, then_args)?;
                } else {
                    cur_bb = transfer_edge(func, &mut vals, *else_bb, else_args)?;
                }
            }
            MirTerm::Return { status } => {
                let st = get_status(&vals, *status)?;
                return Ok(TvOutcome::Returned { status: st, slots });
            }
            other => return Err(format!("unsupported MIR terminator in TV: {other:?}")),
        }
    }
}

fn transfer_edge(
    func: &MirFunction,
    vals: &mut [Option<TvVal>],
    target: MirBlockId,
    args: &[MirVal],
) -> Result<MirBlockId, String> {
    let target_block = func
        .blocks
        .get(target.index())
        .ok_or_else(|| format!("out-of-bounds branch target {target}"))?;
    if args.len() != target_block.params.len() {
        return Err(format!(
            "edge to {target} passed {} args, expected {}",
            args.len(),
            target_block.params.len()
        ));
    }

    // Evaluate all arguments before binding parameters to preserve parallel assignment.
    let mut evaluated: SmallVec<[TvVal; 4]> = SmallVec::with_capacity(args.len());
    for &arg in args {
        let v = vals
            .get(arg.index())
            .and_then(|x| *x)
            .ok_or_else(|| format!("undefined value {arg} on edge to {target}"))?;
        evaluated.push(v);
    }
    for (&(param, _), v) in target_block.params.iter().zip(evaluated) {
        set_val(vals, param, v)?;
    }
    Ok(target)
}

fn check_deopt_live(
    func: &MirFunction,
    vals: &[Option<TvVal>],
    deopt: DeoptPointId,
) -> Result<u32, String> {
    let point = func
        .deopt_points
        .get(deopt.index())
        .ok_or_else(|| format!("out-of-bounds {deopt}"))?;
    for &(_, val) in &point.live_mappings {
        if vals.get(val.index()).and_then(|v| *v).is_none() {
            return Err(format!("deopt {deopt} live mapping {val} is undefined"));
        }
    }
    Ok(point.tier1_pc)
}

fn set_val(vals: &mut [Option<TvVal>], dst: MirVal, val: TvVal) -> Result<(), String> {
    let slot = vals
        .get_mut(dst.index())
        .ok_or_else(|| format!("out-of-bounds dst {dst}"))?;
    *slot = Some(val);
    Ok(())
}

fn get_int(vals: &[Option<TvVal>], val: MirVal) -> Result<i64, String> {
    match vals.get(val.index()).and_then(|v| *v) {
        Some(TvVal::Int(n)) => Ok(n),
        Some(other) => Err(format!("expected Int for {val}, got {other:?}")),
        None => Err(format!("undefined Int value {val}")),
    }
}

fn get_bool(vals: &[Option<TvVal>], val: MirVal) -> Result<bool, String> {
    match vals.get(val.index()).and_then(|v| *v) {
        Some(TvVal::Bool(b)) => Ok(b),
        Some(other) => Err(format!("expected Bool for {val}, got {other:?}")),
        None => Err(format!("undefined Bool value {val}")),
    }
}

fn get_status(vals: &[Option<TvVal>], val: MirVal) -> Result<i32, String> {
    match vals.get(val.index()).and_then(|v| *v) {
        Some(TvVal::Status(s)) => Ok(s),
        Some(other) => Err(format!("expected Status for {val}, got {other:?}")),
        None => Err(format!("undefined Status value {val}")),
    }
}

const fn eval_cmp(op: CmpOp, lhs: i64, rhs: i64) -> bool {
    match op {
        CmpOp::Eq => lhs == rhs,
        CmpOp::Ne => lhs != rhs,
        CmpOp::Lt => lhs < rhs,
        CmpOp::Le => lhs <= rhs,
        CmpOp::Gt => lhs > rhs,
        CmpOp::Ge => lhs >= rhs,
    }
}

#[derive(Clone, Debug)]
pub(crate) enum RandOp {
    Const(i64),
    Load(u16),
    Add(usize, usize),
    Sub(usize, usize),
    Mul(usize, usize),
    Div(usize, usize),
    Store(u16, usize),
    GuardEpoch(u32),
    Safepoint(u32),
}

pub(crate) fn rand_ops_strategy() -> impl proptest::strategy::Strategy<Value = Vec<RandOp>> {
    use proptest::prelude::*;
    let cst = prop_oneof![
        Just(0i64),
        Just(1i64),
        Just(-1i64),
        Just(2i64),
        Just(i64::MIN),
        Just(i64::MAX),
        -32i64..=32i64,
    ];
    let op = prop_oneof![
        cst.prop_map(RandOp::Const),
        (0u16..3).prop_map(RandOp::Load),
        (0usize..16, 0usize..16).prop_map(|(a, b)| RandOp::Add(a, b)),
        (0usize..16, 0usize..16).prop_map(|(a, b)| RandOp::Sub(a, b)),
        (0usize..16, 0usize..16).prop_map(|(a, b)| RandOp::Mul(a, b)),
        (0usize..16, 0usize..16).prop_map(|(a, b)| RandOp::Div(a, b)),
        (0u16..3, 0usize..16).prop_map(|(s, a)| RandOp::Store(s, a)),
        (1u32..50).prop_map(RandOp::GuardEpoch),
        (50u32..100).prop_map(RandOp::Safepoint),
    ];
    proptest::collection::vec(op, 1..=10)
}

fn cmp_op_from_idx(idx: u8) -> CmpOp {
    match idx % 6 {
        0 => CmpOp::Eq,
        1 => CmpOp::Ne,
        2 => CmpOp::Lt,
        3 => CmpOp::Le,
        4 => CmpOp::Gt,
        _ => CmpOp::Ge,
    }
}

fn emit_rand_ops(
    b: &mut crate::mir::MirBuilder,
    ops: &[RandOp],
    slot_count: usize,
    epoch_val: MirVal,
    ints: &mut Vec<MirVal>,
    sp: osh_core::Span,
) {
    use crate::mir::types::{DeoptPoint, LocalSlot};
    use smallvec::smallvec;

    for op in ops {
        match *op {
            RandOp::Const(v) => ints.push(b.const_int(v, sp)),
            RandOp::Load(s) => {
                let slot = LocalSlot((s as usize % slot_count) as u16);
                ints.push(b.load_local_int(slot, sp));
            }
            RandOp::Add(a, c) => ints.push(b.iadd(ints[a % ints.len()], ints[c % ints.len()], sp)),
            RandOp::Sub(a, c) => ints.push(b.isub(ints[a % ints.len()], ints[c % ints.len()], sp)),
            RandOp::Mul(a, c) => ints.push(b.imul(ints[a % ints.len()], ints[c % ints.len()], sp)),
            RandOp::Div(a, c) => ints.push(b.idiv(ints[a % ints.len()], ints[c % ints.len()], sp)),
            RandOp::Store(s, a) => {
                let slot = LocalSlot((s as usize % slot_count) as u16);
                b.store_local_int(slot, ints[a % ints.len()], sp);
            }
            RandOp::GuardEpoch(pc) => {
                let live = *ints.last().expect("at least one live int");
                let deopt = b.add_deopt_point(DeoptPoint {
                    tier1_pc: pc,
                    live_mappings: smallvec![(0, live)],
                });
                b.guard_epoch(epoch_val, deopt, sp);
            }
            RandOp::Safepoint(pc) => {
                let live = *ints.last().expect("at least one live int");
                let deopt = b.add_deopt_point(DeoptPoint {
                    tier1_pc: pc,
                    live_mappings: smallvec![(0, live)],
                });
                b.safepoint(deopt, sp);
            }
        }
    }
}

pub(crate) struct RandMirSpec<'a> {
    pub(crate) slot_count: usize,
    pub(crate) use_loop: bool,
    pub(crate) loop_bound: i64,
    pub(crate) cmp_idx: u8,
    pub(crate) invert_cond: bool,
    pub(crate) expected_epoch: i64,
    pub(crate) entry_ops: &'a [RandOp],
    pub(crate) body_ops: &'a [RandOp],
    pub(crate) alt_ops: &'a [RandOp],
}

pub(crate) fn build_rand_mir(spec: &RandMirSpec<'_>) -> MirFunction {
    use crate::mir::MirBuilder;
    use crate::mir::types::{DeoptPoint, LocalSlotMeta, MirTy};
    use osh_core::{DialectId, Interner, SourceId, Span};
    use smallvec::smallvec;

    let sp = Span::new(SourceId(0), 0, 1);
    let mut interner = Interner::new();
    let mut b = MirBuilder::new(None, DialectId::Zsh);
    for idx in 0..spec.slot_count {
        b.add_local(LocalSlotMeta {
            name: interner.intern_str(&format!("s{idx}")),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: true,
        });
    }

    let entry = b.create_block();
    b.switch_to_block(entry);
    let epoch_val = b.const_int(spec.expected_epoch, sp);
    let zero = b.const_int(0, sp);
    let one = b.const_int(1, sp);
    let mut entry_ints = vec![zero, one, epoch_val];
    emit_rand_ops(
        &mut b,
        spec.entry_ops,
        spec.slot_count,
        epoch_val,
        &mut entry_ints,
        sp,
    );

    if spec.use_loop {
        let header = b.create_loop_header();
        let body = b.create_block();
        let exit = b.create_block();
        let i_phi = b.add_block_param(header, MirTy::Int64);
        let acc_phi = b.add_block_param(header, MirTy::Int64);

        let limit = b.const_int(spec.loop_bound, sp);
        let init_acc = *entry_ints.last().expect("entry int");
        b.jump(header, smallvec![zero, init_acc]);

        b.switch_to_block(header);
        let hdr_deopt = b.add_deopt_point(DeoptPoint {
            tier1_pc: 200,
            live_mappings: smallvec![(0, i_phi), (1, acc_phi)],
        });
        b.safepoint(hdr_deopt, sp);
        b.guard_epoch(epoch_val, hdr_deopt, sp);
        let cond = b.icmp(CmpOp::Lt, i_phi, limit, sp);
        b.branch(cond, body, smallvec![], exit, smallvec![]);

        b.switch_to_block(body);
        let mut body_ints = entry_ints.clone();
        body_ints.push(i_phi);
        body_ints.push(acc_phi);
        emit_rand_ops(
            &mut b,
            spec.body_ops,
            spec.slot_count,
            epoch_val,
            &mut body_ints,
            sp,
        );
        let next_acc = b.iadd(acc_phi, *body_ints.last().expect("body int"), sp);
        let next_i = b.iadd(i_phi, one, sp);
        b.jump(header, smallvec![next_i, next_acc]);

        b.switch_to_block(exit);
        let st = b.int_to_status(acc_phi, sp);
        b.ret(st);
    } else {
        let then_bb = b.create_block();
        let else_bb = b.create_block();
        let merge_bb = b.create_block();
        let merged = b.add_block_param(merge_bb, MirTy::Int64);

        let lhs = entry_ints[entry_ints.len().saturating_sub(2)];
        let rhs = entry_ints[entry_ints.len() - 1];
        let mut cond = b.icmp(cmp_op_from_idx(spec.cmp_idx), lhs, rhs, sp);
        if spec.invert_cond {
            cond = b.bool_not(cond, sp);
        }
        b.branch(cond, then_bb, smallvec![], else_bb, smallvec![]);

        b.switch_to_block(then_bb);
        let mut then_ints = entry_ints.clone();
        emit_rand_ops(
            &mut b,
            spec.body_ops,
            spec.slot_count,
            epoch_val,
            &mut then_ints,
            sp,
        );
        b.jump(merge_bb, smallvec![*then_ints.last().expect("then int")]);

        b.switch_to_block(else_bb);
        let mut else_ints = entry_ints.clone();
        emit_rand_ops(
            &mut b,
            spec.alt_ops,
            spec.slot_count,
            epoch_val,
            &mut else_ints,
            sp,
        );
        b.jump(merge_bb, smallvec![*else_ints.last().expect("else int")]);

        b.switch_to_block(merge_bb);
        let st = b.int_to_status(merged, sp);
        b.ret(st);
    }

    b.build_verified()
        .expect("generator always produces valid MIR")
}
