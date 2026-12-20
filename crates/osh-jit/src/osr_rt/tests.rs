use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use crate::mir::CompiledPattern;
#[cfg(not(miri))]
use crate::mir::{
    CmpOp, DeoptPoint, LocalSlotMeta, MirBuilder, MirFuncId, MirTy, TrimSide, optimize_mir,
};
use osh_core::SmallBytes;
#[cfg(not(miri))]
use osh_core::{DialectId, Interner, SourceId, Span};
use rustc_hash::FxHashMap;

use super::*;
use crate::osr_rt::helpers::{
    osh_rt_array_get, osh_rt_assoc_exists, osh_rt_assoc_get, osh_rt_assoc_set, osh_rt_bytes_concat,
    osh_rt_bytes_copy, osh_rt_bytes_eq, osh_rt_int_to_bytes, osh_rt_pattern_match,
    osh_rt_trim_fast, osh_rt_trim_lit_prefix, osh_rt_trim_lit_suffix,
};
#[cfg(not(miri))]
use crate::{ForgeJitBackend, JitOptTier};

#[cfg(not(miri))]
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
        &compiled,
        &mut local_slots,
        &mut bytes_slots,
        &patterns,
        &pending,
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

#[cfg(not(miri))]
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
    let mut assoc_maps = vec![Arc::new(FxHashMap::default())];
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
        owned_arrays: &mut [],
        assoc_maps: &mut assoc_maps,
        pending_signals: &pending,
        scope_epoch: &epoch,
    };

    let outcome = invoke_osr_ext(&compiled, &mut env);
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

#[cfg(not(miri))]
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
    let mut bvars = [SmallBytes::from("x")];
    let call = |slots: &mut [u64],
                literals: &[SmallBytes],
                bvars: &mut [SmallBytes],
                bytes_var_local_slots: &[u16],
                pats: &[OsrPatternSlot]| {
        let mut env = OsrRuntimeEnv {
            local_slots: slots,
            literals,
            bytes_vars: bvars,
            bytes_var_local_slots,
            patterns: pats,
            glob_matcher: None,
            nocase: false,
            strip_nuls: false,
            arrays: &[],
            owned_arrays: &mut [],
            assoc_maps: &mut [],
            pending_signals: &pending,
            scope_epoch: &epoch,
        };
        invoke_osr_ext(&compiled, &mut env).exit
    };

    // 1. Undersized `local_slots` returns DeoptRuntimeError instead of OOB access.
    assert_eq!(
        call(&mut [0u64; 1], &lits, &mut bvars, &[1], &patterns),
        JitExitCode::DeoptRuntimeError
    );
    // 2. Out-of-bounds `bytes_var_local_slots` index.
    assert_eq!(
        call(&mut [0u64, 1u64], &lits, &mut bvars, &[99], &patterns),
        JitExitCode::DeoptRuntimeError
    );
    // 3. Out-of-bounds initial bytes slice handle in `local_slots`.
    assert_eq!(
        call(&mut [0u64, 999_999u64], &lits, &mut bvars, &[1], &patterns),
        JitExitCode::DeoptRuntimeError
    );
    // 4. Missing required literals or patterns.
    assert_eq!(
        call(&mut [0u64, 1u64], &[], &mut bvars, &[1], &patterns),
        JitExitCode::DeoptRuntimeError
    );
    assert_eq!(
        call(&mut [0u64, 1u64], &lits, &mut bvars, &[1], &[]),
        JitExitCode::DeoptRuntimeError
    );

    // 6. Legacy `invoke_osr` rejects undersized slots and OOB pattern slots.
    let mut bslots = [SmallBytes::from("abc")];
    assert_eq!(
        invoke_osr(
            &compiled,
            &mut [0u64; 1],
            &mut bslots,
            &patterns,
            &pending,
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
            &compiled,
            &mut [0u64, 0u64],
            &mut bslots,
            &bad_pats,
            &pending,
            &epoch,
        )
        .exit,
        JitExitCode::DeoptRuntimeError
    );

    // 7. Valid environment succeeds cleanly.
    assert_eq!(
        call(&mut [0u64, 1u64], &lits, &mut bvars, &[1], &patterns),
        JitExitCode::Completed
    );
}

struct MockOsrEntry {
    req_slots: usize,
    req_lits: usize,
    req_pats: usize,
    bytes_slots: Vec<u16>,
    body: fn(&mut JitExecCtx) -> JitExitCode,
}

