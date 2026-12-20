//! `extern "C"` leaf runtime helper trampolines invoked by Forge-compiled OSR machine code.

use crate::abi::{
    JitExecCtx, RT_ARRAY_COMMIT_SYMBOL, RT_ARRAY_GET_INT_SYMBOL, RT_ARRAY_GET_SYMBOL,
    RT_ARRAY_SET_SYMBOL, RT_ASSOC_EXISTS_SYMBOL, RT_ASSOC_GET_SYMBOL, RT_ASSOC_SET_SYMBOL,
    RT_BYTES_CONCAT_SYMBOL, RT_BYTES_COPY_SYMBOL, RT_BYTES_EQ_SYMBOL, RT_INT_TO_BYTES_SYMBOL,
    RT_PATTERN_MATCH_SYMBOL, RT_TRIM_FAST_SYMBOL, RT_TRIM_LIT_PREFIX_SYMBOL,
    RT_TRIM_LIT_SUFFIX_SYMBOL, RuntimeHelpers,
};
use crate::mir::CompiledPattern;
use crate::osr_ops::{
    match_compiled_pattern, resolve_dense_read_index, strip_nul_bytes, trim_prefix_range,
    trim_suffix_range,
};
use crate::osr_rt::arrays::{NOT_CANONICAL_INT, parse_element_int};
use crate::osr_rt::{FastSlice, OsrBridge, SliceOrigin, VAR_POOL_WIDTH};
use osh_core::SmallBytes;
use std::sync::Arc;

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
            .register(RT_ARRAY_GET_INT_SYMBOL, osh_rt_array_get_int as *const ())
            .register(RT_ARRAY_SET_SYMBOL, osh_rt_array_set as *const ())
            .register(RT_ARRAY_COMMIT_SYMBOL, osh_rt_array_commit as *const ())
            .register(RT_ASSOC_GET_SYMBOL, osh_rt_assoc_get as *const ())
            .register(RT_ASSOC_SET_SYMBOL, osh_rt_assoc_set as *const ())
            .register(RT_ASSOC_EXISTS_SYMBOL, osh_rt_assoc_exists as *const ())
            .register(RT_INT_TO_BYTES_SYMBOL, osh_rt_int_to_bytes as *const ())
            .register(RT_BYTES_CONCAT_SYMBOL, osh_rt_bytes_concat as *const ())
    }
}

/// Formats `n` as a canonical base-10 integer (shell `$((n))` output) into `buf`.
pub(super) fn format_i64(n: i64, buf: &mut [u8; 20]) -> &[u8] {
    let mut pos = buf.len();
    let mut v = n.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..]
}

pub(super) extern "C" fn osh_rt_int_to_bytes(ctx_ptr: *mut JitExecCtx, n: i64) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let mut buf = [0u8; 20];
    let val = SmallBytes::from_slice(format_i64(n, &mut buf));
    let dst_idx = bridge.alloc_scratch_slot();
    if !bridge.write_owned(dst_idx, val) {
        return bridge.empty_slot_idx as i64;
    }
    dst_idx as i64
}

pub(super) extern "C" fn osh_rt_bytes_concat(
    ctx_ptr: *mut JitExecCtx,
    lhs_val: i64,
    rhs_val: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let (lidx, ridx) = (lhs_val as usize, rhs_val as usize);
    if lidx >= bridge.slices_len || ridx >= bridge.slices_len {
        return bridge.empty_slot_idx as i64;
    }
    // SAFETY: Both indices are bounds-checked above and borrow live pinned slices; the bytes
    // are copied out before `alloc_scratch_slot` may recycle either operand's scratch slot.
    let joined = unsafe {
        let a = (*bridge.slices_ptr.add(lidx)).as_bytes();
        let b = (*bridge.slices_ptr.add(ridx)).as_bytes();
        let mut v = Vec::with_capacity(a.len() + b.len());
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        v
    };
    let dst_idx = bridge.alloc_scratch_slot();
    if !bridge.write_owned(dst_idx, SmallBytes::from(joined)) {
        return bridge.empty_slot_idx as i64;
    }
    dst_idx as i64
}

