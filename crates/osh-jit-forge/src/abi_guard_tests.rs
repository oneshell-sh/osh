//! ABI and memory-boundary canary tests for `JitSlab` entries under both `FastOsr` and `Optimizing`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
use osh_mir::{
    CmpOp, DeoptPoint, LocalSlotMeta, MirBuilder, MirFuncId, MirFunction, MirTy, SwitchTable,
};

use crate::osr_rt::FastSlice;
use crate::{ForgeJitBackend, JitBackend, JitExecCtx, JitExitCode, JitOptTier, OPT_O2_ENABLED};

const HEAD_CANARY: u64 = 0xDEAD_BEEF_CAFE_BABE;
const TAIL_CANARY: u64 = 0x0123_4567_89AB_CDEF;
const TIERS: [JitOptTier; 2] = [JitOptTier::FastOsr, JitOptTier::Optimizing];

#[repr(C)]
struct GuardedCtx {
    head: u64,
    ctx: JitExecCtx,
    tail: u64,
}

impl GuardedCtx {
    fn new(ctx: JitExecCtx) -> Self {
        Self {
            head: HEAD_CANARY,
            ctx,
            tail: TAIL_CANARY,
        }
    }

    fn assert_canaries(&self, label: &str) {
        assert_eq!(
            self.head, HEAD_CANARY,
            "{label}: JitExecCtx head canary clobbered"
        );
        assert_eq!(
            self.tail, TAIL_CANARY,
            "{label}: JitExecCtx tail canary clobbered"
        );
    }
}

#[repr(C)]
struct GuardedSlots<const N: usize> {
    head: u64,
    slots: [u64; N],
    tail: u64,
}

impl<const N: usize> GuardedSlots<N> {
    fn new(slots: [u64; N]) -> Self {
        Self {
            head: HEAD_CANARY,
            slots,
            tail: TAIL_CANARY,
        }
    }

    fn assert_canaries(&self, label: &str) {
        assert_eq!(
            self.head, HEAD_CANARY,
            "{label}: slot buffer head canary clobbered"
        );
        assert_eq!(
            self.tail, TAIL_CANARY,
            "{label}: slot buffer tail canary clobbered"
        );
    }
}

/// Minimal bridge matching `OSR_BRIDGE_SLICES_PTR_OFFSET == 0`, with a trailing canary.
#[repr(C)]
struct GuardedSliceBridge {
    slices_ptr: *const FastSlice,
    tail: u64,
}

#[repr(C)]
struct GuardedSliceTable<const N: usize> {
    head: u64,
    slices: [FastSlice; N],
    tail: u64,
}

fn span() -> Span {
    Span::new(SourceId(0), 0, 1)
}

fn empty_deopt(pc: u32) -> DeoptPoint {
    DeoptPoint {
        tier1_pc: pc,
        live_mappings: Default::default(),
    }
}

fn invoke_and_check<const N: usize>(
    entry: &dyn crate::CompiledJitEntry,
    guarded_ctx: &mut GuardedCtx,
    guarded_slots: &mut GuardedSlots<N>,
    label: &str,
) -> JitExitCode {
    assert!(
        entry.required_local_slots() <= N,
        "{label}: insufficient slot buffer"
    );
    // SAFETY: `guarded_slots.slots` has at least `required_local_slots()` aligned `u64` entries
    // and callers populate `pending_signals_ptr`, `scope_epoch_ptr`, and `state_ptr` as required
    // by each compiled test MIR.
    let exit = unsafe { entry.invoke(&mut guarded_ctx.ctx) };
    guarded_ctx.assert_canaries(label);
    guarded_slots.assert_canaries(label);
    exit
}

#[test]
fn opt_o2_enabled_matches_feature_flag() {
    assert_eq!(OPT_O2_ENABLED, cfg!(feature = "opt-o2"));
}