impl MockOsrEntry {
    fn invoke_ext(&self, env: &mut OsrRuntimeEnv<'_>) -> OsrOutcome {
        let mut scratch = OsrScratch::default();
        super::scratch::invoke_osr_ext_raw(
            self.req_slots,
            self.req_lits,
            self.req_pats,
            &self.bytes_slots,
            false,
            env,
            &[],
            &mut scratch,
            self.body,
        )
    }

    fn invoke_legacy(
        &self,
        local_slots: &mut [u64],
        bytes_slots: &mut [SmallBytes],
        patterns: &[OsrPatternSlot],
        pending_signals: &AtomicU64,
        scope_epoch: &u64,
    ) -> OsrOutcome {
        super::invoke_osr_raw(
            self.req_slots,
            self.req_lits,
            self.req_pats,
            &self.bytes_slots,
            local_slots,
            bytes_slots,
            patterns,
            pending_signals,
            scope_epoch,
            self.body,
        )
    }
}

#[test]
fn pure_memory_extern_c_helpers_roundtrip_and_bounds_under_miri() {
    fn run_helpers(ctx: &mut JitExecCtx) -> JitExitCode {
        let p = ptr::from_mut(ctx);
        // Literal 0: "foo_payload_longer_than_22_bytes_bar", Literal 1: "x", Literal 2: "k\0ey"
        // Pattern 0: Literal("foo_"), Pattern 1: Literal("_bar"), Pattern 2: Literal("longer_pat")
        let trimmed_pre = osh_rt_trim_lit_prefix(p, 0, 0);
        let trimmed_both = osh_rt_trim_lit_suffix(p, trimmed_pre, 1);
        // B2 regression: short input "x" trimmed against longer literal pattern must not underflow.
        assert_eq!(osh_rt_trim_fast(p, 1, 2, 0, 0), 1);
        assert_eq!(osh_rt_trim_fast(p, 1, 2, 1, 0), 1);
        let trimmed_fast = osh_rt_trim_fast(p, 0, 0, 0, 0);
        assert_eq!(osh_rt_bytes_eq(p, trimmed_pre, trimmed_fast), 1);
        assert_eq!(osh_rt_bytes_eq(p, trimmed_pre, 1), 0);
        // Out-of-bounds and negative handles never panic.
        assert_eq!(osh_rt_bytes_eq(p, -1, 999), 0);
        assert_eq!(osh_rt_pattern_match(p, 0, 3), 1);
        assert_eq!(osh_rt_pattern_match(p, -5, 0), 0);

        // Exercise scratch-slot wraparound (> SCRATCH_CAP = 32) and 1-based / negative / OOB array reads.
        let mut last_elem = 0i64;
        for i in 0..40 {
            last_elem = osh_rt_array_get(p, 0, (i % 2) + 1, 1);
        }
        let neg_elem = osh_rt_array_get(p, 0, -1, 1);
        assert_eq!(osh_rt_bytes_eq(p, last_elem, neg_elem), 1);
        let _oob_arr = osh_rt_array_get(p, 99, 0, 0);
        let _oob_idx = osh_rt_array_get(p, 0, 99, 0);

        // Assoc set (with strip_nuls) + exists + get (Owned origin) + trim on Owned + bytes_copy.
        assert_eq!(osh_rt_assoc_exists(p, 0, 3), 0);
        assert_eq!(osh_rt_assoc_exists(p, 99, 3), 0);
        assert_eq!(osh_rt_assoc_exists(p, 0, -1), 0);
        osh_rt_assoc_set(p, 0, 2, trimmed_both);
        assert_eq!(osh_rt_assoc_exists(p, 0, 3), 1);
        let got_owned = osh_rt_assoc_get(p, 0, 3); // Literal 3 is "key" (NUL stripped)
        assert_eq!(osh_rt_bytes_eq(p, got_owned, trimmed_both), 1);
        let copied = osh_rt_bytes_copy(p, got_owned, 0);
        assert_eq!(osh_rt_bytes_eq(p, copied, trimmed_both), 1);
        // Trim an Owned slice to exercise the Owned branch of `write_trimmed`.
        let owned_trimmed = osh_rt_trim_fast(p, copied, 4, 0, 0);
        // Integer stringification + concatenation produce fresh Owned scratch slices.
        let min_a = osh_rt_int_to_bytes(p, i64::MIN);
        let min_b = osh_rt_int_to_bytes(p, i64::MIN);
        assert_ne!(min_a, min_b);
        assert_eq!(osh_rt_bytes_eq(p, min_a, min_b), 1);
        let cat_a = osh_rt_bytes_concat(p, 1, min_a);
        let cat_b = osh_rt_bytes_concat(p, 1, min_b);
        assert_eq!(osh_rt_bytes_eq(p, cat_a, cat_b), 1);
        assert_eq!(osh_rt_bytes_eq(p, cat_a, min_a), 0);
        // Self-concatenation stays valid even when the result recycles an operand slot.
        let mut acc = osh_rt_int_to_bytes(p, 1);
        for _ in 0..40 {
            acc = osh_rt_bytes_concat(p, acc, 1);
        }
        assert_eq!(osh_rt_bytes_eq(p, acc, acc), 1);
        let _oob_cat = osh_rt_bytes_concat(p, -1, 99_999);
        // SAFETY: `local_slots_ptr` has 1 slot validated by `invoke_osr_ext`.
        unsafe {
            *ctx.local_slots_ptr = owned_trimmed as u64;
        }
        JitExitCode::Completed
    }

    let entry = MockOsrEntry {
        req_slots: 1,
        req_lits: 4,
        req_pats: 5,
        bytes_slots: vec![0],
        body: run_helpers,
    };
    let lits = [
        SmallBytes::from("foo_payload_longer_than_22_bytes_bar"),
        SmallBytes::from("x"),
        SmallBytes::from(b"k\0ey".as_slice()),
        SmallBytes::from("key"),
    ];
    let lit_pat = |s: &str| OsrPatternSlot {
        pattern: CompiledPattern::Literal(SmallBytes::from(s)),
        slot_a: 0,
        slot_b: 0,
    };
    let pats = [
        lit_pat("foo_"),
        lit_pat("_bar"),
        lit_pat("longer_pat"),
        OsrPatternSlot {
            pattern: CompiledPattern::SuffixWildcard {
                prefix: SmallBytes::from("foo_"),
            },
            slot_a: 0,
            slot_b: 0,
        },
        lit_pat("payload_"),
    ];
    let arr = [SmallBytes::from("first"), SmallBytes::from("second")];
    let arrays: [&[SmallBytes]; 1] = [&arr];
    let mut assoc_maps = vec![Arc::new(FxHashMap::default())];
    let mut local_slots = [4u64];
    let mut bytes_vars = [SmallBytes::from("init")];
    let pending = AtomicU64::new(0);
    let epoch = 0u64;

    let mut env = OsrRuntimeEnv {
        local_slots: &mut local_slots,
        literals: &lits,
        bytes_vars: &mut bytes_vars,
        bytes_var_local_slots: &[0],
        patterns: &pats,
        glob_matcher: None,
        nocase: false,
        strip_nuls: true,
        arrays: &arrays,
        owned_arrays: &mut [],
        assoc_maps: &mut assoc_maps,
        pending_signals: &pending,
        scope_epoch: &epoch,
    };

    let outcome = entry.invoke_ext(&mut env);
    assert_eq!(outcome.exit, JitExitCode::Completed);
    assert_eq!(bytes_vars[0].as_bytes(), b"longer_than_22_bytes");
    assert_eq!(
        assoc_maps[0]
            .get(&SmallBytes::from("key"))
            .map(SmallBytes::as_bytes),
        Some(b"payload_longer_than_22_bytes".as_slice())
    );
}

