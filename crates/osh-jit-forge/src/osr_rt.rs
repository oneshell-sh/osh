//! Safe OSR runtime bridge and `extern "C"` leaf helper trampoline for `osh-jit-forge`.
//!
//! Keeps all raw-pointer dereferences inside this audited crate so `osh-vm` remains
//! `#![forbid(unsafe_code)]`.

use std::ffi::c_void;
use std::ptr;

use osh_core::SmallBytes;
use osh_mir::CompiledPattern;

use crate::abi::{
    CompiledJitEntry, JitExecCtx, JitExitCode, RT_TRIM_FAST_SYMBOL, RT_TRIM_LIT_PREFIX_SYMBOL,
    RT_TRIM_LIT_SUFFIX_SYMBOL, RuntimeHelpers,
};

/// Stack-allocated capacity for OSR byte-slice slots and pattern descriptors.
const INLINE_SLICE_CAP: usize = 32;
const INLINE_TOGGLE_CAP: usize = 16;

/// Outcome returned by [`invoke_osr`] after a native Forge OSR entry exits or deoptimizes.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct OsrOutcome {
    pub exit: JitExitCode,
    pub deopt_id: u32,
    pub last_status: i32,
}

/// Specialized fast-path trim pattern paired with ping-pong output byte slots.
///
/// Alternating between `slot_a` and `slot_b` keeps the previous iteration's committed
/// [`SmallBytes`] untouched if a later instruction in the current iteration deoptimizes.
#[derive(Clone, Debug)]
pub struct OsrPatternSlot {
    pub pattern: CompiledPattern,
    pub slot_a: usize,
    pub slot_b: usize,
}

/// Zero-copy, `Copy`-only subslice view pinned into an immutable initial `bytes_slots[origin]`
/// entry for the duration of one [`invoke_osr`] call.
#[derive(Copy, Clone)]
#[repr(C)]
struct FastSlice {
    ptr: *const u8,
    len: u32,
    origin: u32,
}

impl FastSlice {
    const EMPTY: Self = Self {
        ptr: ptr::null(),
        len: 0,
        origin: u32::MAX,
    };

    #[inline]
    unsafe fn as_bytes(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: Caller guarantees `ptr..ptr+len` borrows a live pinned `bytes_slots[origin]`.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
        }
    }
}

#[derive(Copy, Clone)]
struct FastPatEntry {
    lit_ptr: *const u8,
    lit_len: usize,
    slot_a: usize,
    slot_b: usize,
    toggle: u8,
}

impl FastPatEntry {
    const EMPTY: Self = Self {
        lit_ptr: ptr::null(),
        lit_len: 0,
        slot_a: 0,
        slot_b: 0,
        toggle: 0,
    };
}

#[repr(C)]
struct OsrTrimBridge<'a> {
    slices_ptr: *mut FastSlice,
    slices_len: usize,
    fast_pats_ptr: *mut FastPatEntry,
    fast_pats_len: usize,
    patterns: &'a [OsrPatternSlot],
}

/// Returns the default [`RuntimeHelpers`] table with the built-in OSR trim leaf helpers.
#[must_use]
pub fn default_runtime_helpers() -> RuntimeHelpers {
    RuntimeHelpers::new()
        .register(RT_TRIM_FAST_SYMBOL, osh_rt_trim_fast as *const ())
        .register(
            RT_TRIM_LIT_PREFIX_SYMBOL,
            osh_rt_trim_lit_prefix as *const (),
        )
        .register(
            RT_TRIM_LIT_SUFFIX_SYMBOL,
            osh_rt_trim_lit_suffix as *const (),
        )
}

/// Returns `true` when `pat` is a specialized fast-path pattern supported by `osh_rt_trim_fast`.
#[inline]
#[must_use]
pub const fn is_fast_trim_pattern(pat: &CompiledPattern) -> bool {
    !matches!(pat, CompiledPattern::Glob(_))
}

