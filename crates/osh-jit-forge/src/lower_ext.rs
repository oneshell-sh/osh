//! Helper lowering passes (inline literal trims, RPO ordering) split out of `lower.rs`.

use forge_ir::{IntCC, Type, Value};
use osh_mir::{MirBlockId, MirFunction, MirVal, TrimSide};

use crate::abi::JitCompileError;
use crate::lower::Lowerer;
use crate::osr_rt::{
    FAST_PAT_SIZE, FAST_PAT_SLOT_A_OFFSET, FAST_PAT_SLOT_B_OFFSET, FAST_PAT_TOGGLE_OFFSET,
    FAST_SLICE_LEN_OFFSET, FAST_SLICE_PAD_OFFSET, FAST_SLICE_PTR_OFFSET, FAST_SLICE_SHIFT,
};

impl Lowerer<'_, '_> {
    pub(super) fn lower_trim_lit_inline(
        &mut self,
        dst: MirVal,
        src: MirVal,
        pat: u32,
        side: TrimSide,
        longest: bool,
        lit: &[u8],
    ) -> Result<(), JitCompileError> {
        let src_val = self.val(src);
        let slices_ptr = self.slices_ptr.expect("hoisted slices_ptr");
        let fast_pats_ptr = self.fast_pats_ptr.expect("hoisted fast_pats_ptr");
        let shift4 = self.builder.iconst(Type::I64, FAST_SLICE_SHIFT);
        let src_off = self.builder.ishl(src_val, shift4);
        let src_elem = self.builder.iadd(slices_ptr, src_off);
        let src_len = self.ld(Type::I32, src_elem, FAST_SLICE_LEN_OFFSET);
        let src_pad = self.ld(Type::I32, src_elem, FAST_SLICE_PAD_OFFSET);

        // `pad == 0` (Empty/Array) or `pad == u32::MAX` (Owned) falls back to runtime helper.
        let pad_plus1 = self.builder.iadd_imm(src_pad, 1);
        let need_fallback = self.builder.icmp_imm(IntCC::Ule, pad_plus1, 1);

        let [fallback_bb, check_len_bb, cmp_bb, match_bb, merge_bb] =
            std::array::from_fn(|_| self.builder.create_block());
        let res_val = self.builder.append_block_param(merge_bb, Type::I64);
        self.builder.set_cold(fallback_bb);
        self.builder
            .brif(need_fallback, fallback_bb, &[], check_len_bb, &[]);

        self.builder.switch_to_block(fallback_bb);
        let fb_res = self.emit_trim_helper_call(src_val, pat, side, longest)?;
        self.builder.jump(merge_bb, &[fb_res]);

        self.builder.switch_to_block(check_len_bb);
        let lit_len = lit.len() as i64;
        let len_ok = self.builder.icmp_imm(IntCC::Uge, src_len, lit_len);
        self.builder.brif(len_ok, cmp_bb, &[], merge_bb, &[src_val]);

        self.builder.switch_to_block(cmp_bb);
        let src_ptr = self.ld(Type::I64, src_elem, FAST_SLICE_PTR_OFFSET);
        let new_len = self.builder.iadd_imm(src_len, -lit_len);
        let (cmp_ptr, new_ptr) = match side {
            TrimSide::Prefix => (src_ptr, self.builder.iadd_imm(src_ptr, lit_len)),
            TrimSide::Suffix => {
                let new_len64 = self.builder.int_cast(new_len, Type::I64, false);
                (self.builder.iadd(src_ptr, new_len64), src_ptr)
            }
        };
        let matched = self.emit_lit_bytes_eq(cmp_ptr, lit);
        self.builder
            .brif(matched, match_bb, &[], merge_bb, &[src_val]);

        self.builder.switch_to_block(match_bb);
        let pat_ptr = self
            .builder
            .iadd_imm(fast_pats_ptr, i64::from(pat) * FAST_PAT_SIZE);
        let toggle = self.ld(Type::I8, pat_ptr, FAST_PAT_TOGGLE_OFFSET);
        let one8 = self.builder.iconst(Type::I8, 1);
        let next_toggle = self.builder.bxor(toggle, one8);
        self.st(next_toggle, pat_ptr, FAST_PAT_TOGGLE_OFFSET);
        let slot_a = self.ld(Type::I64, pat_ptr, FAST_PAT_SLOT_A_OFFSET);
        let slot_b = self.ld(Type::I64, pat_ptr, FAST_PAT_SLOT_B_OFFSET);
        let use_b = self.builder.icmp_imm(IntCC::Ne, toggle, 0);
        let dst_idx = self.builder.select(use_b, slot_b, slot_a);
        let dst_off = self.builder.ishl(dst_idx, shift4);
        let dst_elem = self.builder.iadd(slices_ptr, dst_off);
        self.st(new_ptr, dst_elem, FAST_SLICE_PTR_OFFSET);
        self.st(new_len, dst_elem, FAST_SLICE_LEN_OFFSET);
        self.st(src_pad, dst_elem, FAST_SLICE_PAD_OFFSET);
        self.builder.jump(merge_bb, &[dst_idx]);

        self.builder.switch_to_block(merge_bb);
        self.def(dst, res_val);
        Ok(())
    }