#[inline]
unsafe fn bridge_from_ctx<'a>(ctx_ptr: *mut JitExecCtx) -> &'a mut OsrBridge<'a> {
    // SAFETY: Caller guarantees `ctx_ptr` is the valid `JitExecCtx` passed by `invoke_osr*`
    // whose `state_ptr` uniquely borrows `OsrBridge` for the duration of the call.
    unsafe {
        let ctx = &*ctx_ptr;
        &mut *ctx.state_ptr.cast::<OsrBridge<'a>>()
    }
}

pub(super) extern "C" fn osh_rt_trim_lit_prefix(
    ctx_ptr: *mut JitExecCtx,
    src_val: i64,
    pat_idx: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` passes a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let src_idx = src_val as usize;
    let pidx = pat_idx as usize;
    if src_idx >= bridge.slices_len || pidx >= bridge.fast_pats_len || pidx >= bridge.patterns.len()
    {
        return src_val;
    }
    // SAFETY: Bounds verified above; `fast_pats` and `fast_slices` are disjoint allocations.
    let (lit_len, dst_idx, src) = unsafe {
        let fp = &mut *bridge.fast_pats_ptr.add(pidx);
        let src = *bridge.slices_ptr.add(src_idx);
        if (src.len as usize) < fp.lit_len {
            return src_val;
        }
        let matched = fp.lit_len == 0
            || &src.as_bytes()[..fp.lit_len] == std::slice::from_raw_parts(fp.lit_ptr, fp.lit_len);
        if !matched {
            return src_val;
        }
        let use_b = fp.toggle != 0;
        fp.toggle = u8::from(!use_b);
        let dst_idx = if use_b { fp.slot_b } else { fp.slot_a };
        (fp.lit_len, dst_idx, src)
    };
    let new_len = (src.len as usize) - lit_len;
    bridge.write_trimmed(dst_idx, src_idx, lit_len, new_len);
    dst_idx as i64
}

pub(super) extern "C" fn osh_rt_trim_lit_suffix(
    ctx_ptr: *mut JitExecCtx,
    src_val: i64,
    pat_idx: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` passes a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let src_idx = src_val as usize;
    let pidx = pat_idx as usize;
    if src_idx >= bridge.slices_len || pidx >= bridge.fast_pats_len || pidx >= bridge.patterns.len()
    {
        return src_val;
    }
    // SAFETY: Bounds verified above; `fast_pats` and `fast_slices` are disjoint allocations.
    let (keep_len, dst_idx) = unsafe {
        let fp = &mut *bridge.fast_pats_ptr.add(pidx);
        let src = *bridge.slices_ptr.add(src_idx);
        if (src.len as usize) < fp.lit_len {
            return src_val;
        }
        let keep_len = (src.len as usize) - fp.lit_len;
        let matched = fp.lit_len == 0
            || &src.as_bytes()[keep_len..] == std::slice::from_raw_parts(fp.lit_ptr, fp.lit_len);
        if !matched {
            return src_val;
        }
        let use_b = fp.toggle != 0;
        fp.toggle = u8::from(!use_b);
        let dst_idx = if use_b { fp.slot_b } else { fp.slot_a };
        (keep_len, dst_idx)
    };
    bridge.write_trimmed(dst_idx, src_idx, 0, keep_len);
    dst_idx as i64
}

pub(super) extern "C" fn osh_rt_trim_fast(
    ctx_ptr: *mut JitExecCtx,
    src_val: i64,
    pat_idx: i64,
    side: i64,
    longest: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let src_idx = src_val as usize;
    let pidx = pat_idx as usize;
    if src_idx >= bridge.slices_len || pidx >= bridge.fast_pats_len || pidx >= bridge.patterns.len()
    {
        return src_val;
    }
    // SAFETY: `src_idx < slices_len` verified above.
    let src = unsafe { *bridge.slices_ptr.add(src_idx) };
    let is_longest = longest != 0;
    // SAFETY: `src` borrows a pinned live slice inside `OsrBridge`.
    let bytes = unsafe { src.as_bytes() };
    let pat_slot = &bridge.patterns[pidx];

    let range = if side == 0 {
        trim_prefix_range(&pat_slot.pattern, bytes, is_longest)
    } else {
        trim_suffix_range(&pat_slot.pattern, bytes, is_longest)
    };
    let Some((start, new_len)) = range else {
        return src_val;
    };

    // SAFETY: `pidx < fast_pats_len` verified above.
    let dst_idx = unsafe {
        let fp = &mut *bridge.fast_pats_ptr.add(pidx);
        let use_b = fp.toggle != 0;
        fp.toggle = u8::from(!use_b);
        if use_b { fp.slot_b } else { fp.slot_a }
    };
    bridge.write_trimmed(dst_idx, src_idx, start, new_len);
    dst_idx as i64
}

