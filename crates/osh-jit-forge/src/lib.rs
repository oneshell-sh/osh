//! Layer 3B Tier-2 native JIT backend (`osh-jit-forge`) over `0xtlt/forge`.
//!
//! This crate is one of the two audited `unsafe` boundary crates in `osh` (alongside
//! `osh-sys`): it lowers verified [`osh_mir::MirFunction`] CFGs into `forge-ir`, runs
//! `forge-opt` and host machine-code emission (`forge-x86_64` / `forge-aarch64`), and
//! loads code into W^X `mmap` slabs ([`JitSlab`]).
//!
//! # Examples
//!
//! ```
//! use std::sync::atomic::AtomicU64;
//! use osh_core::{DialectId, SourceId, Span};
//! use osh_jit_forge::{
//!     ForgeJitBackend, JitBackend, JitExitCode, JitOptTier, OsrRuntimeEnv, invoke_osr_ext,
//! };
//! use osh_mir::{MirBuilder, MirFuncId};
//!
//! let span = Span::new(SourceId(0), 0, 1);
//! let mut b = MirBuilder::new(None, DialectId::Zsh);
//! let entry = b.create_block();
//! b.switch_to_block(entry);
//! let seven = b.const_int(7, span);
//! let status = b.int_to_status(seven, span);
//! b.ret(status);
//! let mir = b.build_verified().expect("valid MIR");
//!
//! let mut backend = ForgeJitBackend::new().expect("supported host ISA");
//! let compiled = backend
//!     .compile_function(MirFuncId(0), &mir, JitOptTier::Optimizing)
//!     .expect("JIT compile");
//! let pending = AtomicU64::new(0);
//! let epoch = 0u64;
//! let mut env = OsrRuntimeEnv {
//!     local_slots: &mut [],
//!     literals: &[],
//!     bytes_vars: &mut [],
//!     bytes_var_local_slots: &[],
//!     patterns: &[],
//!     glob_matcher: None,
//!     nocase: false,
//!     strip_nuls: false,
//!     arrays: &[],
//!     owned_arrays: &mut [],
//!     assoc_maps: &mut [],
//!     pending_signals: &pending,
//!     scope_epoch: &epoch,
//! };
//! let outcome = invoke_osr_ext(&*compiled, &mut env);
//! assert_eq!(outcome.exit, JitExitCode::Completed);
//! assert_eq!(outcome.last_status, 0);
//! assert!(compiled.code_bytes() > 0);
//! ```

pub mod abi;
pub mod arena;
pub mod backend;
mod div_magic;
pub mod lower;
mod lower_ext;
mod lower_switch;
mod osr_ops;
pub mod osr_rt;
pub mod slab;

/// `true` when `osh-jit-forge` was compiled with the optional `opt-o2` (`forge-opt`) feature.
pub const OPT_O2_ENABLED: bool = cfg!(feature = "opt-o2");

pub use abi::{
    CompiledJitEntry, JitBackend, JitCompileError, JitExecCtx, JitExitCode, JitOptTier,
    RT_ARRAY_COMMIT_SYMBOL, RT_ARRAY_GET_INT_SYMBOL, RT_ARRAY_GET_SYMBOL, RT_ARRAY_SET_SYMBOL,
    RT_ASSOC_EXISTS_SYMBOL, RT_ASSOC_GET_SYMBOL, RT_ASSOC_SET_SYMBOL, RT_BYTES_CONCAT_SYMBOL,
    RT_BYTES_COPY_SYMBOL, RT_BYTES_EQ_SYMBOL, RT_INT_TO_BYTES_SYMBOL, RT_PATTERN_MATCH_SYMBOL,
    RT_TRIM_FAST_SYMBOL, RT_TRIM_LIT_PREFIX_SYMBOL, RT_TRIM_LIT_SUFFIX_SYMBOL, RuntimeHelpers,
};
pub use arena::{
    ArenaObserver, ArenaTraceEvent, DEFAULT_JIT_CODE_BUDGET_BYTES, MAX_JIT_CODE_BYTES,
};
pub use backend::ForgeJitBackend;
pub use lower::lower_mir_to_forge;
pub use osr_rt::{
    OsrArray, OsrGlobMatcher, OsrOutcome, OsrPatternSlot, OsrRuntimeEnv, OsrScratch,
    default_runtime_helpers, invoke_osr, invoke_osr_ext, invoke_osr_ext_with_scratch,
    is_fast_trim_pattern,
};
pub use slab::JitSlab;

