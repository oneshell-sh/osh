//! Reusable scratch buffers and zero-copy borrowed-variable entry point for `osh-jit`.

use std::ffi::c_void;
use std::fmt;
use std::ptr;

use osh_core::SmallBytes;

use crate::abi::{JitExecCtx, JitExitCode};
use crate::arena::CompiledCode;
use crate::osr_rt::arrays::ArrayUndo;
use crate::osr_rt::{
    FAST_SLICE_PAYLOAD_MASK, FAST_SLICE_TAG_INIT_VAR, FAST_SLICE_TAG_LITERAL, FastPatEntry,
    FastSlice, OsrBridge, OsrOutcome, OsrRuntimeEnv, SCRATCH_CAP, SliceOrigin, VAR_POOL_WIDTH,
    validate_bytes_handles,
};

/// Reusable per-VM scratch storage eliminating per-call heap allocations in `invoke_osr_ext`.
#[derive(Default)]
pub struct OsrScratch {
    fast_slices: Vec<FastSlice>,
    origins: Vec<SliceOrigin>,
    owned_slots: Vec<SmallBytes>,
    owned_dirty: Vec<u32>,
    fast_pats: Vec<FastPatEntry>,
    slot_to_pool_base: Vec<u32>,
    array_undo: Vec<ArrayUndo>,
    materialized: Vec<(usize, SmallBytes)>,
}

impl fmt::Debug for OsrScratch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsrScratch")
            .field("fast_slices_cap", &self.fast_slices.capacity())
            .field("owned_slots_cap", &self.owned_slots.capacity())
            .field("fast_pats_cap", &self.fast_pats.capacity())
            .finish()
    }
}

fn fill_borrowed_or_init_slices(
    dst: &mut [FastSlice],
    origins: &mut [SliceOrigin],
    init_vars: &[SmallBytes],
    borrowed: &[Option<&SmallBytes>],
) -> bool {
    for (i, sb) in init_vars.iter().enumerate() {
        let chosen = borrowed.get(i).and_then(|o| *o).unwrap_or(sb);
        let b = chosen.as_bytes();
        let Ok(len) = u32::try_from(b.len()) else {
            return false;
        };
        dst[i] = FastSlice {
            ptr: b.as_ptr(),
            len,
            _pad: FAST_SLICE_TAG_INIT_VAR | (i as u32),
        };
        origins[i] = SliceOrigin::InitVar(i as u32);
    }
    true
}

/// Invokes a compiled Forge OSR entry reusing `scratch` buffers and borrowing read-only
/// `SmallBytes` directly from the caller without cloning.
///
/// Unchanged mutable `bytes_vars` (whose final local-slot handle still points at their initial
/// `lit_len + v` slice) are skipped completely on exit. Only written `owned_slots` recorded in
/// `owned_dirty` are cleared between calls.
pub fn invoke_osr_ext_with_scratch(
    entry: &CompiledCode,
    env: &mut OsrRuntimeEnv<'_>,
    borrowed_bytes: &[Option<&SmallBytes>],
    scratch: &mut OsrScratch,
) -> OsrOutcome {
    invoke_osr_ext_raw(
        entry.required_local_slots(),
        entry.required_literals(),
        entry.required_patterns(),
        entry.bytes_local_slots(),
        entry.produces_owned_bytes(),
        env,
        borrowed_bytes,
        scratch,
        // SAFETY: Caller validated bounds below and `entry` matches this metadata.
        |ctx| unsafe { entry.invoke(ctx) },
    )
}