pub(super) extern "C" fn osh_rt_bytes_eq(
    ctx_ptr: *mut JitExecCtx,
    lhs_val: i64,
    rhs_val: i64,
) -> i64 {
    if lhs_val == rhs_val {
        return 1;
    }
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let lidx = lhs_val as usize;
    let ridx = rhs_val as usize;
    if lidx >= bridge.slices_len || ridx >= bridge.slices_len {
        return 0;
    }
    // SAFETY: `lidx` and `ridx` are bounds-checked above and borrow live pinned slices.
    let eq = unsafe {
        let a = (*bridge.slices_ptr.add(lidx)).as_bytes();
        let b = (*bridge.slices_ptr.add(ridx)).as_bytes();
        a == b
    };
    i64::from(eq)
}

pub(super) extern "C" fn osh_rt_pattern_match(
    ctx_ptr: *mut JitExecCtx,
    src_val: i64,
    pat_idx: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let src_idx = src_val as usize;
    let pidx = pat_idx as usize;
    if src_idx >= bridge.slices_len || pidx >= bridge.patterns.len() {
        return 0;
    }
    // SAFETY: `src_idx < slices_len` verified above and borrows a live pinned slice.
    let bytes = unsafe { (*bridge.slices_ptr.add(src_idx)).as_bytes() };
    let pat = &bridge.patterns[pidx].pattern;
    let matched = if !bridge.nocase && !matches!(pat, CompiledPattern::Glob(_)) {
        match_compiled_pattern(pat, bytes)
    } else if let Some(matcher) = bridge.glob_matcher {
        matcher(pidx, bytes)
    } else {
        match_compiled_pattern(pat, bytes)
    };
    i64::from(matched)
}