#[test]
fn pure_memory_legacy_invoke_osr_trim_under_miri() {
    fn run_legacy(ctx: &mut JitExecCtx) -> JitExitCode {
        let p = ptr::from_mut(ctx);
        let h1 = osh_rt_trim_lit_prefix(p, 0, 0);
        let h2 = osh_rt_trim_lit_suffix(p, h1, 1);
        // SAFETY: `local_slots_ptr` has 1 slot validated by `invoke_osr`.
        unsafe {
            *ctx.local_slots_ptr = h2 as u64;
        }
        JitExitCode::Completed
    }

    let entry = MockOsrEntry {
        req_slots: 1,
        req_lits: 1,
        req_pats: 2,
        bytes_slots: vec![0],
        body: run_legacy,
    };
    let mut local_slots = [0u64];
    let mut bslots = vec![
        SmallBytes::from("pre_middle_payload_over_22_bytes_suf"),
        SmallBytes::empty(),
        SmallBytes::empty(),
        SmallBytes::empty(),
        SmallBytes::empty(),
    ];
    let pats = [
        OsrPatternSlot {
            pattern: CompiledPattern::Literal(SmallBytes::from("pre_")),
            slot_a: 1,
            slot_b: 2,
        },
        OsrPatternSlot {
            pattern: CompiledPattern::Literal(SmallBytes::from("_suf")),
            slot_a: 3,
            slot_b: 4,
        },
    ];
    let pending = AtomicU64::new(0);
    let epoch = 0u64;

    let outcome = entry.invoke_legacy(&mut local_slots, &mut bslots, &pats, &pending, &epoch);
    assert_eq!(outcome.exit, JitExitCode::Completed);
    let out_slot = local_slots[0] as usize;
    assert_eq!(bslots[out_slot].as_bytes(), b"middle_payload_over_22_bytes");
    assert!(bslots[0].shares_backing(&bslots[out_slot]));
}