/// Invokes a compiled Forge OSR entry against safe Rust slot arrays and precompiled patterns.
///
/// `pending_signals_ptr` and `scope_epoch_ptr` are raw read-only pointers obtained from
/// `osh_sys::OsWorld::pending_signals_ptr` and `osh_state::ScopeStack::scope_epoch_ptr`.
pub fn invoke_osr(
    entry: &dyn CompiledJitEntry,
    local_slots: &mut [u64],
    bytes_slots: &mut [SmallBytes],
    patterns: &[OsrPatternSlot],
    pending_signals_ptr: *const u64,
    scope_epoch_ptr: *const u64,
) -> OsrOutcome {
    let bytes_len = bytes_slots.len();
    let mut inline_slices = [FastSlice::EMPTY; INLINE_SLICE_CAP];
    let mut heap_slices = Vec::new();
    let fast_slices: &mut [FastSlice] = if bytes_len <= INLINE_SLICE_CAP {
        &mut inline_slices[..bytes_len]
    } else {
        heap_slices.resize(bytes_len, FastSlice::EMPTY);
        &mut heap_slices
    };
    for (idx, (dst, sb)) in fast_slices.iter_mut().zip(bytes_slots.iter()).enumerate() {
        let b = sb.as_bytes();
        *dst = FastSlice {
            ptr: b.as_ptr(),
            len: u32::try_from(b.len()).expect("OSR byte slice exceeds u32::MAX"),
            origin: u32::try_from(idx).expect("OSR slot index exceeds u32::MAX"),
        };
    }

    let mut inline_pats = [FastPatEntry::EMPTY; INLINE_TOGGLE_CAP];
    let mut heap_pats = Vec::new();
    let fast_pats: &mut [FastPatEntry] = if patterns.len() <= INLINE_TOGGLE_CAP {
        &mut inline_pats[..patterns.len()]
    } else {
        heap_pats.resize(patterns.len(), FastPatEntry::EMPTY);
        &mut heap_pats
    };
    for (dst, pat) in fast_pats.iter_mut().zip(patterns.iter()) {
        assert!(
            pat.slot_a < bytes_len && pat.slot_b < bytes_len,
            "OSR pattern ping-pong slot out of bounds"
        );
        // Mark ping-pong slots as unwritten until a trim writes into them.
        fast_slices[pat.slot_a] = FastSlice::EMPTY;
        fast_slices[pat.slot_b] = FastSlice::EMPTY;
        let (lit_ptr, lit_len) = match &pat.pattern {
            CompiledPattern::Literal(lit) => {
                let b = lit.as_bytes();
                (b.as_ptr(), b.len())
            }
            _ => (ptr::null(), 0),
        };
        *dst = FastPatEntry {
            lit_ptr,
            lit_len,
            slot_a: pat.slot_a,
            slot_b: pat.slot_b,
            toggle: 0,
        };
    }

    let mut bridge = OsrTrimBridge {
        slices_ptr: fast_slices.as_mut_ptr(),
        slices_len: bytes_len,
        fast_pats_ptr: fast_pats.as_mut_ptr(),
        fast_pats_len: fast_pats.len(),
        patterns,
    };

    let mut ctx = JitExecCtx {
        state_ptr: ptr::from_mut(&mut bridge).cast::<c_void>(),
        world_ptr: ptr::null_mut(),
        pending_signals_ptr,
        scope_epoch_ptr,
        local_slots_ptr: local_slots.as_mut_ptr(),
        deopt_id: 0,
        last_status: 0,
    };

    // During `entry.invoke`, `bytes_slots` is never mutated so every `FastSlice` pointer
    // into `bytes_slots[origin]` remains valid and pinned until materialization below.
    let exit = entry.invoke(&mut ctx);

    // Materialize written ping-pong `FastSlice`s back into `bytes_slots` ONCE on exit,
    // preserving zero-copy `Arc` backing (`shares_backing`) for heap-backed `SmallBytes`.
    if !patterns.is_empty() {
        let mut materialized: Vec<(usize, SmallBytes)> = Vec::with_capacity(patterns.len() * 2);
        for pat in patterns {
            for slot_idx in [pat.slot_a, pat.slot_b] {
                let fs = fast_slices[slot_idx];
                if fs.origin == u32::MAX {
                    continue;
                }
                let sb = if fs.len == 0 {
                    SmallBytes::empty()
                } else {
                    let orig = &bytes_slots[fs.origin as usize];
                    let base_ptr = orig.as_bytes().as_ptr() as usize;
                    let start = (fs.ptr as usize).saturating_sub(base_ptr);
                    orig.slice(start..start + fs.len as usize)
                };
                materialized.push((slot_idx, sb));
            }
        }
        for (slot_idx, sb) in materialized {
            bytes_slots[slot_idx] = sb;
        }
    }

    OsrOutcome {
        exit,
        deopt_id: ctx.deopt_id,
        last_status: ctx.last_status,
    }
}

