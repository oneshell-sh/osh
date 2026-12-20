use super::*;

#[test]
fn pure_arena_math_trap_padding_and_budget_clamp() {
    assert_eq!(arena_chunk_size(4096), 65_536);
    assert_eq!(arena_chunk_size(16_384), 65_536);
    assert_eq!(arena_chunk_size(65_536), 262_144);
    assert_eq!(
        resolve_budget_bytes(None, 65_536),
        DEFAULT_JIT_CODE_BUDGET_BYTES
    );
    assert_eq!(resolve_budget_bytes(Some("1024"), 65_536), 65_536);
    assert_eq!(resolve_budget_bytes(Some(" 131072 "), 65_536), 131_072);
    assert_eq!(
        resolve_budget_bytes(Some("bad"), 65_536),
        DEFAULT_JIT_CODE_BUDGET_BYTES
    );

    let mut buf = [0u8; 16];
    fill_trap_bytes(&mut buf);
    #[cfg(target_arch = "x86_64")]
    assert!(buf.iter().all(|&b| b == 0xCC));
    #[cfg(target_arch = "aarch64")]
    assert!(
        buf.as_chunks::<4>()
            .0
            .iter()
            .all(|c| *c == 0xD420_0000u32.to_le_bytes())
    );

    let mapped = AtomicUsize::new(0);
    {
        let _g = BudgetGuard::reserve(&mapped, 64, 128).expect("first fits");
        assert_eq!(mapped.load(Ordering::Acquire), 64);
        assert!(matches!(
            BudgetGuard::reserve(&mapped, 65, 128),
            Err(JitCompileError::BudgetExhausted {
                mapped: 64,
                budget: 128
            })
        ));
    }
    assert_eq!(mapped.load(Ordering::Acquire), 0);
}

#[test]
fn exec_mem_denied_matches_only_eacces_and_eperm() {
    assert!(
        JitCompileError::MmapFailed {
            errno: libc::EACCES
        }
        .is_exec_mem_denied()
    );
    assert!(JitCompileError::MmapFailed { errno: libc::EPERM }.is_exec_mem_denied());
    assert!(
        JitCompileError::MprotectFailed {
            errno: libc::EACCES
        }
        .is_exec_mem_denied()
    );
    assert!(JitCompileError::MprotectFailed { errno: libc::EPERM }.is_exec_mem_denied());
    assert!(
        !JitCompileError::MmapFailed {
            errno: libc::ENOMEM
        }
        .is_exec_mem_denied()
    );
    assert!(
        !JitCompileError::MprotectFailed {
            errno: libc::EINVAL
        }
        .is_exec_mem_denied()
    );
    assert!(!JitCompileError::LayoutOverflow("x").is_exec_mem_denied());
}

#[cfg(not(miri))]
mod native {
    use std::sync::atomic::AtomicU64;

