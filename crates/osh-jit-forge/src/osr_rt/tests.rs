use std::sync::atomic::AtomicU64;

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
use osh_mir::{
    CmpOp, CompiledPattern, DeoptPoint, LocalSlotMeta, MirBuilder, MirFuncId, MirTy, TrimSide,
    optimize_mir,
};
use rustc_hash::FxHashMap;

use super::*;
use crate::{ForgeJitBackend, JitBackend, JitOptTier};

#[test]
fn invoke_osr_runs_specialized_prefix_and_suffix_trims_zero_alloc() {
    let mut interner = Interner::new();
    let span = Span::new(SourceId(0), 0, 1);
    let mut b = MirBuilder::new(Some(interner.intern_str("osr_trim")), DialectId::Zsh);

    let slot_i = b.add_local(LocalSlotMeta {
        name: interner.intern_str("i"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let slot_s = b.add_local(LocalSlotMeta {
        name: interner.intern_str("s"),
        speculated_ty: MirTy::Bytes,
        escapes_to_dynamic: false,
    });
    let slot_a = b.add_local(LocalSlotMeta {
        name: interner.intern_str("a"),
        speculated_ty: MirTy::Bytes,
        escapes_to_dynamic: false,
    });
    let slot_b = b.add_local(LocalSlotMeta {
        name: interner.intern_str("b"),
        speculated_ty: MirTy::Bytes,
        escapes_to_dynamic: false,
    });

    let pat0 = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("foo_")));
    let pat1 = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("_baz")));

    let entry = b.create_block();
    let header = b.create_loop_header();
    let body = b.create_block();
    let exit = b.create_block();

    let i_p = b.add_block_param(header, MirTy::Int64);
    let a_p = b.add_block_param(header, MirTy::Bytes);
    let b_p = b.add_block_param(header, MirTy::Bytes);
    let out_i = b.add_block_param(exit, MirTy::Int64);
    let out_a = b.add_block_param(exit, MirTy::Bytes);
    let out_b = b.add_block_param(exit, MirTy::Bytes);
    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: Default::default(),
    });

    b.switch_to_block(entry);
    let i0 = b.load_local_int(slot_i, span);
    let s0 = b.load_local_bytes(slot_s, span);
    let a0 = b.load_local_bytes(slot_a, span);
    let b0 = b.load_local_bytes(slot_b, span);
    let limit = b.const_int(200, span);
    let one = b.const_int(1, span);
    b.jump(header, vec![i0, a0, b0]);

    b.switch_to_block(header);
    b.safepoint(deopt, span);
    let cond = b.icmp(CmpOp::Lt, i_p, limit, span);
    b.branch(cond, body, vec![], exit, vec![i_p, a_p, b_p]);

    b.switch_to_block(body);
    let a1 = b.trim_fast(s0, pat0, TrimSide::Prefix, false, span);
    let b1 = b.trim_fast(a1, pat1, TrimSide::Suffix, false, span);
    let i1 = b.iadd(i_p, one, span);
    b.store_local_int(slot_i, i1, span);
    b.store_local_bytes(slot_a, a1, span);
    b.store_local_bytes(slot_b, b1, span);
    b.jump(header, vec![i1, a1, b1]);

    b.switch_to_block(exit);
    b.store_local_int(slot_i, out_i, span);
    b.store_local_bytes(slot_a, out_a, span);
    b.store_local_bytes(slot_b, out_b, span);
    let st = b.int_to_status(one, span);
    b.ret(st);

    let mut mir = b.build_verified().expect("valid MIR");
    let stats = optimize_mir(&mut mir);
    assert_eq!(stats.patterns_specialized, 2);

    let patterns: Vec<OsrPatternSlot> = mir
        .patterns
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            assert!(is_fast_trim_pattern(p));
            OsrPatternSlot {
                pattern: p.clone(),
                slot_a: 3 + idx * 2,
                slot_b: 3 + idx * 2 + 1,
            }
        })
        .collect();

    let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
    let compiled = backend
        .compile_function(MirFuncId(10), &mir, JitOptTier::FastOsr)
        .expect("compile OSR trim");

    let mut local_slots = [0u64, 0u64, 1u64, 2u64];
    let mut bytes_slots = vec![
        SmallBytes::from("foo_middle_payload_longer_than_22_bytes_baz"),
        SmallBytes::empty(),
        SmallBytes::empty(),
        SmallBytes::empty(),
        SmallBytes::empty(),
        SmallBytes::empty(),
        SmallBytes::empty(),
    ];
    let pending = AtomicU64::new(0);
    let epoch = 0u64;

    let outcome = invoke_osr(
        &*compiled,
        &mut local_slots,
        &mut bytes_slots,
        &patterns,
        pending.as_ptr(),
        &epoch,
    );
    assert_eq!(outcome.exit, JitExitCode::Completed);
    assert_eq!(outcome.last_status, 0);
    assert_eq!(local_slots[0], 200);
    assert_eq!(
        bytes_slots[local_slots[2] as usize].as_bytes(),
        b"middle_payload_longer_than_22_bytes_baz"
    );
    assert_eq!(
        bytes_slots[local_slots[3] as usize].as_bytes(),
        b"middle_payload_longer_than_22_bytes"
    );
    assert!(bytes_slots[0].shares_backing(&bytes_slots[local_slots[3] as usize]));
}