extern "C" fn osh_rt_trim_lit_prefix(ctx_ptr: *mut JitExecCtx, src_val: i64, pat_idx: i64) -> i64 {
    // SAFETY: `invoke_osr` passes a valid `JitExecCtx` whose `state_ptr` uniquely borrows
    // `OsrTrimBridge` for the full JIT invocation.
    let bridge = unsafe {
        let ctx = &*ctx_ptr;
        &mut *ctx.state_ptr.cast::<OsrTrimBridge<'_>>()
    };
    let src_idx = src_val as usize;
    let pidx = pat_idx as usize;
    if src_idx >= bridge.slices_len || pidx >= bridge.fast_pats_len {
        return src_val;
    }
    // SAFETY: Bounds checked above; `fast_pats` and `fast_slices` are disjoint allocations.
    let (fp, src) = unsafe {
        (
            &mut *bridge.fast_pats_ptr.add(pidx),
            *bridge.slices_ptr.add(src_idx),
        )
    };
    let lit_len = fp.lit_len;
    if (src.len as usize) < lit_len {
        return src_val;
    }
    // SAFETY: `src` borrows an immutable pinned `bytes_slots[origin]` and `lit_ptr` borrows
    // the live `CompiledPattern::Literal` inside `patterns`.
    let matched = unsafe {
        let src_bytes = src.as_bytes();
        let lit = std::slice::from_raw_parts(fp.lit_ptr, lit_len);
        &src_bytes[..lit_len] == lit
    };
    if !matched {
        return src_val;
    }
    let use_b = fp.toggle != 0;
    fp.toggle = u8::from(!use_b);
    let dst_idx = if use_b { fp.slot_b } else { fp.slot_a };
    let new_len = src.len - lit_len as u32;
    // SAFETY: `lit_len <= src.len` and `invoke_osr` asserted `slot_a`/`slot_b < slices_len`.
    unsafe {
        let new_ptr = if new_len == 0 {
            src.ptr
        } else {
            src.ptr.add(lit_len)
        };
        *bridge.slices_ptr.add(dst_idx) = FastSlice {
            ptr: new_ptr,
            len: new_len,
            origin: src.origin,
        };
    }
    dst_idx as i64
}

extern "C" fn osh_rt_trim_lit_suffix(ctx_ptr: *mut JitExecCtx, src_val: i64, pat_idx: i64) -> i64 {
    // SAFETY: `invoke_osr` passes a valid `JitExecCtx` whose `state_ptr` uniquely borrows
    // `OsrTrimBridge` for the full JIT invocation.
    let bridge = unsafe {
        let ctx = &*ctx_ptr;
        &mut *ctx.state_ptr.cast::<OsrTrimBridge<'_>>()
    };
    let src_idx = src_val as usize;
    let pidx = pat_idx as usize;
    if src_idx >= bridge.slices_len || pidx >= bridge.fast_pats_len {
        return src_val;
    }
    // SAFETY: Bounds checked above; `fast_pats` and `fast_slices` are disjoint allocations.
    let (fp, src) = unsafe {
        (
            &mut *bridge.fast_pats_ptr.add(pidx),
            *bridge.slices_ptr.add(src_idx),
        )
    };
    let lit_len = fp.lit_len;
    if (src.len as usize) < lit_len {
        return src_val;
    }
    let keep_len = (src.len as usize) - lit_len;
    // SAFETY: `src` borrows an immutable pinned `bytes_slots[origin]` and `lit_ptr` borrows
    // the live `CompiledPattern::Literal` inside `patterns`.
    let matched = unsafe {
        let src_bytes = src.as_bytes();
        let lit = std::slice::from_raw_parts(fp.lit_ptr, lit_len);
        &src_bytes[keep_len..] == lit
    };
    if !matched {
        return src_val;
    }
    let use_b = fp.toggle != 0;
    fp.toggle = u8::from(!use_b);
    let dst_idx = if use_b { fp.slot_b } else { fp.slot_a };
    // SAFETY: `invoke_osr` asserted `slot_a`/`slot_b < slices_len`.
    unsafe {
        *bridge.slices_ptr.add(dst_idx) = FastSlice {
            ptr: src.ptr,
            len: keep_len as u32,
            origin: src.origin,
        };
    }
    dst_idx as i64
}

