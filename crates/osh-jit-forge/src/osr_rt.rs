//! Safe OSR runtime bridge and `extern "C"` leaf helper registration for `osh-jit-forge`.
//!
//! Keeps all raw-pointer dereferences inside this audited crate so `osh-vm` remains
//! `#![forbid(unsafe_code)]`.

mod buf;
mod helpers;
#[cfg(test)]
mod tests;

use std::ffi::c_void;
use std::fmt;
use std::ptr;

use osh_core::SmallBytes;
use osh_mir::CompiledPattern;
use rustc_hash::FxHashMap;

use crate::abi::{
    CompiledJitEntry, JitExecCtx, JitExitCode, RT_ARRAY_GET_SYMBOL, RT_ASSOC_EXISTS_SYMBOL,
    RT_ASSOC_GET_SYMBOL, RT_ASSOC_SET_SYMBOL, RT_BYTES_COPY_SYMBOL, RT_BYTES_EQ_SYMBOL,
    RT_PATTERN_MATCH_SYMBOL, RT_TRIM_FAST_SYMBOL, RT_TRIM_LIT_PREFIX_SYMBOL,
    RT_TRIM_LIT_SUFFIX_SYMBOL, RuntimeHelpers,
};
use crate::osr_rt::buf::{SmallBytesBuf, StackOrVec};
use crate::osr_rt::helpers::{
    osh_rt_array_get, osh_rt_assoc_exists, osh_rt_assoc_get, osh_rt_assoc_set, osh_rt_bytes_copy,
    osh_rt_bytes_eq, osh_rt_pattern_match, osh_rt_trim_fast, osh_rt_trim_lit_prefix,
    osh_rt_trim_lit_suffix,
};

/// Number of scratch slots reserved for transient `ArrayGet` / `AssocGet` expression results.
const SCRATCH_CAP: usize = 32;

/// Number of ping-pong slots allocated per written byte-string variable for `BytesCopy`.
pub(super) const VAR_POOL_WIDTH: usize = 3;

/// Shift count for indexing 16-byte [`FastSlice`] entries (`index << 4`).
pub(crate) const FAST_SLICE_SHIFT: i64 = 4;

/// Byte offset of `FastSlice::ptr` (`*const u8`) inside a 16-byte [`FastSlice`].
pub(crate) const FAST_SLICE_PTR_OFFSET: i32 = std::mem::offset_of!(FastSlice, ptr) as i32;

/// Byte offset of `FastSlice::len` (`u32`) inside a 16-byte [`FastSlice`].
pub(crate) const FAST_SLICE_LEN_OFFSET: i32 = std::mem::offset_of!(FastSlice, len) as i32;

/// Byte offset of `FastSlice::_pad` (`u32` root-origin tag) inside a 16-byte [`FastSlice`].
pub(crate) const FAST_SLICE_PAD_OFFSET: i32 = std::mem::offset_of!(FastSlice, _pad) as i32;

/// Root-origin tag bits packed into `FastSlice::_pad` so inline JIT `TrimFast` skips `origins`.
pub(super) const FAST_SLICE_TAG_MASK: u32 = 0xC000_0000;
pub(super) const FAST_SLICE_PAYLOAD_MASK: u32 = 0x3FFF_FFFF;
pub(super) const FAST_SLICE_TAG_LITERAL: u32 = 0x4000_0000;
pub(super) const FAST_SLICE_TAG_INIT_VAR: u32 = 0x8000_0000;
pub(super) const FAST_SLICE_TAG_OWNED: u32 = u32::MAX;

/// Byte stride and field offsets of [`FastPatEntry`] for inline JIT `TrimFast` ping-ponging.
pub(crate) const FAST_PAT_SIZE: i64 = std::mem::size_of::<FastPatEntry>() as i64;
pub(crate) const FAST_PAT_SLOT_A_OFFSET: i32 = std::mem::offset_of!(FastPatEntry, slot_a) as i32;
pub(crate) const FAST_PAT_SLOT_B_OFFSET: i32 = std::mem::offset_of!(FastPatEntry, slot_b) as i32;
pub(crate) const FAST_PAT_TOGGLE_OFFSET: i32 = std::mem::offset_of!(FastPatEntry, toggle) as i32;