#[test]
fn invoke_osr_ext_runs_bytes_len_pattern_array_and_assoc_helpers() {
    let mut interner = Interner::new();
    let span = Span::new(SourceId(0), 0, 1);
    let mut b = MirBuilder::new(Some(interner.intern_str("osr_ext")), DialectId::Zsh);

    let sym_assoc = interner.intern_str("m");
    let slot_total = b.add_local(LocalSlotMeta {
        name: interner.intern_str("total"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let slot_last = b.add_local(LocalSlotMeta {
        name: interner.intern_str("last"),
        speculated_ty: MirTy::Bytes,
        escapes_to_dynamic: false,
    });
    let lit_val = b.add_literal("hit");
    let pat0 = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("k*")));

    let entry = b.create_block();
    let header = b.create_loop_header();
    let body = b.create_block();
    let hit_bb = b.create_block();
    let latch = b.create_block();
    let exit = b.create_block();

    let i_p = b.add_block_param(header, MirTy::Int64);
    let tot_p = b.add_block_param(header, MirTy::Int64);
    let last_p = b.add_block_param(header, MirTy::Bytes);

    let l_tot = b.add_block_param(latch, MirTy::Int64);
    let l_last = b.add_block_param(latch, MirTy::Bytes);

    let e_tot = b.add_block_param(exit, MirTy::Int64);
    let e_last = b.add_block_param(exit, MirTy::Bytes);

    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: Default::default(),
    });

    b.switch_to_block(entry);
    let zero = b.const_int(0, span);
    let one = b.const_int(1, span);
    let limit = b.const_int(3, span);
    let lit_hit = b.const_bytes(lit_val, span);
    let init_last = b.load_local_bytes(slot_last, span);
    b.jump(header, vec![zero, zero, init_last]);

    b.switch_to_block(header);
    b.safepoint(deopt, span);
    let cond = b.icmp(CmpOp::Lt, i_p, limit, span);
    b.branch(cond, body, vec![], exit, vec![tot_p, last_p]);

    b.switch_to_block(body);
    let elem = b.array_get(0, i_p, false, span);
    let is_k = b.pattern_match(elem, pat0, span);
    b.branch(is_k, hit_bb, vec![], latch, vec![tot_p, last_p]);

    b.switch_to_block(hit_bb);
    let len = b.bytes_len(elem, span);
    let next_tot = b.iadd(tot_p, len, span);
    b.assoc_set(sym_assoc, elem, lit_hit, 0, span);
    let fetched = b.assoc_get(sym_assoc, elem, 0, span);
    let copied = b.bytes_copy(fetched, slot_last, span);
    b.jump(latch, vec![next_tot, copied]);

    b.switch_to_block(latch);
    let next_i = b.iadd(i_p, one, span);
    b.jump(header, vec![next_i, l_tot, l_last]);

    b.switch_to_block(exit);
    b.store_local_int(slot_total, e_tot, span);
    b.store_local_bytes(slot_last, e_last, span);
    let st = b.int_to_status(one, span);
    b.ret(st);

    let mut mir = b.build_verified().expect("valid MIR");
    let _ = optimize_mir(&mut mir);

    let patterns: Vec<OsrPatternSlot> = mir
        .patterns
        .iter()
        .map(|p| OsrPatternSlot {
            pattern: p.clone(),
            slot_a: 0,
            slot_b: 0,
        })
        .collect();

    let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
    let compiled = backend
        .compile_function(MirFuncId(11), &mir, JitOptTier::FastOsr)
        .expect("compile OSR ext");

    let arr = [
        SmallBytes::from("k1"),
        SmallBytes::from("skip"),
        SmallBytes::from("k22"),
    ];
    let arrays: [&[SmallBytes]; 1] = [&arr];
    let mut assoc_maps = vec![Box::new(FxHashMap::default())];
    let mut local_slots = [0u64, 1u64]; // lit 0 is "hit", bytes_var 0 starts at index 1
    let mut bytes_vars = [SmallBytes::empty()];
    let pending = AtomicU64::new(0);
    let epoch = 0u64;

    let mut env = OsrRuntimeEnv {
        local_slots: &mut local_slots,
        literals: &mir.literals,
        bytes_vars: &mut bytes_vars,
        bytes_var_local_slots: &[slot_last.0],
        patterns: &patterns,
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &arrays,
        assoc_maps: &mut assoc_maps,
        pending_signals_ptr: pending.as_ptr(),
        scope_epoch: &epoch,
    };

    let outcome = invoke_osr_ext(&*compiled, &mut env);
    assert_eq!(outcome.exit, JitExitCode::Completed);
    assert_eq!(local_slots[0], 5); // len("k1") + len("k22") == 2 + 3
    assert_eq!(bytes_vars[0].as_bytes(), b"hit");
    assert_eq!(assoc_maps[0].len(), 2);
    assert_eq!(
        assoc_maps[0]
            .get(&SmallBytes::from("k22"))
            .map(SmallBytes::as_bytes),
        Some(b"hit".as_slice())
    );
}