#[cfg(all(test, not(miri)))]
mod abi_guard_tests;
#[cfg(all(test, not(miri)))]
mod determinism_tests;

#[cfg(all(test, not(miri)))]
mod tests {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};

    use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
    use osh_mir::{
        CmpOp, CompiledPattern, DeoptPoint, LocalSlotMeta, MirBuilder, MirFuncId, MirFunction,
        MirTy, TrimSide,
    };

    use super::*;

    fn test_span() -> Span {
        Span::new(SourceId(0), 0, 1)
    }
    fn build_counting_loop(limit: i64) -> MirFunction {
        let mut interner = Interner::new();
        let fn_name = interner.intern_str("count_10k");
        let sym_out = interner.intern_str("out");
        let span = test_span();
        let mut b = MirBuilder::new(Some(fn_name), DialectId::Zsh);
        let slot_out = b.add_local(LocalSlotMeta {
            name: sym_out,
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let slot_check = b.add_local(LocalSlotMeta {
            name: interner.intern_str("check"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });

        let entry = b.create_block();
        let header = b.create_loop_header();
        let body = b.create_block();
        let exit = b.create_block();

        let i_param = b.add_block_param(header, MirTy::Int64);
        let final_i = b.add_block_param(exit, MirTy::Int64);

        let deopt0 = b.add_deopt_point(DeoptPoint {
            tier1_pc: 10,
            live_mappings: Default::default(),
        });
        let deopt1 = b.add_deopt_point(DeoptPoint {
            tier1_pc: 20,
            live_mappings: [(0, i_param)].into_iter().collect(),
        });

        b.switch_to_block(entry);
        let zero = b.const_int(0, span);
        let one = b.const_int(1, span);
        let bound = b.const_int(limit, span);
        b.jump(header, vec![zero]);

        b.switch_to_block(header);
        b.safepoint(deopt0, span);
        let cond = b.icmp(CmpOp::Lt, i_param, bound, span);
        b.branch(cond, body, vec![], exit, vec![i_param]);

        b.switch_to_block(body);
        let next_i = b.iadd(i_param, one, span);
        b.loop_backedge_tick(0, deopt1, span);
        b.jump(header, vec![next_i]);

        b.switch_to_block(exit);
        b.store_local_int(slot_out, final_i, span);
        let three = b.const_int(3, span);
        let scaled = b.imul(final_i, three, span);
        let adjusted = b.isub(scaled, bound, span);
        let _unused_float = b.const_float(2.5, span);
        b.store_local_int(slot_check, adjusted, span);
        let status = b.int_to_status(final_i, span);
        b.ret(status);

        b.build_verified().expect("valid counting loop MIR")
    }

    #[test]
    fn traits_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<JitSlab>();
        assert_send_sync::<ForgeJitBackend>();
        assert_send_sync::<RuntimeHelpers>();
    }

    #[test]
    fn arith_loop_10k_runs_under_fast_osr_and_optimizing() {
        let mir = build_counting_loop(10_000);
        let mut backend = ForgeJitBackend::new().expect("host ISA");

        for tier in [JitOptTier::FastOsr, JitOptTier::Optimizing] {
            let entry = backend
                .compile_function(MirFuncId(1), &mir, tier)
                .expect("compile loop");
            assert!(entry.code_bytes() > 0);

            let pending = AtomicU64::new(0);
            let epoch = 1u64;
            let mut slots = [0u64; 2];
            let mut ctx = JitExecCtx {
                pending_signals_ptr: pending.as_ptr(),
                scope_epoch_ptr: &raw const epoch,
                local_slots_ptr: slots.as_mut_ptr(),
                last_status: -1,
                ..JitExecCtx::default()
            };

            // SAFETY: `ctx` supplies valid aligned pointers for the 2 local slots, `pending`, and `epoch`.
            let exit = unsafe { entry.invoke(&mut ctx) };
            assert_eq!(exit, JitExitCode::Completed, "tier={tier:?}");
            assert_eq!(slots[0], 10_000, "tier={tier:?}");
            assert_eq!(slots[1], 20_000, "tier={tier:?}");
            assert_eq!(ctx.last_status, 0, "tier={tier:?}");
        }
    }

    fn empty_deopt(pc: u32) -> DeoptPoint {
        DeoptPoint {
            tier1_pc: pc,
            live_mappings: Default::default(),
        }
    }

    #[test]
    fn pending_signal_triggers_deopt_with_exact_deopt_id() {
        let span = test_span();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        let _d0 = b.add_deopt_point(empty_deopt(1));
        let _d1 = b.add_deopt_point(empty_deopt(2));
        let d2 = b.add_deopt_point(empty_deopt(3));
        assert_eq!(d2.0, 2);

        b.switch_to_block(entry);
        b.safepoint(d2, span);
        let one = b.const_int(1, span);
        let status = b.int_to_status(one, span);
        b.ret(status);

        let mir = b.build_verified().expect("valid safepoint MIR");
        let mut backend = ForgeJitBackend::new().expect("host ISA");
        let compiled = backend
            .compile_function(MirFuncId(2), &mir, JitOptTier::Optimizing)
            .expect("compile safepoint");

        let pending = AtomicU64::new(1 << 2); // e.g., SIGINT bit set
        let mut ctx = JitExecCtx {
            pending_signals_ptr: pending.as_ptr(),
            deopt_id: u32::MAX,
            ..JitExecCtx::default()
        };

        // SAFETY: `mir` only dereferences `pending_signals_ptr`, which points to live `pending`.
        let exit = unsafe { compiled.invoke(&mut ctx) };
        assert_eq!(exit, JitExitCode::DeoptSignalPending);
        assert_eq!(ctx.deopt_id, 2);
        assert_eq!(pending.load(Ordering::Relaxed), 1 << 2);
    }

    #[test]
    fn mismatched_scope_epoch_triggers_deopt_with_exact_deopt_id() {
        let span = test_span();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        let _d0 = b.add_deopt_point(empty_deopt(10));
        let d1 = b.add_deopt_point(empty_deopt(42));
        assert_eq!(d1.0, 1);

        b.switch_to_block(entry);
        let expected_epoch = b.const_int(7, span);
        b.guard_epoch(expected_epoch, d1, span);
        let one = b.const_int(1, span);
        let status = b.int_to_status(one, span);
        b.ret(status);

        let mir = b.build_verified().expect("valid guard_epoch MIR");
        let mut backend = ForgeJitBackend::new().expect("host ISA");
        let compiled = backend
            .compile_function(MirFuncId(3), &mir, JitOptTier::Optimizing)
            .expect("compile guard_epoch");

        // Matching epoch succeeds.
        let matching_epoch = 7u64;
        let mut ctx = JitExecCtx {
            scope_epoch_ptr: &raw const matching_epoch,
            last_status: -1,
            ..JitExecCtx::default()
        };
        // SAFETY: `mir` only dereferences `scope_epoch_ptr`, which points to live `matching_epoch`.
        assert_eq!(unsafe { compiled.invoke(&mut ctx) }, JitExitCode::Completed);
        assert_eq!(ctx.last_status, 0);

        // Stale/changed epoch triggers DeoptScopeEpochChanged with deopt_id == 1.
        let changed_epoch = 8u64;
        let mut ctx = JitExecCtx {
            scope_epoch_ptr: &raw const changed_epoch,
            deopt_id: 99,
            ..JitExecCtx::default()
        };
        assert_eq!(
            // SAFETY: `mir` only dereferences `scope_epoch_ptr`, which points to live `changed_epoch`.
            unsafe { compiled.invoke(&mut ctx) },
            JitExitCode::DeoptScopeEpochChanged
        );
        assert_eq!(ctx.deopt_id, 1);
    }

    #[test]
    fn idiv_guards_div_by_zero_and_signed_min_overflow() {
        let mut interner = Interner::new();
        let span = test_span();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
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
        let lhs = b.load_local_int(slot_lhs, span);
        let rhs = b.load_local_int(slot_rhs, span);
        let q = b.idiv(lhs, rhs, span);
        b.store_local_int(slot_out, q, span);
        let status = b.int_to_status(q, span);
        b.ret(status);

        let mir = b.build_verified().expect("valid idiv MIR");
        let mut backend = ForgeJitBackend::new().expect("host ISA");
        let compiled = backend
            .compile_function(MirFuncId(4), &mir, JitOptTier::Optimizing)
            .expect("compile idiv");

        // Normal division: 42 / 6 = 7 (non-zero => shell status 0).
        let mut slots = [42u64, 6u64, 0u64];
        let mut ctx = JitExecCtx {
            local_slots_ptr: slots.as_mut_ptr(),
            last_status: -1,
            ..JitExecCtx::default()
        };
        // SAFETY: `slots` has all 3 local slots required by `compiled`.
        assert_eq!(unsafe { compiled.invoke(&mut ctx) }, JitExitCode::Completed);
        assert_eq!(slots[2] as i64, 7);
        assert_eq!(ctx.last_status, 0);

        // Division yielding 0: 3 / 5 = 0 (zero => shell status 1).
        let mut slots = [3u64, 5u64, 99u64];
        let mut ctx = JitExecCtx {
            local_slots_ptr: slots.as_mut_ptr(),
            last_status: -1,
            ..JitExecCtx::default()
        };
        // SAFETY: `slots` has all 3 local slots required by `compiled`.
        assert_eq!(unsafe { compiled.invoke(&mut ctx) }, JitExitCode::Completed);
        assert_eq!(slots[2] as i64, 0);
        assert_eq!(ctx.last_status, 1);

        // Division by zero deopts with DeoptRuntimeError instead of raising SIGFPE.
        let mut slots = [42u64, 0u64, 0u64];
        let mut ctx = JitExecCtx {
            local_slots_ptr: slots.as_mut_ptr(),
            ..JitExecCtx::default()
        };
        assert_eq!(
            // SAFETY: `slots` has all 3 local slots required by `compiled`.
            unsafe { compiled.invoke(&mut ctx) },
            JitExitCode::DeoptRuntimeError
        );

        // Signed overflow i64::MIN / -1 deopts with DeoptIntOverflow instead of SIGFPE.
        let mut slots = [i64::MIN as u64, (-1i64) as u64, 0u64];
        let mut ctx = JitExecCtx {
            local_slots_ptr: slots.as_mut_ptr(),
            ..JitExecCtx::default()
        };
        assert_eq!(
            // SAFETY: `slots` has all 3 local slots required by `compiled`.
            unsafe { compiled.invoke(&mut ctx) },
            JitExitCode::DeoptIntOverflow
        );
    }

    #[repr(C)]
    struct TrimHarnessState {
        inputs: Vec<SmallBytes>,
        patterns: Vec<SmallBytes>,
        calls: u64,
        total_trimmed_bytes: u64,
        last_output: SmallBytes,
    }

    extern "C" fn test_rt_trim_fast(
        ctx_ptr: *mut JitExecCtx,
        src_val: i64,
        pat_idx: i64,
        side: i64,
        _longest: i64,
    ) -> i64 {
        // SAFETY: Test harness passes a valid `JitExecCtx` whose `state_ptr` points to a
        // uniquely borrowed `TrimHarnessState` for the duration of the JIT call.
        let state = unsafe {
            let ctx = &*ctx_ptr;
            &mut *ctx.state_ptr.cast::<TrimHarnessState>()
        };
        let src = &state.inputs[src_val as usize];
        let pat = &state.patterns[pat_idx as usize];
        let trimmed = if side == 0 {
            src.strip_prefix_bytes(pat.as_bytes())
                .unwrap_or_else(|| src.clone())
        } else {
            let bytes = src.as_bytes();
            let stripped = bytes.strip_suffix(pat.as_bytes()).unwrap_or(bytes);
            SmallBytes::from(stripped)
        };
        state.calls += 1;
        state.total_trimmed_bytes += trimmed.as_bytes().len() as u64;
        state.last_output = trimmed;
        // Return the same source literal index so subsequent iterations keep trimming it.
        src_val
    }

    #[test]
    fn trim_fast_5k_loop_invokes_rust_runtime_helper() {
        let mut interner = Interner::new();
        let span = test_span();
        let mut b = MirBuilder::new(Some(interner.intern_str("trim_5k")), DialectId::Zsh);
        let slot_last = b.add_local(LocalSlotMeta {
            name: interner.intern_str("last_bytes"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let lit_idx = b.add_literal("foo_payload_value");
        let pat_idx = b.add_pattern(CompiledPattern::SuffixWildcard {
            prefix: SmallBytes::from("foo_"),
        });

        let entry = b.create_block();
        let header = b.create_loop_header();
        let body = b.create_block();
        let exit = b.create_block();

        let i_param = b.add_block_param(header, MirTy::Int64);
        let cur_bytes = b.add_block_param(header, MirTy::Bytes);
        let final_bytes = b.add_block_param(exit, MirTy::Bytes);

        let deopt0 = b.add_deopt_point(empty_deopt(1));

        b.switch_to_block(entry);
        let zero = b.const_int(0, span);
        let one = b.const_int(1, span);
        let limit = b.const_int(5_000, span);
        let raw = b.const_bytes(lit_idx, span);
        b.jump(header, vec![zero, raw]);

        b.switch_to_block(header);
        b.safepoint(deopt0, span);
        let cond = b.icmp(CmpOp::Lt, i_param, limit, span);
        b.branch(cond, body, vec![], exit, vec![cur_bytes]);

        b.switch_to_block(body);
        let trimmed = b.trim_fast(cur_bytes, pat_idx, TrimSide::Prefix, false, span);
        let next_i = b.iadd(i_param, one, span);
        b.jump(header, vec![next_i, trimmed]);

        b.switch_to_block(exit);
        b.store_local_bytes(slot_last, final_bytes, span);
        let status = b.int_to_status(one, span);
        b.ret(status);

        let mir = b.build_verified().expect("valid trim loop MIR");
        // SAFETY: `test_rt_trim_fast` matches the 5-arg `RT_TRIM_FAST_SYMBOL` C ABI signature.
        let helpers = unsafe {
            RuntimeHelpers::new().register(RT_TRIM_FAST_SYMBOL, test_rt_trim_fast as *const ())
        };
        let mut backend = ForgeJitBackend::with_helpers(helpers).expect("host ISA");

        for tier in [JitOptTier::FastOsr, JitOptTier::Optimizing] {
            let compiled = backend
                .compile_function(MirFuncId(5), &mir, tier)
                .expect("compile trim loop");

            let mut state = TrimHarnessState {
                inputs: vec![SmallBytes::from("foo_payload_value")],
                patterns: vec![SmallBytes::from("foo_")],
                calls: 0,
                total_trimmed_bytes: 0,
                last_output: SmallBytes::default(),
            };
            let pending = AtomicU64::new(0);
            let mut slots = [u64::MAX; 1];
            let mut ctx = JitExecCtx {
                state_ptr: (&raw mut state).cast::<c_void>(),
                pending_signals_ptr: pending.as_ptr(),
                local_slots_ptr: slots.as_mut_ptr(),
                last_status: -1,
                ..JitExecCtx::default()
            };

            // SAFETY: `ctx` supplies valid pointers to `state`, `pending`, and `slots` (len 1).
            let exit = unsafe { compiled.invoke(&mut ctx) };
            assert_eq!(exit, JitExitCode::Completed, "tier={tier:?}");
            assert_eq!(ctx.last_status, 0, "tier={tier:?}");
            assert_eq!(state.calls, 5_000, "tier={tier:?}");
            // "foo_payload_value" without "foo_" is "payload_value" (13 bytes).
            assert_eq!(state.last_output.as_bytes(), b"payload_value");
            assert_eq!(state.total_trimmed_bytes, 5_000 * 13);
            assert_eq!(slots[0], u64::from(lit_idx));
        }
    }

    #[test]
    fn unsupported_instruction_and_missing_helper_return_clean_errors() {
        let span = test_span();

        // 1. Unsupported instruction (`ExecPipeline`) returns UnsupportedInstruction.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        b.switch_to_block(entry);
        let st = b.exec_pipeline(0, false, span);
        b.ret(st);
        let mir = b.build_verified().expect("valid MIR");
        let mut backend = ForgeJitBackend::new().expect("host ISA");
        let err = backend
            .compile_function(MirFuncId(6), &mir, JitOptTier::Optimizing)
            .expect_err("ExecPipeline should not JIT");
        assert!(matches!(
            err,
            JitCompileError::UnsupportedInstruction {
                op: "exec.pipeline",
                ..
            }
        ));

        // 2. TrimFast with unregistered helper returns UnresolvedSymbol.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let lit = b.add_literal("abc");
        let pat = b.add_pattern(CompiledPattern::Literal(SmallBytes::from("a")));
        let entry = b.create_block();
        b.switch_to_block(entry);
        let raw = b.const_bytes(lit, span);
        let _t = b.trim_fast(raw, pat, TrimSide::Prefix, false, span);
        let one = b.const_int(1, span);
        let st = b.int_to_status(one, span);
        b.ret(st);
        let mir = b.build_verified().expect("valid trim MIR");
        let err = backend
            .compile_function(MirFuncId(7), &mir, JitOptTier::FastOsr)
            .expect_err("missing helper must fail cleanly");
        assert_eq!(
            err,
            JitCompileError::UnresolvedSymbol {
                name: RT_TRIM_FAST_SYMBOL.to_owned()
            }
        );
    }

    #[test]
    fn compile_function_rejects_local_slot_type_mismatch_and_tracks_bytes_slots() {
        let mut interner = Interner::new();
        let span = test_span();
        let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");

        // 1. StoreLocalInt targeting a MirTy::Bytes slot must fail verification before codegen.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let slot_s = b.add_local(LocalSlotMeta {
            name: interner.intern_str("s"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let evil = b.const_int(999_999, span);
        b.store_local_int(slot_s, evil, span);
        let st = b.int_to_status(evil, span);
        b.ret(st);
        let bad_mir = b.try_finish().expect("terminated");
        let err = backend
            .compile_function(MirFuncId(8), &bad_mir, JitOptTier::Optimizing)
            .expect_err("type-mismatched LocalSlot must be rejected");
        assert!(matches!(
            err,
            JitCompileError::MirVerify(osh_mir::MirVerifyError::TypeMismatch {
                expected: MirTy::Bytes,
                actual: MirTy::Int64,
                ..
            })
        ));

        // 2. BytesCopy targeting a MirTy::Int64 slot must fail verification before codegen.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let slot_i = b.add_local(LocalSlotMeta {
            name: interner.intern_str("i"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let lit = b.add_literal("hello");
        let entry = b.create_block();
        b.switch_to_block(entry);
        let raw = b.const_bytes(lit, span);
        let copied = b.bytes_copy(raw, slot_i, span);
        let len = b.bytes_len(copied, span);
        let st = b.int_to_status(len, span);
        b.ret(st);
        let bad_copy_mir = b.try_finish().expect("terminated");
        let err = backend
            .compile_function(MirFuncId(9), &bad_copy_mir, JitOptTier::FastOsr)
            .expect_err("BytesCopy into Int64 slot must be rejected");
        assert!(matches!(
            err,
            JitCompileError::MirVerify(osh_mir::MirVerifyError::TypeMismatch {
                expected: MirTy::Int64,
                actual: MirTy::Bytes,
                ..
            })
        ));

        // 3. Verified MIR exposes exact MirTy::Bytes slot indices in JitSlabMeta::bytes_local_slots.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let slot0 = b.add_local(LocalSlotMeta {
            name: interner.intern_str("i0"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let slot1 = b.add_local(LocalSlotMeta {
            name: interner.intern_str("s1"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let _slot2 = b.add_local(LocalSlotMeta {
            name: interner.intern_str("i2"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let slot3 = b.add_local(LocalSlotMeta {
            name: interner.intern_str("s3"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let lit = b.add_literal("ok");
        let entry = b.create_block();
        b.switch_to_block(entry);
        let one = b.const_int(1, span);
        let raw = b.const_bytes(lit, span);
        b.store_local_int(slot0, one, span);
        b.store_local_bytes(slot1, raw, span);
        let copied = b.bytes_copy(raw, slot3, span);
        b.store_local_bytes(slot3, copied, span);
        let st = b.int_to_status(one, span);
        b.ret(st);
        let ok_mir = b.build_verified().expect("valid mixed-slot MIR");
        let compiled = backend
            .compile_function(MirFuncId(10), &ok_mir, JitOptTier::FastOsr)
            .expect("compile mixed slots");
        assert_eq!(compiled.bytes_local_slots(), &[1, 3]);
    }

    #[test]
    fn bitwise_ops_native_match_shell_shift_and_sign_semantics() {
        let span = test_span();
        let mut interner = Interner::new();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let s_a = b.add_local(LocalSlotMeta {
            name: interner.intern_str("a"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_b = b.add_local(LocalSlotMeta {
            name: interner.intern_str("b"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_and = b.add_local(LocalSlotMeta {
            name: interner.intern_str("o_and"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_or = b.add_local(LocalSlotMeta {
            name: interner.intern_str("o_or"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_xor = b.add_local(LocalSlotMeta {
            name: interner.intern_str("o_xor"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_shl = b.add_local(LocalSlotMeta {
            name: interner.intern_str("o_shl"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_shr = b.add_local(LocalSlotMeta {
            name: interner.intern_str("o_shr"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let s_shl_c = b.add_local(LocalSlotMeta {
            name: interner.intern_str("o_shl_c"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let a = b.load_local_int(s_a, span);
        let bv = b.load_local_int(s_b, span);
        let c64 = b.const_int(64, span);
        let (r_and, r_or) = (b.ibit_and(a, bv, span), b.ibit_or(a, bv, span));
        let (r_xor, r_shl) = (b.ibit_xor(a, bv, span), b.ishl(a, bv, span));
        let (r_shr, r_shl_c) = (b.ishr(a, bv, span), b.ishl(a, c64, span));
        b.store_local_int(s_and, r_and, span);
        b.store_local_int(s_or, r_or, span);
        b.store_local_int(s_xor, r_xor, span);
        b.store_local_int(s_shl, r_shl, span);
        b.store_local_int(s_shr, r_shr, span);
        b.store_local_int(s_shl_c, r_shl_c, span);
        let one = b.const_int(1, span);
        let st = b.int_to_status(one, span);
        b.ret(st);
        let mir = b.build_verified().expect("valid bitwise MIR");
        let mut backend = ForgeJitBackend::new().expect("host ISA");
        let compiled = backend
            .compile_function(MirFuncId(11), &mir, JitOptTier::Optimizing)
            .expect("compile bitwise");
        for (a, sh, want_shl, want_shr) in [
            (1i64, 64i64, 1i64, 1i64),
            (1, -1, i64::MIN, 0),
            (-8, 1, -16, -4),
            (-8, 65, -16, -4),
            (i64::MIN, 63, 0, -1),
        ] {
            let mut slots = [a as u64, sh as u64, 0, 0, 0, 0, 0, 0];
            let mut ctx = JitExecCtx {
                local_slots_ptr: slots.as_mut_ptr(),
                ..JitExecCtx::default()
            };
            // SAFETY: `slots` covers all 8 local slots declared by `mir`.
            assert_eq!(unsafe { compiled.invoke(&mut ctx) }, JitExitCode::Completed);
            assert_eq!(slots[2] as i64, a & sh);
            assert_eq!(slots[3] as i64, a | sh);
            assert_eq!(slots[4] as i64, a ^ sh);
            assert_eq!(slots[5] as i64, want_shl, "shl({a}, {sh})");
            assert_eq!(slots[6] as i64, want_shr, "shr({a}, {sh})");
            assert_eq!(slots[7] as i64, a, "shl({a}, 64)");
        }
    }
}