/// Byte offset of `OsrBridge::slices_ptr` inside `OsrBridge` (pointed to by `JitExecCtx::state_ptr`).
pub(crate) const OSR_BRIDGE_SLICES_PTR_OFFSET: i32 =
    std::mem::offset_of!(OsrBridge<'static>, slices_ptr) as i32;

/// Byte offset of `OsrBridge::fast_pats_ptr` inside `OsrBridge`.
pub(crate) const OSR_BRIDGE_FAST_PATS_PTR_OFFSET: i32 =
    std::mem::offset_of!(OsrBridge<'static>, fast_pats_ptr) as i32;

const _: () = {
    assert!(std::mem::size_of::<FastSlice>() == 16);
    assert!(FAST_SLICE_PTR_OFFSET == 0);
    assert!(FAST_SLICE_LEN_OFFSET == 8);
    assert!(FAST_SLICE_PAD_OFFSET == 12);
    assert!(OSR_BRIDGE_SLICES_PTR_OFFSET == 0);
};

/// Outcome returned by [`invoke_osr`] and [`invoke_osr_ext`] after a native Forge OSR entry exits.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct OsrOutcome {
    pub exit: JitExitCode,
    pub deopt_id: u32,
    pub last_status: i32,
}

impl OsrOutcome {
    /// Creates a deopt outcome with zeroed `deopt_id` and `last_status`.
    #[inline]
    #[must_use]
    pub const fn deopt(exit: JitExitCode) -> Self {
        Self {
            exit,
            deopt_id: 0,
            last_status: 0,
        }
    }
}

/// Precompiled pattern descriptor paired with ping-pong output slots for `TrimFast`.
#[derive(Clone, Debug)]
pub struct OsrPatternSlot {
    pub pattern: CompiledPattern,
    pub slot_a: usize,
    pub slot_b: usize,
}

/// Host callback used to evaluate full shell glob patterns (e.g. via `osh-pattern`).
pub type OsrGlobMatcher<'a> = &'a dyn Fn(usize, &[u8]) -> bool;

/// Safe execution environment passed to [`invoke_osr_ext`] by the Tier-1 VM.
pub struct OsrRuntimeEnv<'a> {
    pub local_slots: &'a mut [u64],
    pub literals: &'a [SmallBytes],
    pub bytes_vars: &'a mut [SmallBytes],
    pub bytes_var_local_slots: &'a [u16],
    pub patterns: &'a [OsrPatternSlot],
    pub glob_matcher: Option<OsrGlobMatcher<'a>>,
    pub nocase: bool,
    pub strip_nuls: bool,
    pub arrays: &'a [&'a [SmallBytes]],
    pub assoc_maps: &'a mut [Box<FxHashMap<SmallBytes, SmallBytes>>],
    /// Borrowed async-signal-safe pending-signal bitmask for Forge JIT safepoint loads.
    pub pending_signals: &'a std::sync::atomic::AtomicU64,
    /// Borrowed active scope epoch counter for `GuardEpoch` checks.
    pub scope_epoch: &'a u64,
}

impl fmt::Debug for OsrRuntimeEnv<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsrRuntimeEnv")
            .field("local_slots_len", &self.local_slots.len())
            .field("literals_len", &self.literals.len())
            .field("bytes_vars_len", &self.bytes_vars.len())
            .field("patterns_len", &self.patterns.len())
            .field("arrays_len", &self.arrays.len())
            .field("assoc_maps_len", &self.assoc_maps.len())
            .field("nocase", &self.nocase)
            .field("strip_nuls", &self.strip_nuls)
            .finish()
    }
}

/// 16-byte C-ABI byte-slice view indexed directly by native code (`BytesLen`) and helpers.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct FastSlice {
    pub(super) ptr: *const u8,
    pub(super) len: u32,
    pub(super) _pad: u32,
}

impl FastSlice {
    const EMPTY: Self = Self {
        ptr: ptr::null(),
        len: 0,
        _pad: 0,
    };