#[expect(clippy::too_many_arguments, reason = "scratch OSR bridge helper")]
pub(super) fn invoke_osr_ext_raw(
    req_slots: usize,
    req_lits: usize,
    req_pats: usize,
    bytes_local_slots: &[u16],
    produces_owned_bytes: bool,
    env: &mut OsrRuntimeEnv<'_>,
    borrowed_bytes: &[Option<&SmallBytes>],
    scratch: &mut OsrScratch,
    call: impl FnOnce(&mut JitExecCtx) -> JitExitCode,
) -> OsrOutcome {
    let lit_len = env.literals.len();
    let var_len = env.bytes_vars.len();
    let pat_len = env.patterns.len();

    if env.local_slots.len() < req_slots
        || lit_len < req_lits
        || pat_len < req_pats
        || var_len != env.bytes_var_local_slots.len()
        || (!borrowed_bytes.is_empty() && borrowed_bytes.len() != var_len)
    {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    let Some(total_slices) = lit_len
        .checked_add(var_len)
        .and_then(|n| n.checked_add(pat_len.checked_mul(2)?))
        .and_then(|n| n.checked_add(var_len.checked_mul(VAR_POOL_WIDTH)?))
        .and_then(|n| n.checked_add(SCRATCH_CAP + 1))
    else {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    };
    if u32::try_from(total_slices).is_err()
        || u32::try_from(env.arrays.len()).is_err()
        || lit_len > FAST_SLICE_PAYLOAD_MASK as usize
        || var_len > FAST_SLICE_PAYLOAD_MASK as usize
    {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }
    for &arr in env.arrays {
        if u32::try_from(arr.len()).is_err() {
            return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
        }
    }
    let pat_base = lit_len + var_len;
    let pool_base = pat_base + pat_len * 2;
    let scratch_base = pool_base + var_len * VAR_POOL_WIDTH;
    let empty_slot_idx = scratch_base + SCRATCH_CAP;

    if !validate_bytes_handles(env.local_slots, env.bytes_var_local_slots, total_slices)
        || !validate_bytes_handles(env.local_slots, bytes_local_slots, total_slices)
    {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    scratch.fast_slices.resize(total_slices, FastSlice::EMPTY);
    scratch.origins.resize(total_slices, SliceOrigin::Empty);
    scratch.fast_slices[pat_base..total_slices].fill(FastSlice::EMPTY);
    scratch.origins[pat_base..total_slices].fill(SliceOrigin::Empty);

    let needs_owned =
        !env.assoc_maps.is_empty() || !env.owned_arrays.is_empty() || produces_owned_bytes;
    if needs_owned && scratch.owned_slots.len() < total_slices {
        scratch
            .owned_slots
            .resize_with(total_slices, SmallBytes::empty);
    }
    scratch.owned_dirty.clear();

    if !crate::osr_rt::fill_tagged_slices(
        &mut scratch.fast_slices[..lit_len],
        &mut scratch.origins[..lit_len],
        env.literals,
        FAST_SLICE_TAG_LITERAL,
        SliceOrigin::Literal,
    ) || !fill_borrowed_or_init_slices(
        &mut scratch.fast_slices[lit_len..pat_base],
        &mut scratch.origins[lit_len..pat_base],
        env.bytes_vars,
        borrowed_bytes,
    ) {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    scratch.fast_pats.clear();
    scratch
        .fast_pats
        .extend(env.patterns.iter().enumerate().map(|(idx, pat)| {
            let slot_a = pat_base + idx * 2;
            FastPatEntry::from_pattern(&pat.pattern, slot_a, slot_a + 1)
        }));

    if var_len == 0 {
        scratch.slot_to_pool_base.clear();
    } else {
        scratch.slot_to_pool_base.clear();
        scratch
            .slot_to_pool_base
            .resize(env.local_slots.len(), u32::MAX);
        for (v, &lslot) in env.bytes_var_local_slots.iter().enumerate() {
            scratch.slot_to_pool_base[lslot as usize] = (pool_base + v * VAR_POOL_WIDTH) as u32;
        }
    }

    scratch.array_undo.clear();
    scratch.materialized.clear();

    let exit;
    let deopt_id;
    let last_status;
    {
        let init_bytes: &[SmallBytes] = env.bytes_vars;
        let (owned_slots_ptr, owned_slots_len) = if needs_owned {
            (scratch.owned_slots.as_mut_ptr(), total_slices)
        } else {
            (ptr::null_mut(), 0)
        };
        let mut bridge = OsrBridge {
            slices_ptr: scratch.fast_slices.as_mut_ptr(),
            slices_len: total_slices,
            fast_pats_ptr: scratch.fast_pats.as_mut_ptr(),
            fast_pats_len: pat_len,
            patterns: env.patterns,
            glob_matcher: env.glob_matcher,
            nocase: env.nocase,
            strip_nuls: env.strip_nuls,
            literals: env.literals,
            init_bytes,
            borrowed_init_bytes: borrowed_bytes,
            arrays: env.arrays,
            owned_arrays: env.owned_arrays,
            array_undo: &mut scratch.array_undo,
            assoc_maps: env.assoc_maps,
            origins: &mut scratch.origins[..total_slices],
            owned_slots_ptr,
            owned_slots_len,
            owned_dirty: Some(&mut scratch.owned_dirty),
            slot_to_pool_base: &scratch.slot_to_pool_base,
            scratch_base,
            scratch_cap: SCRATCH_CAP,
            scratch_cursor: 0,
            empty_slot_idx,
        };

        let mut ctx = JitExecCtx {
            state_ptr: ptr::from_mut(&mut bridge).cast::<c_void>(),
            pending_signals_ptr: env.pending_signals.as_ptr().cast_const(),
            scope_epoch_ptr: ptr::from_ref(env.scope_epoch),
            local_slots_ptr: env.local_slots.as_mut_ptr(),
            deopt_id: 0,
            last_status: 0,
        };

        exit = call(&mut ctx);
        deopt_id = ctx.deopt_id;
        last_status = ctx.last_status;
        if exit != JitExitCode::Completed {
            bridge.roll_back_array_writes();
        }

        for v in 0..var_len {
            if borrowed_bytes.get(v).and_then(|o| *o).is_some() {
                continue;
            }
            let lslot = env.bytes_var_local_slots[v] as usize;
            let handle = env.local_slots[lslot] as usize;
            if handle == lit_len + v {
                continue;
            }
            scratch
                .materialized
                .push((v, bridge.materialize_slice(handle)));
        }
    }

    scratch.array_undo.clear();
    for idx in scratch.owned_dirty.drain(..) {
        if let Some(slot) = scratch.owned_slots.get_mut(idx as usize) {
            *slot = SmallBytes::empty();
        }
    }
    for (v, sb) in scratch.materialized.drain(..) {
        env.bytes_vars[v] = sb;
    }

    OsrOutcome {
        exit,
        deopt_id,
        last_status,
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::sync::atomic::AtomicU64;

    use crate::mir::{CompiledPattern, LocalSlotMeta, MirBuilder, MirFuncId, MirTy, TrimSide};
    use osh_core::{DialectId, Interner, SourceId, Span};

    use super::*;
    use crate::abi::JitOptTier;
    use crate::backend::ForgeJitBackend;
    use crate::osr_rt::OsrPatternSlot;

    #[test]
    fn scratch_reuses_capacity_above_64_slices_and_borrows_readonly_arc_slice() {
        let mut interner = Interner::new();
        let span = Span::new(SourceId(0), 0, 1);
        let mut b = MirBuilder::new(Some(interner.intern_str("trim_borrow")), DialectId::Zsh);
        let mut slots_meta = Vec::new();
        for i in 0..10 {
            let s = b.add_local(LocalSlotMeta {
                name: interner.intern_str(&format!("v{i}")),
                speculated_ty: MirTy::Bytes,
                escapes_to_dynamic: false,
            });
            slots_meta.push(s);
        }
        let pat = b.add_pattern(CompiledPattern::Literal(SmallBytes::from("prefix_")));
        let entry_bb = b.create_block();
        b.switch_to_block(entry_bb);
        let src_v = b.load_local_bytes(slots_meta[0], span);
        let trimmed = b.trim_fast(src_v, pat, TrimSide::Prefix, false, span);
        b.store_local_bytes(slots_meta[1], trimmed, span);
        let zero = b.const_int(0, span);
        let st = b.int_to_status(zero, span);
        b.ret(st);
        let mir = b.build_verified().expect("valid MIR");

        let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
        let compiled = backend
            .compile_function(MirFuncId(9), &mir, JitOptTier::FastOsr)
            .expect("compile");

        let ro_src = SmallBytes::from("prefix_0123456789abcdefghijklmnopqrstuvwxyz");
        let ro_ptr = ro_src.as_bytes().as_ptr();
        let mut scratch = OsrScratch::default();
        let pending = AtomicU64::new(0);
        let epoch = 0u64;
        let bytes_var_local_slots: Vec<u16> = (0..10u16).collect();
        let pat_slots = [OsrPatternSlot {
            pattern: CompiledPattern::Literal(SmallBytes::from("prefix_")),
            slot_a: 10,
            slot_b: 11,
        }];

        let mut cap_after_first = 0usize;
        for iter in 0..3 {
            let mut local_slots: Vec<u64> = (0..10u64).collect();
            let mut bytes_vars = vec![SmallBytes::empty(); 10];
            let mut borrowed: Vec<Option<&SmallBytes>> = vec![None; 10];
            borrowed[0] = Some(&ro_src);
            borrowed[2] = Some(&ro_src);

            let mut env = OsrRuntimeEnv {
                local_slots: &mut local_slots,
                literals: &[],
                bytes_vars: &mut bytes_vars,
                bytes_var_local_slots: &bytes_var_local_slots,
                patterns: &pat_slots,
                glob_matcher: None,
                nocase: false,
                strip_nuls: false,
                arrays: &[],
                owned_arrays: &mut [],
                assoc_maps: &mut [],
                pending_signals: &pending,
                scope_epoch: &epoch,
            };
            let outcome = invoke_osr_ext_with_scratch(&compiled, &mut env, &borrowed, &mut scratch);
            assert_eq!(outcome.exit, JitExitCode::Completed);
            assert_eq!(
                bytes_vars[1].as_bytes(),
                b"0123456789abcdefghijklmnopqrstuvwxyz"
            );
            // Zero-copy ArcSlice subslice shares the backing allocation of borrowed `ro_src`.
            let out_ptr = bytes_vars[1].as_bytes().as_ptr();
            assert_eq!(out_ptr as usize, ro_ptr as usize + b"prefix_".len());
            // Borrowed read-only slot stays empty in `bytes_vars`.
            assert!(bytes_vars[0].is_empty());
            assert!(bytes_vars[2].is_empty());
            if iter == 0 {
                cap_after_first = scratch.fast_slices.capacity();
                assert!(cap_after_first > 64);
            } else {
                assert_eq!(scratch.fast_slices.capacity(), cap_after_first);
            }
        }
    }

    #[test]
    fn owned_dirty_clears_written_owned_slots_between_calls() {
        let span = Span::new(SourceId(0), 0, 1);
        let mut interner = Interner::new();
        let mut b = MirBuilder::new(Some(interner.intern_str("int_to_bytes")), DialectId::Zsh);
        let slot_n = b.add_local(LocalSlotMeta {
            name: interner.intern_str("n"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let slot_out = b.add_local(LocalSlotMeta {
            name: interner.intern_str("out"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let entry_bb = b.create_block();
        b.switch_to_block(entry_bb);
        let n = b.load_local_int(slot_n, span);
        let txt = b.int_to_bytes(n, span);
        b.store_local_bytes(slot_out, txt, span);
        let st = b.int_to_status(n, span);
        b.ret(st);
        let mir = b.build_verified().expect("valid MIR");

        let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
        let compiled = backend
            .compile_function(MirFuncId(10), &mir, JitOptTier::FastOsr)
            .expect("compile");

        let mut scratch = OsrScratch::default();
        let pending = AtomicU64::new(0);
        let epoch = 0u64;
        for val in [12345i64, -7i64] {
            let mut local_slots = [val as u64, 0u64];
            let mut bytes_vars = [SmallBytes::empty()];
            let mut env = OsrRuntimeEnv {
                local_slots: &mut local_slots,
                literals: &[],
                bytes_vars: &mut bytes_vars,
                bytes_var_local_slots: &[1],
                patterns: &[],
                glob_matcher: None,
                nocase: false,
                strip_nuls: false,
                arrays: &[],
                owned_arrays: &mut [],
                assoc_maps: &mut [],
                pending_signals: &pending,
                scope_epoch: &epoch,
            };
            let outcome = invoke_osr_ext_with_scratch(&compiled, &mut env, &[], &mut scratch);
            assert_eq!(outcome.exit, JitExitCode::Completed);
            assert_eq!(bytes_vars[0].as_bytes(), val.to_string().as_bytes());
            assert!(scratch.owned_dirty.is_empty());
            assert!(scratch.owned_slots.iter().all(SmallBytes::is_empty));
        }
    }
}