#[test]
fn jit_exec_ctx_repr_c_offsets_are_within_bounds() {
    let size = std::mem::size_of::<JitExecCtx>() as i32;
    for (name, off, field_size) in [
        ("state_ptr", JitExecCtx::OFFSET_STATE_PTR, 8),
        ("world_ptr", JitExecCtx::OFFSET_WORLD_PTR, 8),
        (
            "pending_signals_ptr",
            JitExecCtx::OFFSET_PENDING_SIGNALS_PTR,
            8,
        ),
        ("scope_epoch_ptr", JitExecCtx::OFFSET_SCOPE_EPOCH_PTR, 8),
        ("local_slots_ptr", JitExecCtx::OFFSET_LOCAL_SLOTS_PTR, 8),
        ("deopt_id", JitExecCtx::OFFSET_DEOPT_ID, 4),
        ("last_status", JitExecCtx::OFFSET_LAST_STATUS, 4),
    ] {
        assert!(off >= 0, "{name} offset negative");
        assert!(off + field_size <= size, "{name} exceeds JitExecCtx size");
    }
    assert_eq!(std::mem::align_of::<JitExecCtx>(), 8);
}

#[test]
fn completed_arith_loop_preserves_canaries() {
    let mut interner = Interner::new();
    let sp = span();
    let mut b = MirBuilder::new(Some(interner.intern_str("abi_arith_loop")), DialectId::Zsh);
    let slot_sum = b.add_local(LocalSlotMeta {
        name: interner.intern_str("sum"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let slot_last = b.add_local(LocalSlotMeta {
        name: interner.intern_str("last"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });

    let entry = b.create_block();
    let header = b.create_loop_header();
    let body = b.create_block();
    let exit = b.create_block();

    let i_param = b.add_block_param(header, MirTy::Int64);
    let acc_param = b.add_block_param(header, MirTy::Int64);
    let final_i = b.add_block_param(exit, MirTy::Int64);
    let final_acc = b.add_block_param(exit, MirTy::Int64);
    let d0 = b.add_deopt_point(empty_deopt(1));

    b.switch_to_block(entry);
    let zero = b.const_int(0, sp);
    let one = b.const_int(1, sp);
    let limit = b.const_int(256, sp);
    b.jump(header, vec![zero, zero]);

    b.switch_to_block(header);
    b.safepoint(d0, sp);
    let cond = b.icmp(CmpOp::Lt, i_param, limit, sp);
    b.branch(cond, body, vec![], exit, vec![i_param, acc_param]);

    b.switch_to_block(body);
    let next_acc = b.iadd(acc_param, i_param, sp);
    let next_i = b.iadd(i_param, one, sp);
    b.jump(header, vec![next_i, next_acc]);

    b.switch_to_block(exit);
    b.store_local_int(slot_sum, final_acc, sp);
    b.store_local_int(slot_last, final_i, sp);
    let st = b.int_to_status(final_acc, sp);
    b.ret(st);

    let mir = b.build_verified().expect("valid arith loop MIR");
    let mut backend = ForgeJitBackend::new().expect("host ISA");

    for (idx, tier) in TIERS.into_iter().enumerate() {
        let compiled = backend
            .compile_function(MirFuncId(900 + idx as u32), &mir, tier)
            .expect("compile arith loop");
        let pending = AtomicU64::new(0);
        let epoch = 42u64;
        let mut slots = GuardedSlots::new([0u64; 2]);
        let mut ctx = GuardedCtx::new(JitExecCtx {
            pending_signals_ptr: pending.as_ptr(),
            scope_epoch_ptr: &raw const epoch,
            local_slots_ptr: slots.slots.as_mut_ptr(),
            deopt_id: 0xAAAA_BBBB,
            last_status: -1,
            ..JitExecCtx::default()
        });
        let label = format!("arith_loop/{tier:?}");
        let code = invoke_and_check(&*compiled, &mut ctx, &mut slots, &label);
        assert_eq!(code, JitExitCode::Completed, "{label}");
        assert_eq!(slots.slots[0], 32_640, "{label}");
        assert_eq!(slots.slots[1], 256, "{label}");
        assert_eq!(ctx.ctx.last_status, 0, "{label}");
        assert_eq!(
            ctx.ctx.deopt_id, 0xAAAA_BBBB,
            "{label}: deopt_id touched on success"
        );
    }
}

#[test]
fn completed_switch_bytes_preserves_canaries() {
    let mut interner = Interner::new();
    let sp = span();
    let mut b = MirBuilder::new(Some(interner.intern_str("abi_switch")), DialectId::Zsh);
    let slot_key = b.add_local(LocalSlotMeta {
        name: interner.intern_str("k"),
        speculated_ty: MirTy::Bytes,
        escapes_to_dynamic: false,
    });
    let slot_out = b.add_local(LocalSlotMeta {
        name: interner.intern_str("out"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });

    let arms: &[(&[u8], i64)] = &[
        (b"a", 1),
        (b"add", 2),
        (b"sub", 3),
        (b"mul", 4),
        (b"div", 5),
        (b"configure_target", 6),
        (b"uninstall_target", 7),
        (b"benchmark_target", 8),
    ];

    let entry = b.create_block();
    let default_bb = b.create_block();
    let mut table = SwitchTable::default();
    let mut arm_bbs = Vec::with_capacity(arms.len());
    for &(lit, val) in arms {
        let bb = b.create_block();
        table.arms.push((SmallBytes::from_slice(lit), bb));
        arm_bbs.push((bb, val));
    }

    b.switch_to_block(entry);
    let key = b.load_local_bytes(slot_key, sp);
    let tbl = b.add_switch_table(table);
    b.switch_bytes(key, tbl, default_bb);

    for (bb, val) in arm_bbs {
        b.switch_to_block(bb);
        let c = b.const_int(val, sp);
        b.store_local_int(slot_out, c, sp);
        let st = b.int_to_status(c, sp);
        b.ret(st);
    }

    b.switch_to_block(default_bb);
    let miss = b.const_int(99, sp);
    b.store_local_int(slot_out, miss, sp);
    let st = b.int_to_status(miss, sp);
    b.ret(st);

    let mir = b.build_verified().expect("valid switch MIR");
    let mut backend = ForgeJitBackend::new().expect("host ISA");

    for (idx, tier) in TIERS.into_iter().enumerate() {
        let compiled = backend
            .compile_function(MirFuncId(910 + idx as u32), &mir, tier)
            .expect("compile switch");

        for (probe, expected) in [
            (b"mul".as_slice(), 4u64),
            (b"benchmark_target", 8),
            (b"nope", 99),
        ] {
            let slice_table = GuardedSliceTable {
                head: HEAD_CANARY,
                slices: [FastSlice {
                    ptr: probe.as_ptr(),
                    len: probe.len() as u32,
                    _pad: 0,
                }],
                tail: TAIL_CANARY,
            };
            let mut bridge = GuardedSliceBridge {
                slices_ptr: slice_table.slices.as_ptr(),
                tail: TAIL_CANARY,
            };
            let mut slots = GuardedSlots::new([0u64, 0u64]);
            let mut ctx = GuardedCtx::new(JitExecCtx {
                state_ptr: (&raw mut bridge).cast::<c_void>(),
                local_slots_ptr: slots.slots.as_mut_ptr(),
                last_status: -1,
                ..JitExecCtx::default()
            });
            let label = format!("switch_bytes/{tier:?}/{:?}", String::from_utf8_lossy(probe));
            let code = invoke_and_check(&*compiled, &mut ctx, &mut slots, &label);
            assert_eq!(
                slice_table.head, HEAD_CANARY,
                "{label}: slice table head canary"
            );
            assert_eq!(
                slice_table.tail, TAIL_CANARY,
                "{label}: slice table tail canary"
            );
            assert_eq!(bridge.tail, TAIL_CANARY, "{label}: bridge tail canary");
            assert_eq!(code, JitExitCode::Completed, "{label}");
            assert_eq!(slots.slots[1], expected, "{label}");
            assert_eq!(ctx.ctx.last_status, 0, "{label}");
        }
    }
}

#[test]
fn completed_const_idiv_and_const_deopts_preserve_canaries() {
    let mut interner = Interner::new();
    let sp = span();

    let mut build_const_div = |divisor: i64| -> MirFunction {
        let mut b = MirBuilder::new(Some(interner.intern_str("abi_const_div")), DialectId::Zsh);
        let slot_lhs = b.add_local(LocalSlotMeta {
            name: interner.intern_str("lhs"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let slot_out = b.add_local(LocalSlotMeta {
            name: interner.intern_str("out"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let lhs = b.load_local_int(slot_lhs, sp);
        let rhs = b.const_int(divisor, sp);
        let q = b.idiv(lhs, rhs, sp);
        b.store_local_int(slot_out, q, sp);
        let st = b.int_to_status(q, sp);
        b.ret(st);
        b.build_verified().expect("valid const div MIR")
    };

    let mir_div7 = build_const_div(7);
    let mir_div0 = build_const_div(0);
    let mir_div_neg1 = build_const_div(-1);
    let mut backend = ForgeJitBackend::new().expect("host ISA");

    for (idx, tier) in TIERS.into_iter().enumerate() {
        let c7 = backend
            .compile_function(MirFuncId(920 + idx as u32), &mir_div7, tier)
            .expect("compile const div 7");
        let mut slots = GuardedSlots::new([(-100i64) as u64, 0u64]);
        let mut ctx = GuardedCtx::new(JitExecCtx {
            local_slots_ptr: slots.slots.as_mut_ptr(),
            last_status: -1,
            ..JitExecCtx::default()
        });
        let label = format!("const_div7/{tier:?}");
        assert_eq!(
            invoke_and_check(&*c7, &mut ctx, &mut slots, &label),
            JitExitCode::Completed
        );
        assert_eq!(slots.slots[1] as i64, -14, "{label}");
        assert_eq!(ctx.ctx.last_status, 0, "{label}");

        let c0 = backend
            .compile_function(MirFuncId(930 + idx as u32), &mir_div0, tier)
            .expect("compile const div 0");
        let mut slots = GuardedSlots::new([42u64, 0x5555_5555]);
        let mut ctx = GuardedCtx::new(JitExecCtx {
            local_slots_ptr: slots.slots.as_mut_ptr(),
            deopt_id: u32::MAX,
            ..JitExecCtx::default()
        });
        let label = format!("const_div0/{tier:?}");
        assert_eq!(
            invoke_and_check(&*c0, &mut ctx, &mut slots, &label),
            JitExitCode::DeoptRuntimeError,
            "{label}"
        );
        assert_eq!(
            slots.slots[1], 0x5555_5555,
            "{label}: output mutated before deopt"
        );

        let c_neg1 = backend
            .compile_function(MirFuncId(940 + idx as u32), &mir_div_neg1, tier)
            .expect("compile const div -1");
        let mut slots = GuardedSlots::new([i64::MIN as u64, 0x6666_6666]);
        let mut ctx = GuardedCtx::new(JitExecCtx {
            local_slots_ptr: slots.slots.as_mut_ptr(),
            deopt_id: u32::MAX,
            ..JitExecCtx::default()
        });
        let label = format!("const_div_neg1_overflow/{tier:?}");
        assert_eq!(
            invoke_and_check(&*c_neg1, &mut ctx, &mut slots, &label),
            JitExitCode::DeoptIntOverflow,
            "{label}"
        );
        assert_eq!(
            slots.slots[1], 0x6666_6666,
            "{label}: output mutated before deopt"
        );
    }
}

#[test]
fn signal_and_scope_epoch_deopts_preserve_canaries() {
    let sp = span();

    let mut sig_b = MirBuilder::new(None, DialectId::Zsh);
    let _ = sig_b.add_deopt_point(empty_deopt(1));
    let _ = sig_b.add_deopt_point(empty_deopt(2));
    let sig_d = sig_b.add_deopt_point(empty_deopt(3));
    let sig_entry = sig_b.create_block();
    sig_b.switch_to_block(sig_entry);
    sig_b.safepoint(sig_d, sp);
    let one = sig_b.const_int(1, sp);
    let st = sig_b.int_to_status(one, sp);
    sig_b.ret(st);
    let sig_mir = sig_b.build_verified().expect("valid safepoint MIR");

    let mut ep_b = MirBuilder::new(None, DialectId::Zsh);
    let _ = ep_b.add_deopt_point(empty_deopt(10));
    let ep_d = ep_b.add_deopt_point(empty_deopt(11));
    let ep_entry = ep_b.create_block();
    ep_b.switch_to_block(ep_entry);
    let expected_ep = ep_b.const_int(7, sp);
    ep_b.guard_epoch(expected_ep, ep_d, sp);
    let one = ep_b.const_int(1, sp);
    let st = ep_b.int_to_status(one, sp);
    ep_b.ret(st);
    let ep_mir = ep_b.build_verified().expect("valid guard_epoch MIR");

    let mut backend = ForgeJitBackend::new().expect("host ISA");

    for (idx, tier) in TIERS.into_iter().enumerate() {
        let sig_entry = backend
            .compile_function(MirFuncId(950 + idx as u32), &sig_mir, tier)
            .expect("compile safepoint");
        let pending = AtomicU64::new(1 << 4);
        let mut slots = GuardedSlots::<0>::new([]);
        let mut ctx = GuardedCtx::new(JitExecCtx {
            pending_signals_ptr: pending.as_ptr(),
            deopt_id: u32::MAX,
            ..JitExecCtx::default()
        });
        let label = format!("signal_deopt/{tier:?}");
        assert_eq!(
            invoke_and_check(&*sig_entry, &mut ctx, &mut slots, &label),
            JitExitCode::DeoptSignalPending,
            "{label}"
        );
        assert_eq!(ctx.ctx.deopt_id, sig_d.0, "{label}");
        assert_eq!(pending.load(Ordering::Relaxed), 1 << 4, "{label}");

        let ep_entry = backend
            .compile_function(MirFuncId(960 + idx as u32), &ep_mir, tier)
            .expect("compile guard_epoch");
        let stale_epoch = 8u64;
        let mut slots = GuardedSlots::<0>::new([]);
        let mut ctx = GuardedCtx::new(JitExecCtx {
            scope_epoch_ptr: &raw const stale_epoch,
            deopt_id: u32::MAX,
            ..JitExecCtx::default()
        });
        let label = format!("epoch_deopt/{tier:?}");
        assert_eq!(
            invoke_and_check(&*ep_entry, &mut ctx, &mut slots, &label),
            JitExitCode::DeoptScopeEpochChanged,
            "{label}"
        );
        assert_eq!(ctx.ctx.deopt_id, ep_d.0, "{label}");
    }
}

#[test]
fn dynamic_idiv_overflow_and_div_by_zero_preserve_canaries() {
    let mut interner = Interner::new();
    let sp = span();
    let mut b = MirBuilder::new(Some(interner.intern_str("abi_dyn_div")), DialectId::Zsh);
    let slot_lhs = b.add_local(LocalSlotMeta {
        name: interner.intern_str("lhs"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let slot_rhs = b.add_local(LocalSlotMeta {
        name: interner.intern_str("rhs"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let slot_out = b.add_local(LocalSlotMeta {
        name: interner.intern_str("out"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });

    let entry = b.create_block();
    b.switch_to_block(entry);
    let lhs = b.load_local_int(slot_lhs, sp);
    let rhs = b.load_local_int(slot_rhs, sp);
    let q = b.idiv(lhs, rhs, sp);
    b.store_local_int(slot_out, q, sp);
    let st = b.int_to_status(q, sp);
    b.ret(st);

    let mir = b.build_verified().expect("valid dynamic idiv MIR");
    let mut backend = ForgeJitBackend::new().expect("host ISA");

    for (idx, tier) in TIERS.into_iter().enumerate() {
        let compiled = backend
            .compile_function(MirFuncId(970 + idx as u32), &mir, tier)
            .expect("compile dyn div");

        for (lhs, rhs, expected_exit, label_kind) in [
            (i64::MIN, -1, JitExitCode::DeoptIntOverflow, "overflow"),
            (42, 0, JitExitCode::DeoptRuntimeError, "div_by_zero"),
        ] {
            let mut slots = GuardedSlots::new([lhs as u64, rhs as u64, 0x7777_7777]);
            let mut ctx = GuardedCtx::new(JitExecCtx {
                local_slots_ptr: slots.slots.as_mut_ptr(),
                deopt_id: u32::MAX,
                ..JitExecCtx::default()
            });
            let label = format!("dyn_idiv_{label_kind}/{tier:?}");
            assert_eq!(
                invoke_and_check(&*compiled, &mut ctx, &mut slots, &label),
                expected_exit,
                "{label}"
            );
            assert_eq!(
                slots.slots[2], 0x7777_7777,
                "{label}: output mutated before deopt"
            );
        }
    }
}