    #[inline]
    pub(super) unsafe fn as_bytes(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: Caller guarantees `ptr..ptr+len` borrows a live pinned backing slice.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum SliceOrigin {
    Empty,
    Literal(u32),
    InitVar(u32),
    Array { arr_idx: u32, elem_idx: u32 },
    Owned,
}

#[derive(Copy, Clone)]
#[repr(C)]
pub(super) struct FastPatEntry {
    pub(super) lit_ptr: *const u8,
    pub(super) lit_len: usize,
    pub(super) slot_a: usize,
    pub(super) slot_b: usize,
    pub(super) toggle: u8,
}

impl FastPatEntry {
    fn from_pattern(pat: &CompiledPattern, slot_a: usize, slot_b: usize) -> Self {
        let (lit_ptr, lit_len) = match pat {
            CompiledPattern::Literal(lit) => (lit.as_bytes().as_ptr(), lit.len()),
            _ => (ptr::dangling(), 0),
        };
        Self {
            lit_ptr,
            lit_len,
            slot_a,
            slot_b,
            toggle: 0,
        }
    }
}

fn validate_bytes_handles(local_slots: &[u64], indices: &[u16], total_slices: usize) -> bool {
    indices.iter().all(|&lslot| {
        local_slots
            .get(lslot as usize)
            .is_some_and(|&h| (h as usize) < total_slices)
    })
}

fn fill_tagged_slices(
    dst: &mut [FastSlice],
    origins: &mut [SliceOrigin],
    src: &[SmallBytes],
    tag: u32,
    mk_origin: fn(u32) -> SliceOrigin,
) -> bool {
    for (i, sb) in src.iter().enumerate() {
        let b = sb.as_bytes();
        let Ok(len) = u32::try_from(b.len()) else {
            return false;
        };
        dst[i] = FastSlice {
            ptr: b.as_ptr(),
            len,
            _pad: tag | (i as u32),
        };
        origins[i] = mk_origin(i as u32);
    }
    true
}

#[repr(C)]
pub(super) struct OsrBridge<'a> {
    pub(super) slices_ptr: *mut FastSlice,
    pub(super) slices_len: usize,
    pub(super) fast_pats_ptr: *mut FastPatEntry,
    pub(super) fast_pats_len: usize,
    pub(super) patterns: &'a [OsrPatternSlot],
    pub(super) glob_matcher: Option<OsrGlobMatcher<'a>>,
    pub(super) nocase: bool,
    pub(super) strip_nuls: bool,
    pub(super) literals: &'a [SmallBytes],
    pub(super) init_bytes: &'a [SmallBytes],
    pub(super) arrays: &'a [&'a [SmallBytes]],
    pub(super) assoc_maps: &'a mut [Box<FxHashMap<SmallBytes, SmallBytes>>],
    pub(super) origins: &'a mut [SliceOrigin],
    pub(super) owned_slots: &'a mut [SmallBytes],
    pub(super) slot_to_pool_base: &'a [u32],
    pub(super) scratch_base: usize,
    pub(super) scratch_cap: usize,
    pub(super) scratch_cursor: usize,
    pub(super) empty_slot_idx: usize,
}