    fn emit_lit_bytes_eq(&mut self, base: Value, lit: &[u8]) -> Value {
        let mut eq_chunk = |off: usize, len: usize| -> Value {
            let s = &lit[off..off + len];
            let (ty, imm) = match len {
                1 => (Type::I8, i64::from(s[0] as i8)),
                2 => (Type::I16, i64::from(i16::from_ne_bytes([s[0], s[1]]))),
                4 => (
                    Type::I32,
                    i64::from(i32::from_ne_bytes([s[0], s[1], s[2], s[3]])),
                ),
                8 => (
                    Type::I64,
                    i64::from_ne_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]),
                ),
                _ => unreachable!("chunk sizes are 1, 2, 4, or 8"),
            };
            let loaded = self.ld(ty, base, off as i32);
            let expected = self.builder.iconst(ty, imm);
            self.builder.icmp(IntCC::Eq, loaded, expected)
        };
        let (first, second) = match lit.len() {
            1 | 2 | 4 | 8 => return eq_chunk(0, lit.len()),
            3 => ((0, 2), (2, 1)),
            5 => ((0, 4), (4, 1)),
            6 => ((0, 4), (4, 2)),
            7 => ((0, 4), (3, 4)),
            _ => unreachable!("inline literal length is 1..=8"),
        };
        let (a, b) = (eq_chunk(first.0, first.1), eq_chunk(second.0, second.1));
        self.builder.band(a, b)
    }
}

/// Computes Reverse Post-Order over blocks reachable from `MirBlockId(0)`.
pub(super) fn compute_rpo(mir: &MirFunction) -> Vec<MirBlockId> {
    let n = mir.blocks.len();
    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);
    let mut stack: Vec<(MirBlockId, Vec<MirBlockId>)> = Vec::with_capacity(n);

    visited[0] = true;
    let entry_succs = block_successors(mir, MirBlockId(0));
    stack.push((MirBlockId(0), entry_succs));

    while let Some((bb, mut succs)) = stack.pop() {
        if let Some(next) = succs.pop() {
            stack.push((bb, succs));
            if !visited[next.index()] {
                visited[next.index()] = true;
                let next_succs = block_successors(mir, next);
                stack.push((next, next_succs));
            }
        } else {
            postorder.push(bb);
        }
    }

    postorder.reverse();
    postorder
}

fn block_successors(mir: &MirFunction, bb: MirBlockId) -> Vec<MirBlockId> {
    let mut out = Vec::new();
    mir.blocks[bb.index()]
        .term
        .visit_successors(&mir.switch_tables, |succ| out.push(succ));
    // Reverse so stack pop visits successors in declaration order.
    out.reverse();
    out
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
    use osh_mir::{LocalSlotMeta, MirBuilder, MirFuncId, MirTy};
    use rustc_hash::FxHashMap;

    use crate::{
        ForgeJitBackend, JitBackend, JitExitCode, JitOptTier, OsrRuntimeEnv, invoke_osr_ext,
    };

    #[test]
    fn assoc_exists_lowers_and_runs_natively() {
        let mut interner = Interner::new();
        let span = Span::new(SourceId(0), 0, 1);
        let sym_m = interner.intern_str("m");
        let mut b = MirBuilder::new(Some(interner.intern_str("check_exists")), DialectId::Zsh);
        let slot_res = b.add_local(LocalSlotMeta {
            name: interner.intern_str("res"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let slot_key = b.add_local(LocalSlotMeta {
            name: interner.intern_str("k"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        let hit = b.create_block();
        let miss = b.create_block();
        b.switch_to_block(entry);
        let k = b.load_local_bytes(slot_key, span);
        let ex = b.assoc_exists(sym_m, k, 0, span);
        b.branch(ex, hit, vec![], miss, vec![]);
        b.switch_to_block(hit);
        let one = b.const_int(1, span);
        b.store_local_int(slot_res, one, span);
        let st_ok = b.int_to_status(one, span);
        b.ret(st_ok);
        b.switch_to_block(miss);
        let zero = b.const_int(0, span);
        b.store_local_int(slot_res, zero, span);
        let st_fail = b.int_to_status(zero, span);
        b.ret(st_fail);

        let mir = b.build_verified().expect("valid MIR");
        let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
        let compiled = backend
            .compile_function(MirFuncId(99), &mir, JitOptTier::FastOsr)
            .expect("compile assoc_exists");

        let mut map = Arc::new(FxHashMap::default());
        Arc::make_mut(&mut map).insert(SmallBytes::from("ls"), SmallBytes::from("hashed"));
        let mut assocs = [map];
        let pending = AtomicU64::new(0);
        let epoch = 0u64;

        for (key, expected_res, expected_st) in [("ls", 1u64, 0i32), ("missing", 0u64, 1i32)] {
            let mut local_slots = [0u64, 0u64];
            let mut bytes_vars = [SmallBytes::from(key)];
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
                assoc_maps: &mut assocs,
                pending_signals: &pending,
                scope_epoch: &epoch,
            };
            let out = invoke_osr_ext(&*compiled, &mut env);
            assert_eq!(out.exit, JitExitCode::Completed);
            assert_eq!(out.last_status, expected_st);
            assert_eq!(local_slots[0], expected_res);
        }
    }
}