extern "C" fn osh_rt_trim_fast(
    ctx_ptr: *mut JitExecCtx,
    src_val: i64,
    pat_idx: i64,
    side: i64,
    longest: i64,
) -> i64 {
    // SAFETY: `invoke_osr` supplies a valid `JitExecCtx` whose `state_ptr` points to a
    // uniquely borrowed `OsrTrimBridge` alive for the entire duration of the JIT call.
    let bridge = unsafe {
        let ctx = &*ctx_ptr;
        &mut *ctx.state_ptr.cast::<OsrTrimBridge<'_>>()
    };

    let src_idx = src_val as usize;
    let pidx = pat_idx as usize;
    if src_idx >= bridge.slices_len || pidx >= bridge.fast_pats_len {
        return src_val;
    }
    let pat_slot = &bridge.patterns[pidx];
    // SAFETY: `src_idx < slices_len` verified above.
    let src = unsafe { *bridge.slices_ptr.add(src_idx) };
    let is_longest = longest != 0;
    // SAFETY: `src` borrows an immutable pinned `bytes_slots[origin]`.
    let bytes = unsafe { src.as_bytes() };

    let range = if side == 0 {
        trim_prefix_range(&pat_slot.pattern, bytes, is_longest)
    } else {
        trim_suffix_range(&pat_slot.pattern, bytes, is_longest)
    };
    let Some((start, new_len)) = range else {
        return src_val;
    };

    // SAFETY: `pidx < fast_pats_len` verified above, `start + new_len <= src.len`, and
    // `slot_a`/`slot_b < slices_len` asserted in `invoke_osr`.
    unsafe {
        let fp = &mut *bridge.fast_pats_ptr.add(pidx);
        let use_b = fp.toggle != 0;
        fp.toggle = u8::from(!use_b);
        let dst_idx = if use_b { fp.slot_b } else { fp.slot_a };
        let new_ptr = if new_len == 0 {
            src.ptr
        } else {
            src.ptr.add(start)
        };
        *bridge.slices_ptr.add(dst_idx) = FastSlice {
            ptr: new_ptr,
            len: new_len as u32,
            origin: src.origin,
        };
        dst_idx as i64
    }
}

/// Returns `Some((start_offset, new_len))` within `bytes` if prefix trim modifies `bytes`,
/// or `None` when the pattern does not match (caller reuses `src` handle directly).
fn trim_prefix_range(pat: &CompiledPattern, bytes: &[u8], longest: bool) -> Option<(usize, usize)> {
    match pat {
        CompiledPattern::Literal(lit) => {
            let l = lit.as_bytes();
            bytes
                .starts_with(l)
                .then_some((l.len(), bytes.len() - l.len()))
        }
        CompiledPattern::PrefixWildcard { suffix } => {
            let suf = suffix.as_bytes();
            if suf.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = if longest {
                rfind_subslice(bytes, suf)?
            } else {
                find_subslice(bytes, suf)?
            };
            let start = idx + suf.len();
            Some((start, bytes.len() - start))
        }
        CompiledPattern::SuffixWildcard { prefix } => {
            let pre = prefix.as_bytes();
            if !bytes.starts_with(pre) {
                return None;
            }
            if longest {
                Some((0, 0))
            } else {
                Some((pre.len(), bytes.len() - pre.len()))
            }
        }
        CompiledPattern::Contains(mid) => {
            let m = mid.as_bytes();
            if m.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = find_subslice(bytes, m)?;
            if longest {
                Some((0, 0))
            } else {
                let start = idx + m.len();
                Some((start, bytes.len() - start))
            }
        }
        CompiledPattern::Glob(_) => None,
    }
}

/// Returns `Some((0, new_len))` within `bytes` if suffix trim modifies `bytes`,
/// or `None` when the pattern does not match.
fn trim_suffix_range(pat: &CompiledPattern, bytes: &[u8], longest: bool) -> Option<(usize, usize)> {
    match pat {
        CompiledPattern::Literal(lit) => {
            let l = lit.as_bytes();
            bytes.ends_with(l).then_some((0, bytes.len() - l.len()))
        }
        CompiledPattern::PrefixWildcard { suffix } => {
            let suf = suffix.as_bytes();
            if suf.is_empty() {
                return longest.then_some((0, 0));
            }
            if !bytes.ends_with(suf) {
                return None;
            }
            if longest {
                Some((0, 0))
            } else {
                Some((0, bytes.len() - suf.len()))
            }
        }
        CompiledPattern::SuffixWildcard { prefix } => {
            let pre = prefix.as_bytes();
            if pre.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = if longest {
                find_subslice(bytes, pre)?
            } else {
                rfind_subslice(bytes, pre)?
            };
            Some((0, idx))
        }
        CompiledPattern::Contains(mid) => {
            let m = mid.as_bytes();
            if m.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = rfind_subslice(bytes, m)?;
            if longest {
                Some((0, 0))
            } else {
                Some((0, idx))
            }
        }
        CompiledPattern::Glob(_) => None,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(haystack.len());
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use osh_core::{DialectId, Interner, SourceId, Span};
    use osh_mir::{
        CmpOp, DeoptPoint, LocalSlotMeta, MirBuilder, MirFuncId, MirTy, TrimSide, optimize_mir,
    };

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
            &raw const epoch,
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
}