impl OsrBridge<'_> {
    #[inline]
    pub(super) fn write_owned(&mut self, dst_idx: usize, val: SmallBytes) -> bool {
        if dst_idx >= self.slices_len
            || dst_idx >= self.owned_slots.len()
            || dst_idx >= self.origins.len()
        {
            return false;
        }
        let Ok(len) = u32::try_from(val.len()) else {
            // SAFETY: `dst_idx < self.slices_len` verified above.
            unsafe {
                *self.slices_ptr.add(dst_idx) = FastSlice::EMPTY;
            }
            self.origins[dst_idx] = SliceOrigin::Empty;
            return false;
        };
        self.owned_slots[dst_idx] = val;
        let b = self.owned_slots[dst_idx].as_bytes();
        // SAFETY: `dst_idx < self.slices_len` verified above; `owned_slots` is
        // fixed-length and never reallocated during `entry.invoke`, so `b.as_ptr()` stays pinned.
        unsafe {
            *self.slices_ptr.add(dst_idx) = FastSlice {
                ptr: b.as_ptr(),
                len,
                _pad: FAST_SLICE_TAG_OWNED,
            };
        }
        self.origins[dst_idx] = SliceOrigin::Owned;
        true
    }

    #[inline]
    pub(super) fn write_trimmed(
        &mut self,
        dst_idx: usize,
        src_idx: usize,
        start: usize,
        new_len: usize,
    ) {
        if dst_idx >= self.slices_len
            || src_idx >= self.slices_len
            || dst_idx >= self.origins.len()
            || src_idx >= self.origins.len()
        {
            return;
        }
        if new_len == 0 {
            // SAFETY: `dst_idx < self.slices_len`.
            unsafe {
                *self.slices_ptr.add(dst_idx) = FastSlice::EMPTY;
            }
            self.origins[dst_idx] = SliceOrigin::Empty;
            return;
        }
        if crate::osr_rt::helpers::is_slot_owned(self, src_idx) {
            let Some(end) = start.checked_add(new_len) else {
                return;
            };
            let Some(sliced) = self.owned_slots[src_idx].try_slice(start..end) else {
                return;
            };
            let _ = self.write_owned(dst_idx, sliced);
            return;
        }
        let Ok(len_u32) = u32::try_from(new_len) else {
            return;
        };
        // SAFETY: `src_idx` and `dst_idx` are in bounds; verify `start + new_len <= src.len`
        // before offsetting `src.ptr`.
        let src_fs = unsafe {
            let src = *self.slices_ptr.add(src_idx);
            let Some(end) = start.checked_add(new_len) else {
                return;
            };
            if end > src.len as usize {
                return;
            }
            *self.slices_ptr.add(dst_idx) = FastSlice {
                ptr: src.ptr.add(start),
                len: len_u32,
                _pad: src._pad,
            };
            src
        };
        self.origins[dst_idx] = crate::osr_rt::helpers::effective_origin(self, src_idx, src_fs);
    }

    #[inline]
    pub(super) fn alloc_scratch_slot(&mut self) -> usize {
        let idx = self.scratch_base + self.scratch_cursor;
        self.scratch_cursor += 1;
        if self.scratch_cursor >= self.scratch_cap {
            self.scratch_cursor = 0;
        }
        idx
    }

    pub(super) fn materialize_slice(&self, idx: usize) -> SmallBytes {
        if idx >= self.slices_len || idx >= self.origins.len() {
            return SmallBytes::empty();
        }
        // SAFETY: `idx < self.slices_len` verified above.
        let fs = unsafe { *self.slices_ptr.add(idx) };
        if fs.len == 0 {
            return SmallBytes::empty();
        }
        let tag = fs._pad & FAST_SLICE_TAG_MASK;
        let payload = (fs._pad & FAST_SLICE_PAYLOAD_MASK) as usize;
        if tag == FAST_SLICE_TAG_LITERAL {
            return self
                .literals
                .get(payload)
                .map_or_else(SmallBytes::empty, |sb| slice_from_origin(sb, fs));
        }
        if tag == FAST_SLICE_TAG_INIT_VAR {
            return self
                .init_bytes
                .get(payload)
                .map_or_else(SmallBytes::empty, |sb| slice_from_origin(sb, fs));
        }
        match self.origins[idx] {
            SliceOrigin::Empty => SmallBytes::empty(),
            SliceOrigin::Owned => self
                .owned_slots
                .get(idx)
                .cloned()
                .unwrap_or_else(SmallBytes::empty),
            SliceOrigin::Literal(li) => self
                .literals
                .get(li as usize)
                .map_or_else(SmallBytes::empty, |sb| slice_from_origin(sb, fs)),
            SliceOrigin::InitVar(vi) => self
                .init_bytes
                .get(vi as usize)
                .map_or_else(SmallBytes::empty, |sb| slice_from_origin(sb, fs)),
            SliceOrigin::Array { arr_idx, elem_idx } => self
                .arrays
                .get(arr_idx as usize)
                .and_then(|arr| arr.get(elem_idx as usize))
                .map_or_else(SmallBytes::empty, |sb| slice_from_origin(sb, fs)),
        }
    }
}