#[test]
fn invoke_osr_ext_and_legacy_reject_undersized_slots_oob_handles_and_bad_ptrs() {
    let mut interner = Interner::new();
    let span = Span::new(SourceId(0), 0, 1);
    let mut b = MirBuilder::new(Some(interner.intern_str("bounds_check")), DialectId::Zsh);

    let slot_i = b.add_local(LocalSlotMeta {
        name: interner.intern_str("i"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let slot_s = b.add_local(LocalSlotMeta {
        name: interner.intern_str("s"),
        speculated_ty: MirTy::Bytes,
        escapes_to_dynamic: false,
    });
    let lit = b.add_literal("abc");
    let pat = b.add_pattern(CompiledPattern::Literal(SmallBytes::from("a")));

    let entry = b.create_block();
    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 0,
        live_mappings: Default::default(),
    });
    b.switch_to_block(entry);
    b.safepoint(deopt, span);
    let _iv = b.load_local_int(slot_i, span);
    let sv = b.load_local_bytes(slot_s, span);
    let _len = b.bytes_len(sv, span);
    let lv = b.const_bytes(lit, span);
    let _m = b.pattern_match(lv, pat, span);
    let one = b.const_int(1, span);
    let st = b.int_to_status(one, span);
    b.ret(st);

    let mir = b.build_verified().expect("valid MIR");
    let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
    let compiled = backend
        .compile_function(MirFuncId(12), &mir, JitOptTier::FastOsr)
        .expect("compile bounds_check");

    assert_eq!(compiled.required_local_slots(), 2);
    assert_eq!(compiled.required_literals(), 1);
    assert_eq!(compiled.required_patterns(), 1);
    assert_eq!(compiled.bytes_local_slots(), &[1]);

    let pending = AtomicU64::new(0);
    let epoch = 0u64;
    let patterns = [OsrPatternSlot {
        pattern: CompiledPattern::Literal(SmallBytes::from("a")),
        slot_a: 0,
        slot_b: 0,
    }];
    let lits = [SmallBytes::from("abc")];

    // 1. Undersized `local_slots` returns DeoptRuntimeError instead of OOB access.
    let mut short_slots = [0u64; 1];
    let mut bvars = [SmallBytes::from("x")];
    let mut env = OsrRuntimeEnv {
        local_slots: &mut short_slots,
        literals: &lits,
        bytes_vars: &mut bvars,
        bytes_var_local_slots: &[1],
        patterns: &patterns,
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &[],
        assoc_maps: &mut [],
        pending_signals_ptr: pending.as_ptr(),
        scope_epoch: &epoch,
    };
    assert_eq!(
        invoke_osr_ext(&*compiled, &mut env).exit,
        JitExitCode::DeoptRuntimeError
    );

    // 2. Out-of-bounds `bytes_var_local_slots` index.
    let mut slots = [0u64, 1u64];
    let mut env = OsrRuntimeEnv {
        local_slots: &mut slots,
        literals: &lits,
        bytes_vars: &mut bvars,
        bytes_var_local_slots: &[99],
        patterns: &patterns,
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &[],
        assoc_maps: &mut [],
        pending_signals_ptr: pending.as_ptr(),
        scope_epoch: &epoch,
    };
    assert_eq!(
        invoke_osr_ext(&*compiled, &mut env).exit,
        JitExitCode::DeoptRuntimeError
    );

    // 3. Out-of-bounds initial bytes slice handle in `local_slots`.
    let mut bad_handle_slots = [0u64, 999_999u64];
    let mut env = OsrRuntimeEnv {
        local_slots: &mut bad_handle_slots,
        literals: &lits,
        bytes_vars: &mut bvars,
        bytes_var_local_slots: &[1],
        patterns: &patterns,
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &[],
        assoc_maps: &mut [],
        pending_signals_ptr: pending.as_ptr(),
        scope_epoch: &epoch,
    };
    assert_eq!(
        invoke_osr_ext(&*compiled, &mut env).exit,
        JitExitCode::DeoptRuntimeError
    );

    // 4. Null and misaligned `pending_signals_ptr`.
    let mut slots = [0u64, 1u64];
    for bad_ptr in [
        std::ptr::null(),
        pending.as_ptr().cast::<u8>().wrapping_add(1).cast::<u64>(),
    ] {
        let mut env = OsrRuntimeEnv {
            local_slots: &mut slots,
            literals: &lits,
            bytes_vars: &mut bvars,
            bytes_var_local_slots: &[1],
            patterns: &patterns,
            glob_matcher: None,
            nocase: false,
            strip_nuls: false,
            arrays: &[],
            assoc_maps: &mut [],
            pending_signals_ptr: bad_ptr,
            scope_epoch: &epoch,
        };
        assert_eq!(
            invoke_osr_ext(&*compiled, &mut env).exit,
            JitExitCode::DeoptRuntimeError
        );
    }

    // 5. Missing required literals or patterns.
    let mut env = OsrRuntimeEnv {
        local_slots: &mut slots,
        literals: &[],
        bytes_vars: &mut bvars,
        bytes_var_local_slots: &[1],
        patterns: &patterns,
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &[],
        assoc_maps: &mut [],
        pending_signals_ptr: pending.as_ptr(),
        scope_epoch: &epoch,
    };
    assert_eq!(
        invoke_osr_ext(&*compiled, &mut env).exit,
        JitExitCode::DeoptRuntimeError
    );

    let mut env = OsrRuntimeEnv {
        local_slots: &mut slots,
        literals: &lits,
        bytes_vars: &mut bvars,
        bytes_var_local_slots: &[1],
        patterns: &[],
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &[],
        assoc_maps: &mut [],
        pending_signals_ptr: pending.as_ptr(),
        scope_epoch: &epoch,
    };
    assert_eq!(
        invoke_osr_ext(&*compiled, &mut env).exit,
        JitExitCode::DeoptRuntimeError
    );

    // 6. Legacy `invoke_osr` rejects undersized slots, null signal ptr, and OOB pattern slots.
    let mut bslots = [SmallBytes::from("abc")];
    assert_eq!(
        invoke_osr(
            &*compiled,
            &mut [0u64; 1],
            &mut bslots,
            &patterns,
            pending.as_ptr(),
            &epoch,
        )
        .exit,
        JitExitCode::DeoptRuntimeError
    );
    assert_eq!(
        invoke_osr(
            &*compiled,
            &mut [0u64, 0u64],
            &mut bslots,
            &patterns,
            std::ptr::null(),
            &epoch,
        )
        .exit,
        JitExitCode::DeoptRuntimeError
    );
    let bad_pats = [OsrPatternSlot {
        pattern: CompiledPattern::Literal(SmallBytes::from("a")),
        slot_a: 5,
        slot_b: 0,
    }];
    assert_eq!(
        invoke_osr(
            &*compiled,
            &mut [0u64, 0u64],
            &mut bslots,
            &bad_pats,
            pending.as_ptr(),
            &epoch,
        )
        .exit,
        JitExitCode::DeoptRuntimeError
    );

    // 7. Valid environment succeeds cleanly.
    let mut valid_slots = [0u64, 1u64];
    let mut env = OsrRuntimeEnv {
        local_slots: &mut valid_slots,
        literals: &lits,
        bytes_vars: &mut bvars,
        bytes_var_local_slots: &[1],
        patterns: &patterns,
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &[],
        assoc_maps: &mut [],
        pending_signals_ptr: pending.as_ptr(),
        scope_epoch: &epoch,
    };
    assert_eq!(
        invoke_osr_ext(&*compiled, &mut env).exit,
        JitExitCode::Completed
    );
}