pub(super) extern "C" fn osh_rt_bytes_copy(
    ctx_ptr: *mut JitExecCtx,
    src_val: i64,
    local_slot: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` with valid `local_slots_ptr` and `OsrBridge`.
    let (bridge, committed) = unsafe {
        let ctx = &*ctx_ptr;
        let bridge = &mut *ctx.state_ptr.cast::<OsrBridge<'_>>();
        let slot_idx = local_slot as usize;
        let committed =
            if slot_idx < bridge.slot_to_pool_base.len() && !ctx.local_slots_ptr.is_null() {
                *ctx.local_slots_ptr.add(slot_idx) as usize
            } else {
                usize::MAX
            };
        (bridge, committed)
    };
    let src_idx = src_val as usize;
    let slot_idx = local_slot as usize;
    if src_idx >= bridge.slices_len {
        return bridge.empty_slot_idx as i64;
    }
    let Some(&base_u32) = bridge.slot_to_pool_base.get(slot_idx) else {
        return src_val;
    };
    if base_u32 == u32::MAX {
        return src_val;
    }
    let base = base_u32 as usize;
    if base
        .checked_add(VAR_POOL_WIDTH)
        .is_none_or(|end| end > bridge.slices_len)
    {
        return bridge.empty_slot_idx as i64;
    }
    let mut dst_idx = base;
    for candidate in base..base + VAR_POOL_WIDTH {
        if candidate != committed && candidate != src_idx {
            dst_idx = candidate;
            break;
        }
    }
    if is_slot_owned(bridge, src_idx) {
        let Some(cloned) = bridge.owned_slot_ref(src_idx).cloned() else {
            return bridge.empty_slot_idx as i64;
        };
        if !bridge.write_owned(dst_idx, cloned) {
            return bridge.empty_slot_idx as i64;
        }
    } else {
        // SAFETY: `src_idx` and `dst_idx` are in bounds of `slices_ptr`.
        let src_fs = unsafe {
            let fs = *bridge.slices_ptr.add(src_idx);
            *bridge.slices_ptr.add(dst_idx) = fs;
            fs
        };
        bridge.origins[dst_idx] = effective_origin(bridge, src_idx, src_fs);
    }
    dst_idx as i64
}

#[inline]
pub(super) fn is_slot_owned(bridge: &OsrBridge<'_>, idx: usize) -> bool {
    if bridge.origins.get(idx) != Some(&SliceOrigin::Owned) || idx >= bridge.slices_len {
        return false;
    }
    // SAFETY: `idx < bridge.slices_len` verified above.
    unsafe { (*bridge.slices_ptr.add(idx))._pad == super::FAST_SLICE_TAG_OWNED }
}

#[inline]
pub(super) fn effective_origin(bridge: &OsrBridge<'_>, idx: usize, fs: FastSlice) -> SliceOrigin {
    if fs.len == 0 {
        return SliceOrigin::Empty;
    }
    let tag = fs._pad & super::FAST_SLICE_TAG_MASK;
    let payload = fs._pad & super::FAST_SLICE_PAYLOAD_MASK;
    if tag == super::FAST_SLICE_TAG_LITERAL {
        return SliceOrigin::Literal(payload);
    }
    if tag == super::FAST_SLICE_TAG_INIT_VAR {
        return SliceOrigin::InitVar(payload);
    }
    bridge
        .origins
        .get(idx)
        .copied()
        .unwrap_or(SliceOrigin::Empty)
}

/// Returns the slot of the element, or a negative number when Tier-1 must read it.
pub(super) extern "C" fn osh_rt_array_get(
    ctx_ptr: *mut JitExecCtx,
    arr_slot: i64,
    index: i64,
    one_based: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let aidx = arr_slot as usize;
    if let Some(Some(array)) = bridge.owned_arrays.get(aidx) {
        if array.is_bad_index(index, one_based != 0) {
            return -1;
        }
        // The element may be overwritten while the result is live, so hand out a copy.
        let Some(val) = array.get(index, one_based != 0).cloned() else {
            return bridge.empty_slot_idx as i64;
        };
        let dst_idx = bridge.alloc_scratch_slot();
        if !bridge.write_owned(dst_idx, val) {
            return bridge.empty_slot_idx as i64;
        }
        return dst_idx as i64;
    }
    let Some(&elems) = bridge.arrays.get(aidx) else {
        return bridge.empty_slot_idx as i64;
    };
    let Some(pos) = resolve_dense_read_index(index, elems.len(), one_based != 0) else {
        return bridge.empty_slot_idx as i64;
    };
    let (Ok(arr_idx), Ok(elem_idx)) = (u32::try_from(aidx), u32::try_from(pos)) else {
        return bridge.empty_slot_idx as i64;
    };
    let b = elems[pos].as_bytes();
    let Ok(len) = u32::try_from(b.len()) else {
        return bridge.empty_slot_idx as i64;
    };
    let dst_idx = bridge.alloc_scratch_slot();
    // SAFETY: `dst_idx` is inside `scratch_base..scratch_base+scratch_cap < slices_len`,
    // and `elems[pos]` is immutably borrowed for the entire `invoke_osr_ext` call.
    unsafe {
        *bridge.slices_ptr.add(dst_idx) = FastSlice {
            ptr: b.as_ptr(),
            len,
            _pad: 0,
        };
    }
    bridge.origins[dst_idx] = SliceOrigin::Array { arr_idx, elem_idx };
    dst_idx as i64
}

pub(super) extern "C" fn osh_rt_array_get_int(
    ctx_ptr: *mut JitExecCtx,
    arr_slot: i64,
    index: i64,
    one_based: i64,
    empty_is_zero: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let aidx = arr_slot as usize;
    let one_based = one_based != 0;
    let elem = match bridge.owned_arrays.get(aidx) {
        Some(Some(array)) if array.is_bad_index(index, one_based) => return NOT_CANONICAL_INT,
        Some(Some(array)) => array.get(index, one_based),
        _ => bridge.arrays.get(aidx).and_then(|elems| {
            resolve_dense_read_index(index, elems.len(), one_based).map(|pos| &elems[pos])
        }),
    };
    let text = elem.map_or(&b""[..], SmallBytes::as_bytes);
    if text.is_empty() && empty_is_zero == 0 {
        return NOT_CANONICAL_INT;
    }
    parse_element_int(text)
}

pub(super) extern "C" fn osh_rt_array_set(
    ctx_ptr: *mut JitExecCtx,
    arr_slot: i64,
    index: i64,
    val: i64,
    one_based: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let mut val = bridge.materialize_slice(val as usize);
    if bridge.strip_nuls {
        val = strip_nul_bytes(val);
    }
    i64::from(bridge.set_array_element(arr_slot as usize, index, val, one_based != 0))
}

pub(super) extern "C" fn osh_rt_array_commit(ctx_ptr: *mut JitExecCtx) {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    bridge.array_undo.clear();
}

pub(super) extern "C" fn osh_rt_assoc_get(
    ctx_ptr: *mut JitExecCtx,
    assoc_slot: i64,
    key_val: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let aidx = assoc_slot as usize;
    let kidx = key_val as usize;
    if aidx >= bridge.assoc_maps.len() || kidx >= bridge.slices_len {
        return bridge.empty_slot_idx as i64;
    }
    // SAFETY: `kidx < slices_len` verified above and borrows a live pinned slice.
    let key_bytes = unsafe { (*bridge.slices_ptr.add(kidx)).as_bytes() };
    let Some(val) = bridge.assoc_maps[aidx].get(key_bytes).cloned() else {
        return bridge.empty_slot_idx as i64;
    };
    let dst_idx = bridge.alloc_scratch_slot();
    if !bridge.write_owned(dst_idx, val) {
        return bridge.empty_slot_idx as i64;
    }
    dst_idx as i64
}

pub(super) extern "C" fn osh_rt_assoc_set(
    ctx_ptr: *mut JitExecCtx,
    assoc_slot: i64,
    key_val: i64,
    val_val: i64,
) {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let aidx = assoc_slot as usize;
    if aidx >= bridge.assoc_maps.len() {
        return;
    }
    let mut key = bridge.materialize_slice(key_val as usize);
    let mut val = bridge.materialize_slice(val_val as usize);
    if bridge.strip_nuls {
        key = strip_nul_bytes(key);
        val = strip_nul_bytes(val);
    }
    Arc::make_mut(&mut bridge.assoc_maps[aidx]).insert(key, val);
}

pub(super) extern "C" fn osh_rt_assoc_exists(
    ctx_ptr: *mut JitExecCtx,
    assoc_slot: i64,
    key_val: i64,
) -> i64 {
    // SAFETY: `invoke_osr*` supplies a valid `JitExecCtx` owning `OsrBridge`.
    let bridge = unsafe { bridge_from_ctx(ctx_ptr) };
    let aidx = assoc_slot as usize;
    let kidx = key_val as usize;
    if aidx >= bridge.assoc_maps.len() || kidx >= bridge.slices_len {
        return 0;
    }
    // SAFETY: `kidx < slices_len` verified above and borrows a live pinned slice.
    let key_bytes = unsafe { (*bridge.slices_ptr.add(kidx)).as_bytes() };
    i64::from(bridge.assoc_maps[aidx].contains_key(key_bytes))
}

#[cfg(test)]
mod format_tests {
    use super::format_i64;

    #[test]
    fn format_i64_matches_std_decimal_for_edge_values() {
        for n in [
            0,
            1,
            -1,
            9,
            10,
            -10,
            255,
            i64::MAX,
            i64::MIN,
            1_000_000_007,
            -42,
        ] {
            let mut buf = [0u8; 20];
            assert_eq!(format_i64(n, &mut buf), n.to_string().as_bytes(), "n={n}");
        }
    }
}