fn slice_from_origin(orig: &SmallBytes, fs: FastSlice) -> SmallBytes {
    if fs.len == 0 {
        return SmallBytes::empty();
    }
    let orig_bytes = orig.as_bytes();
    let base_ptr = orig_bytes.as_ptr() as usize;
    let start = (fs.ptr as usize).saturating_sub(base_ptr);
    let Some(end) = start.checked_add(fs.len as usize) else {
        return SmallBytes::empty();
    };
    if start == 0 && end == orig_bytes.len() {
        orig.clone()
    } else {
        orig.try_slice(start..end).unwrap_or_else(SmallBytes::empty)
    }
}

/// Returns the default [`RuntimeHelpers`] table with all built-in OSR runtime helpers.
#[must_use]
pub fn default_runtime_helpers() -> RuntimeHelpers {
    // SAFETY: Every registered pointer is a crate-internal `extern "C"` leaf helper whose ABI
    // signature and `OsrBridge` expectations match the corresponding `RT_*_SYMBOL` declaration.
    unsafe {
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
            .register(RT_BYTES_EQ_SYMBOL, osh_rt_bytes_eq as *const ())
            .register(RT_PATTERN_MATCH_SYMBOL, osh_rt_pattern_match as *const ())
            .register(RT_BYTES_COPY_SYMBOL, osh_rt_bytes_copy as *const ())
            .register(RT_ARRAY_GET_SYMBOL, osh_rt_array_get as *const ())
            .register(RT_ASSOC_GET_SYMBOL, osh_rt_assoc_get as *const ())
            .register(RT_ASSOC_SET_SYMBOL, osh_rt_assoc_set as *const ())
            .register(RT_ASSOC_EXISTS_SYMBOL, osh_rt_assoc_exists as *const ())
    }
}

/// Returns `true` when `pat` is a specialized fast-path pattern supported by `osh_rt_trim_fast`.
#[inline]
#[must_use]
pub const fn is_fast_trim_pattern(pat: &CompiledPattern) -> bool {
    !matches!(pat, CompiledPattern::Glob(_))
}