#[test]
fn pure_memory_inline_owned_slots_no_aliasing_ub_under_miri() {
    fn run_inline_slots(ctx: &mut JitExecCtx) -> JitExitCode {
        let p = ptr::from_mut(ctx);
        // Inline `SmallBytes` (<= 22 bytes) stored directly inside `owned_slots`:
        // Literal 0 = "ab", Literal 1 = "cd", Pattern 0 = "ab", Pattern 1 = "cd".
        osh_rt_assoc_set(p, 0, 0, 2); // key="ab", val="ab12cd" (inline)
        let slot_a = osh_rt_assoc_get(p, 0, 0);
        let slot_b = osh_rt_int_to_bytes(p, 1234);
        let slot_c = osh_rt_bytes_concat(p, slot_b, 1); // "1234cd" (inline)
        // Mutate additional sibling owned slots before re-reading `slot_a`, `slot_b`, `slot_c`.
        let slot_d = osh_rt_int_to_bytes(p, i64::MIN); // 20 bytes (inline)
        let slot_e = osh_rt_bytes_concat(p, slot_d, 0); // 22 bytes (at INLINE_CAP)
        let slot_f = osh_rt_assoc_get(p, 0, 0);
        assert_eq!(osh_rt_bytes_eq(p, slot_a, slot_f), 1);
        let trimmed_p = osh_rt_trim_lit_prefix(p, slot_a, 0); // "12cd" (inline)
        let trimmed_s = osh_rt_trim_lit_suffix(p, trimmed_p, 1); // "12" (inline)
        let copied_a = osh_rt_bytes_copy(p, slot_a, 0);
        let trimmed_fast = osh_rt_trim_fast(p, copied_a, 0, 0, 0); // "12cd"
        assert_eq!(osh_rt_bytes_eq(p, trimmed_p, trimmed_fast), 1);
        let final_cat = osh_rt_bytes_concat(p, trimmed_s, slot_c); // "121234cd"
        assert_eq!(osh_rt_bytes_eq(p, slot_e, slot_e), 1);
        // SAFETY: `local_slots_ptr` has 1 slot validated by `invoke_osr_ext`.
        unsafe {
            *ctx.local_slots_ptr = final_cat as u64;
        }
        JitExitCode::Completed
    }
    let lit_pat = |s: &str| OsrPatternSlot {
        pattern: CompiledPattern::Literal(SmallBytes::from(s)),
        slot_a: 0,
        slot_b: 0,
    };
    let entry = MockOsrEntry {
        req_slots: 1,
        req_lits: 3,
        req_pats: 2,
        bytes_slots: vec![0],
        body: run_inline_slots,
    };
    let lits = [
        SmallBytes::from("ab"),
        SmallBytes::from("cd"),
        SmallBytes::from("ab12cd"),
    ];
    let pats = [lit_pat("ab"), lit_pat("cd")];
    let mut assoc_maps = vec![Arc::new(FxHashMap::default())];
    let mut local_slots = [3u64];
    let mut bytes_vars = [SmallBytes::empty()];
    let (pending, epoch) = (AtomicU64::new(0), 0u64);
    let mut env = OsrRuntimeEnv {
        local_slots: &mut local_slots,
        literals: &lits,
        bytes_vars: &mut bytes_vars,
        bytes_var_local_slots: &[0],
        patterns: &pats,
        glob_matcher: None,
        nocase: false,
        strip_nuls: false,
        arrays: &[],
        owned_arrays: &mut [],
        assoc_maps: &mut assoc_maps,
        pending_signals: &pending,
        scope_epoch: &epoch,
    };
    assert_eq!(entry.invoke_ext(&mut env).exit, JitExitCode::Completed);
    assert_eq!(bytes_vars[0].as_bytes(), b"121234cd");
}