    use crate::mir::{
        CompiledPattern, LocalSlotMeta, MirBuilder, MirFuncId, MirFunction, MirTy, TrimSide,
    };
    use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};

    use crate::backend::ForgeJitBackend;

    use super::*;

    fn const_return_mir(val: i64) -> MirFunction {
        let span = Span::new(SourceId(0), 0, 1);
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        b.switch_to_block(entry);
        let v = b.const_int(val, span);
        let st = b.int_to_status(v, span);
        b.ret(st);
        b.build_verified().expect("valid MIR")
    }

    #[test]
    fn packs_200_functions_page_sealed_and_executes_all() {
        let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
        let page_size = host_page_size();
        let chunk_size = arena_chunk_size(page_size);
        let funcs_per_chunk = chunk_size / page_size - 1;
        let mut entries = Vec::with_capacity(200);
        for i in 0..200i64 {
            let mir = const_return_mir(i & 1);
            let entry = backend
                .compile_function(MirFuncId(i as u32), &mir, JitOptTier::FastOsr)
                .expect("compile");
            entries.push((i & 1, entry));
            if i == 31 {
                let expected_32 = 32usize.div_ceil(funcs_per_chunk) * chunk_size;
                assert_eq!(backend.mapped_bytes(), expected_32);
                assert!(expected_32 <= backend.code_budget_bytes());
            }
        }
        let expected_200 = 200usize.div_ceil(funcs_per_chunk) * chunk_size;
        assert_eq!(backend.mapped_bytes(), expected_200);
        if page_size == 4096 {
            assert_eq!(chunk_size, 65_536);
            assert_eq!(funcs_per_chunk, 15);
            assert_eq!(expected_200, 14 * 65_536);
        }
        let pending = AtomicU64::new(0);
        let epoch = 0u64;
        for (expected_nonzero, entry) in &entries {
            let mut ctx = JitExecCtx {
                pending_signals_ptr: pending.as_ptr(),
                scope_epoch_ptr: &raw const epoch,
                last_status: -1,
                ..JitExecCtx::default()
            };
            // SAFETY: `const_return_mir` accesses no local slots or external state.
            assert_eq!(unsafe { entry.invoke(&mut ctx) }, JitExitCode::Completed);
            assert_eq!(ctx.last_status, i32::from(*expected_nonzero == 0));
        }
    }

    #[test]
    fn concurrent_execute_while_appending_same_chunk_is_sound() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicBool;
        use std::thread;

        // SAFETY: `helper_v1` matches the 5-arg `RT_TRIM_FAST_SYMBOL` ABI.
        let helpers =
            unsafe { RuntimeHelpers::new().register(RT_TRIM_FAST_SYMBOL, helper_v1 as *const ()) };
        let mut backend = ForgeJitBackend::with_helpers(helpers).expect("host ISA");
        let chunk_size = arena_chunk_size(host_page_size());
        let trim_mir = trim_call_mir();
        let h0_const = backend
            .compile_function(MirFuncId(0), &const_return_mir(0), JitOptTier::FastOsr)
            .expect("compile h0_const");
        let h0_trim = backend
            .compile_function(MirFuncId(1), &trim_mir, JitOptTier::FastOsr)
            .expect("compile h0_trim");
        assert_eq!(backend.mapped_bytes(), chunk_size);

        let barrier = Arc::new(Barrier::new(2));
        let done = Arc::new(AtomicBool::new(false));
        let b_reader = Arc::clone(&barrier);
        let d_reader = Arc::clone(&done);
        let exec_handle = thread::spawn(move || {
            let pending = AtomicU64::new(0);
            let epoch = 0u64;
            let mut slot = [0u64; 1];
            let mut iters = 0usize;
            b_reader.wait();
            while !d_reader.load(Ordering::Acquire) || iters < 20_000 {
                let mut c_const = JitExecCtx {
                    pending_signals_ptr: pending.as_ptr(),
                    scope_epoch_ptr: &raw const epoch,
                    last_status: -1,
                    ..JitExecCtx::default()
                };
                assert_eq!(
                    // SAFETY: `const_return_mir` accesses no local slots or external state.
                    unsafe { h0_const.invoke(&mut c_const) },
                    JitExitCode::Completed
                );
                assert_eq!(c_const.last_status, 1);

                slot[0] = 0;
                let mut c_trim = JitExecCtx {
                    local_slots_ptr: slot.as_mut_ptr(),
                    ..JitExecCtx::default()
                };
                assert_eq!(
                    // SAFETY: `slot` covers the single local slot in `trim_mir`.
                    unsafe { h0_trim.invoke(&mut c_trim) },
                    JitExitCode::Completed
                );
                assert_eq!(slot[0], 11);
                iters += 1;
            }
            iters
        });

        let mut compiled = Vec::with_capacity(48);
        barrier.wait();
        for i in 2..50i64 {
            let h = backend
                .compile_function(MirFuncId(i as u32), &trim_mir, JitOptTier::FastOsr)
                .expect("concurrent append compile");
            compiled.push(h);
        }
        done.store(true, Ordering::Release);
        let iters = exec_handle.join().expect("reader thread clean exit");
        assert!(iters >= 20_000);
        let mut slot = [0u64; 1];
        for h in compiled {
            slot[0] = 0;
            let mut ctx = JitExecCtx {
                local_slots_ptr: slot.as_mut_ptr(),
                ..JitExecCtx::default()
            };
            // SAFETY: `slot` covers the single local slot in `trim_mir`.
            assert_eq!(unsafe { h.invoke(&mut ctx) }, JitExitCode::Completed);
            assert_eq!(slot[0], 11);
        }
    }

    extern "C" fn helper_v1(_: *mut JitExecCtx, _: i64, _: i64, _: i64, _: i64) -> i64 {
        11
    }
    extern "C" fn helper_v2(_: *mut JitExecCtx, _: i64, _: i64, _: i64, _: i64) -> i64 {
        22
    }

    fn trim_call_mir() -> MirFunction {
        let span = Span::new(SourceId(0), 0, 1);
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let lit = b.add_literal("abc");
        let pat = b.add_pattern(CompiledPattern::SuffixWildcard {
            prefix: SmallBytes::from("a"),
        });
        let slot = b.add_local(LocalSlotMeta {
            name: Interner::new().intern_str("r"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let raw = b.const_bytes(lit, span);
        let trimmed = b.trim_fast(raw, pat, TrimSide::Prefix, false, span);
        b.store_local_bytes(slot, trimmed, span);
        let one = b.const_int(1, span);
        let st = b.int_to_status(one, span);
        b.ret(st);
        b.build_verified().expect("valid trim MIR")
    }

    #[test]
    fn helpers_mut_invalidates_active_chunk_for_new_compiles() {
        let mir = trim_call_mir();
        // SAFETY: `helper_v1` and `helper_v2` match the 5-arg `RT_TRIM_FAST_SYMBOL` ABI.
        let helpers =
            unsafe { RuntimeHelpers::new().register(RT_TRIM_FAST_SYMBOL, helper_v1 as *const ()) };
        let mut backend = ForgeJitBackend::with_helpers(helpers).expect("host ISA");
        let e1 = backend
            .compile_function(MirFuncId(0), &mir, JitOptTier::FastOsr)
            .expect("compile v1");
        // SAFETY: `helper_v2` matches the 5-arg `RT_TRIM_FAST_SYMBOL` ABI.
        unsafe {
            backend
                .helpers_mut()
                .insert(RT_TRIM_FAST_SYMBOL, helper_v2 as *const ());
        }
        let e2 = backend
            .compile_function(MirFuncId(1), &mir, JitOptTier::FastOsr)
            .expect("compile v2");
        assert_eq!(
            backend.mapped_bytes(),
            arena_chunk_size(host_page_size()) * 2
        );
        let (mut s1, mut s2) = ([0u64; 1], [0u64; 1]);
        let mut c1 = JitExecCtx {
            local_slots_ptr: s1.as_mut_ptr(),
            ..JitExecCtx::default()
        };
        let mut c2 = JitExecCtx {
            local_slots_ptr: s2.as_mut_ptr(),
            ..JitExecCtx::default()
        };
        // SAFETY: `s1` and `s2` cover the single local slot in `mir`.
        assert_eq!(unsafe { e1.invoke(&mut c1) }, JitExitCode::Completed);
        // SAFETY: Same as above.
        assert_eq!(unsafe { e2.invoke(&mut c2) }, JitExitCode::Completed);
        assert_eq!(s1[0], 11);
        assert_eq!(s2[0], 22);
    }

    #[test]
    fn tight_budget_exhausts_and_release_reclaims_to_zero() {
        let mut backend = ForgeJitBackend::new().expect("host ISA");
        let chunk_size = arena_chunk_size(host_page_size());
        backend.set_code_budget_bytes(chunk_size);
        assert_eq!(backend.code_budget_bytes(), chunk_size);
        let mir = const_return_mir(1);
        let mut handles = Vec::new();
        let mut hit_exhausted = false;
        for i in 0..10_000u32 {
            match backend.compile_function(MirFuncId(i), &mir, JitOptTier::FastOsr) {
                Ok(h) => handles.push(h),
                Err(JitCompileError::BudgetExhausted { mapped, budget }) => {
                    assert_eq!(mapped, chunk_size);
                    assert_eq!(budget, chunk_size);
                    hit_exhausted = true;
                    break;
                }
                Err(other) => panic!("unexpected compile error: {other}"),
            }
        }
        assert!(hit_exhausted, "should hit BudgetExhausted within 1 chunk");
        assert_eq!(backend.mapped_bytes(), chunk_size);
        drop(handles);
        backend.release_active_chunk();
        assert_eq!(backend.mapped_bytes(), 0);
    }
}