/// Invokes a compiled Forge OSR entry against the full safe [`OsrRuntimeEnv`] (literals,
/// byte variables, precompiled patterns, read-only dense arrays, and mutable associative arrays).
///
/// Validates slice capacities, local-slot bounds, and initial byte-slice handles before calling
/// into native code; returns [`JitExitCode::DeoptRuntimeError`] if any invariant fails.
pub fn invoke_osr_ext(entry: &dyn CompiledJitEntry, env: &mut OsrRuntimeEnv<'_>) -> OsrOutcome {
    if env.local_slots.len() < entry.required_local_slots()
        || env.literals.len() < entry.required_literals()
        || env.patterns.len() < entry.required_patterns()
        || env.bytes_vars.len() != env.bytes_var_local_slots.len()
    {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    let lit_len = env.literals.len();
    let var_len = env.bytes_vars.len();
    let pat_len = env.patterns.len();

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
        || !validate_bytes_handles(env.local_slots, entry.bytes_local_slots(), total_slices)
    {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    const STACK_SLICES: usize = 64;
    let mut fast_slices =
        StackOrVec::<FastSlice, STACK_SLICES>::filled(FastSlice::EMPTY, total_slices);
    let mut origins =
        StackOrVec::<SliceOrigin, STACK_SLICES>::filled(SliceOrigin::Empty, total_slices);
    let mut owned_slots = if env.assoc_maps.is_empty() {
        SmallBytesBuf::<STACK_SLICES>::empty()
    } else {
        SmallBytesBuf::<STACK_SLICES>::filled_empty(total_slices)
    };

    if !fill_tagged_slices(
        &mut fast_slices[..lit_len],
        &mut origins[..lit_len],
        env.literals,
        FAST_SLICE_TAG_LITERAL,
        SliceOrigin::Literal,
    ) || !fill_tagged_slices(
        &mut fast_slices[lit_len..lit_len + var_len],
        &mut origins[lit_len..lit_len + var_len],
        env.bytes_vars,
        FAST_SLICE_TAG_INIT_VAR,
        SliceOrigin::InitVar,
    ) {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    let empty_pat = FastPatEntry {
        lit_ptr: ptr::dangling(),
        lit_len: 0,
        slot_a: 0,
        slot_b: 0,
        toggle: 0,
    };
    let mut fast_pats = StackOrVec::<FastPatEntry, 8>::from_iter_exact(
        env.patterns.iter().enumerate().map(|(idx, pat)| {
            let slot_a = pat_base + idx * 2;
            FastPatEntry::from_pattern(&pat.pattern, slot_a, slot_a + 1)
        }),
        empty_pat,
    );

    let mut slot_to_pool_base = if var_len == 0 {
        StackOrVec::<u32, 32>::filled(u32::MAX, 0)
    } else {
        let mut tbl = StackOrVec::<u32, 32>::filled(u32::MAX, env.local_slots.len());
        for (v, &lslot) in env.bytes_var_local_slots.iter().enumerate() {
            tbl[lslot as usize] = (pool_base + v * VAR_POOL_WIDTH) as u32;
        }
        tbl
    };

    let exit;
    let deopt_id;
    let last_status;
    let mut materialized = SmallBytesBuf::<16>::filled_empty(var_len);
    {
        let init_bytes: &[SmallBytes] = env.bytes_vars;
        let mut bridge = OsrBridge {
            slices_ptr: fast_slices.as_mut_ptr(),
            slices_len: total_slices,
            fast_pats_ptr: fast_pats.as_mut_ptr(),
            fast_pats_len: pat_len,
            patterns: env.patterns,
            glob_matcher: env.glob_matcher,
            nocase: env.nocase,
            strip_nuls: env.strip_nuls,
            literals: env.literals,
            init_bytes,
            arrays: env.arrays,
            assoc_maps: env.assoc_maps,
            origins: &mut origins,
            owned_slots: owned_slots.as_mut_slice(),
            slot_to_pool_base: &mut slot_to_pool_base,
            scratch_base,
            scratch_cap: SCRATCH_CAP,
            scratch_cursor: 0,
            empty_slot_idx,
        };

        let mut ctx = JitExecCtx {
            state_ptr: ptr::from_mut(&mut bridge).cast::<c_void>(),
            world_ptr: ptr::null_mut(),
            pending_signals_ptr: env.pending_signals.as_ptr().cast_const(),
            scope_epoch_ptr: ptr::from_ref(env.scope_epoch),
            local_slots_ptr: env.local_slots.as_mut_ptr(),
            deopt_id: 0,
            last_status: 0,
        };

        // SAFETY: Validated `local_slots.len() >= entry.required_local_slots()`,
        // `literals.len() >= entry.required_literals()`, `patterns.len() >= entry.required_patterns()`,
        // all bytes local-slot handles `< total_slices`, `scope_epoch` is a live `&u64`,
        // `pending_signals` is a live `&AtomicU64`, and `bridge` lives for the call duration.
        exit = unsafe { entry.invoke(&mut ctx) };
        deopt_id = ctx.deopt_id;
        last_status = ctx.last_status;

        let mat_slice = materialized.as_mut_slice();
        for (v, dst) in mat_slice.iter_mut().enumerate() {
            let lslot = env.bytes_var_local_slots[v] as usize;
            let handle = env.local_slots[lslot] as usize;
            *dst = bridge.materialize_slice(handle);
        }
    }

    for (v, sb) in materialized.as_mut_slice().iter_mut().enumerate() {
        env.bytes_vars[v] = std::mem::take(sb);
    }

    OsrOutcome {
        exit,
        deopt_id,
        last_status,
    }
}

/// Legacy OSR entry wrapper over flat `bytes_slots` + `patterns` slices.
///
/// Validates slice capacities, pattern ping-pong indices, byte-slot handles, and pointer
/// alignment before entering native code; returns [`JitExitCode::DeoptRuntimeError`] if any
/// invariant fails.
pub fn invoke_osr(
    entry: &dyn CompiledJitEntry,
    local_slots: &mut [u64],
    bytes_slots: &mut [SmallBytes],
    patterns: &[OsrPatternSlot],
    pending_signals: &std::sync::atomic::AtomicU64,
    scope_epoch: &u64,
) -> OsrOutcome {
    if local_slots.len() < entry.required_local_slots()
        || patterns.len() < entry.required_patterns()
    {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    let bytes_len = bytes_slots.len();
    let Some(total_slices) = bytes_len.checked_add(SCRATCH_CAP + 1) else {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    };
    let empty_slot_idx = bytes_len + SCRATCH_CAP;

    if entry.required_literals() > total_slices
        || !validate_bytes_handles(local_slots, entry.bytes_local_slots(), total_slices)
        || patterns
            .iter()
            .any(|p| p.slot_a >= bytes_len || p.slot_b >= bytes_len)
        || bytes_len > FAST_SLICE_PAYLOAD_MASK as usize
    {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }
    let mut fast_slices = vec![FastSlice::EMPTY; total_slices];
    let mut origins = vec![SliceOrigin::Empty; total_slices];
    let mut owned_slots = vec![SmallBytes::empty(); total_slices];

    if !fill_tagged_slices(
        &mut fast_slices[..bytes_len],
        &mut origins[..bytes_len],
        bytes_slots,
        FAST_SLICE_TAG_INIT_VAR,
        SliceOrigin::InitVar,
    ) {
        return OsrOutcome::deopt(JitExitCode::DeoptRuntimeError);
    }

    let mut fast_pats: Vec<FastPatEntry> = patterns
        .iter()
        .map(|pat| {
            fast_slices[pat.slot_a] = FastSlice::EMPTY;
            fast_slices[pat.slot_b] = FastSlice::EMPTY;
            origins[pat.slot_a] = SliceOrigin::Empty;
            origins[pat.slot_b] = SliceOrigin::Empty;
            FastPatEntry::from_pattern(&pat.pattern, pat.slot_a, pat.slot_b)
        })
        .collect();

    let exit;
    let deopt_id;
    let last_status;
    let mut materialized: Vec<(usize, SmallBytes)> = Vec::with_capacity(patterns.len() * 2);
    {
        let init_bytes: &[SmallBytes] = bytes_slots;
        let mut empty_assocs: [Box<FxHashMap<SmallBytes, SmallBytes>>; 0] = [];
        let mut bridge = OsrBridge {
            slices_ptr: fast_slices.as_mut_ptr(),
            slices_len: total_slices,
            fast_pats_ptr: fast_pats.as_mut_ptr(),
            fast_pats_len: fast_pats.len(),
            patterns,
            glob_matcher: None,
            nocase: false,
            strip_nuls: false,
            literals: &[],
            init_bytes,
            arrays: &[],
            assoc_maps: &mut empty_assocs,
            origins: &mut origins,
            owned_slots: &mut owned_slots,
            slot_to_pool_base: &[],
            scratch_base: bytes_len,
            scratch_cap: SCRATCH_CAP,
            scratch_cursor: 0,
            empty_slot_idx,
        };

        let mut ctx = JitExecCtx {
            state_ptr: ptr::from_mut(&mut bridge).cast::<c_void>(),
            world_ptr: ptr::null_mut(),
            pending_signals_ptr: pending_signals.as_ptr().cast_const(),
            scope_epoch_ptr: ptr::from_ref(scope_epoch),
            local_slots_ptr: local_slots.as_mut_ptr(),
            deopt_id: 0,
            last_status: 0,
        };

        // SAFETY: Validated `local_slots.len() >= entry.required_local_slots()`,
        // `patterns.len() >= entry.required_patterns()`, all pattern slots and bytes handles are
        // in bounds, `scope_epoch` is a live `&u64`, `pending_signals` is a live `&AtomicU64`,
        // and `bridge` lives for the call duration.
        exit = unsafe { entry.invoke(&mut ctx) };
        deopt_id = ctx.deopt_id;
        last_status = ctx.last_status;

        for pat in patterns {
            for slot_idx in [pat.slot_a, pat.slot_b] {
                // SAFETY: `slot_idx < bytes_len < slices_len` verified above.
                let pad = unsafe { (*bridge.slices_ptr.add(slot_idx))._pad };
                if bridge.origins[slot_idx] != SliceOrigin::Empty || pad != 0 {
                    materialized.push((slot_idx, bridge.materialize_slice(slot_idx)));
                }
            }
        }
    }

    for (slot_idx, sb) in materialized {
        bytes_slots[slot_idx] = sb;
    }

    OsrOutcome {
        exit,
        deopt_id,
        last_status,
    }
}
