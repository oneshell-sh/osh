//! Safe OSR runtime bridge and `extern "C"` leaf helper trampoline for `osh-jit-forge`.
//!
//! Keeps all raw-pointer dereferences inside this audited crate so `osh-vm` remains
//! `#![forbid(unsafe_code)]`.

use std::ffi::c_void;
use std::ptr;

use osh_core::SmallBytes;
use osh_mir::CompiledPattern;

use crate::abi::{CompiledJitEntry, JitExecCtx, JitExitCode, RT_TRIM_FAST_SYMBOL, RuntimeHelpers};

/// Stack-allocated ping-pong toggle capacity before falling back to a heap `Vec`.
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

#[repr(C)]
struct OsrTrimBridge<'a> {
    bytes_slots: &'a mut [SmallBytes],
    patterns: &'a [OsrPatternSlot],
    toggle: &'a mut [u8],
}

/// Returns the default [`RuntimeHelpers`] table with the built-in `osh_rt_trim_fast` leaf helper.
#[must_use]
pub fn default_runtime_helpers() -> RuntimeHelpers {
    RuntimeHelpers::new().register(RT_TRIM_FAST_SYMBOL, osh_rt_trim_fast as *const ())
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
    let mut inline_toggle = [0u8; INLINE_TOGGLE_CAP];
    let mut heap_toggle = Vec::new();
    let toggle: &mut [u8] = if patterns.len() <= INLINE_TOGGLE_CAP {
        &mut inline_toggle[..patterns.len()]
    } else {
        heap_toggle.resize(patterns.len(), 0);
        &mut heap_toggle
    };

    let mut bridge = OsrTrimBridge {
        bytes_slots,
        patterns,
        toggle,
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

    let exit = entry.invoke(&mut ctx);
    OsrOutcome {
        exit,
        deopt_id: ctx.deopt_id,
        last_status: ctx.last_status,
    }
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
    let pat_slot = &bridge.patterns[pidx];
    let src = &bridge.bytes_slots[src_idx];
    let is_longest = longest != 0;

    let trimmed = if side == 0 {
        trim_prefix_fast(&pat_slot.pattern, src, is_longest)
    } else {
        trim_suffix_fast(&pat_slot.pattern, src, is_longest)
    };

    let use_b = bridge.toggle[pidx] != 0;
    bridge.toggle[pidx] = u8::from(!use_b);
    let dst_idx = if use_b {
        pat_slot.slot_b
    } else {
        pat_slot.slot_a
    };
    bridge.bytes_slots[dst_idx] = trimmed;
    dst_idx as i64
}

fn trim_prefix_fast(pat: &CompiledPattern, text: &SmallBytes, longest: bool) -> SmallBytes {
    let bytes = text.as_bytes();
    match pat {
        CompiledPattern::Literal(lit) => text
            .strip_prefix_bytes(lit.as_bytes())
            .unwrap_or_else(|| text.clone()),
        CompiledPattern::PrefixWildcard { suffix } => {
            let suf = suffix.as_bytes();
            if suf.is_empty() {
                return if longest {
                    SmallBytes::empty()
                } else {
                    text.clone()
                };
            }
            let found = if longest {
                rfind_subslice(bytes, suf)
            } else {
                find_subslice(bytes, suf)
            };
            match found {
                Some(idx) => text.slice(idx + suf.len()..),
                None => text.clone(),
            }
        }
        CompiledPattern::SuffixWildcard { prefix } => {
            let pre = prefix.as_bytes();
            if !bytes.starts_with(pre) {
                return text.clone();
            }
            if longest {
                SmallBytes::empty()
            } else {
                text.strip_prefix_bytes(pre).unwrap_or_else(|| text.clone())
            }
        }
        CompiledPattern::Contains(mid) => {
            let m = mid.as_bytes();
            if m.is_empty() {
                return if longest {
                    SmallBytes::empty()
                } else {
                    text.clone()
                };
            }
            match find_subslice(bytes, m) {
                Some(_) if longest => SmallBytes::empty(),
                Some(idx) => text.slice(idx + m.len()..),
                None => text.clone(),
            }
        }
        CompiledPattern::Glob(_) => text.clone(),
    }
}

fn trim_suffix_fast(pat: &CompiledPattern, text: &SmallBytes, longest: bool) -> SmallBytes {
    let bytes = text.as_bytes();
    match pat {
        CompiledPattern::Literal(lit) => text
            .strip_suffix_bytes(lit.as_bytes())
            .unwrap_or_else(|| text.clone()),
        CompiledPattern::PrefixWildcard { suffix } => {
            let suf = suffix.as_bytes();
            if suf.is_empty() {
                return if longest {
                    SmallBytes::empty()
                } else {
                    text.clone()
                };
            }
            if !bytes.ends_with(suf) {
                return text.clone();
            }
            if longest {
                SmallBytes::empty()
            } else {
                text.strip_suffix_bytes(suf).unwrap_or_else(|| text.clone())
            }
        }
        CompiledPattern::SuffixWildcard { prefix } => {
            let pre = prefix.as_bytes();
            if pre.is_empty() {
                return if longest {
                    SmallBytes::empty()
                } else {
                    text.clone()
                };
            }
            let found = if longest {
                find_subslice(bytes, pre)
            } else {
                rfind_subslice(bytes, pre)
            };
            match found {
                Some(idx) => text.slice(..idx),
                None => text.clone(),
            }
        }
        CompiledPattern::Contains(mid) => {
            let m = mid.as_bytes();
            if m.is_empty() {
                return if longest {
                    SmallBytes::empty()
                } else {
                    text.clone()
                };
            }
            match rfind_subslice(bytes, m) {
                Some(_) if longest => SmallBytes::empty(),
                Some(idx) => text.slice(..idx),
                None => text.clone(),
            }
        }
        CompiledPattern::Glob(_) => text.clone(),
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
