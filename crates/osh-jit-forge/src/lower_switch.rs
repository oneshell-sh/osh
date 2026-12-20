//! Length-bucketed inline lowering for [`osh_mir::MirTerm::SwitchBytes`].
//!
//! Deduplicates arms keeping the first match (left-to-right shell `case` precedence),
//! groups them deterministically by byte length in a [`BTreeMap`], and dispatches via
//! `forge-ir` `switch` on length, packed `i64` inline loads for lengths `1..=8`, and
//! first-8-byte switch plus non-overlapping chunk loads for lengths `> 8`.

use std::collections::{BTreeMap, BTreeSet};

use forge_ir::{Block, IntCC, Type, Value};
use osh_core::SmallBytes;
use osh_mir::{MirBlockId, MirVal};

use crate::abi::JitCompileError;
use crate::lower::Lowerer;
use crate::osr_rt::{FAST_SLICE_LEN_OFFSET, FAST_SLICE_PTR_OFFSET, FAST_SLICE_SHIFT};

/// Minimum arm count in a bucket before emitting a `forge-ir` `switch` instead of `icmp_imm` chain.
const SWITCH_THRESHOLD: usize = 3;

type SwitchArm = (SmallBytes, Block);

impl Lowerer<'_, '_> {
    pub(crate) fn lower_switch_bytes(
        &mut self,
        bb: MirBlockId,
        scrutinee: MirVal,
        table: u32,
        default_bb: MirBlockId,
    ) -> Result<(), JitCompileError> {
        let Some(tbl) = self.mir.switch_tables.get(table as usize) else {
            return Err(JitCompileError::UnsupportedTerminator {
                block: bb,
                term: "switch.bytes",
            });
        };
        let default_fbb = self.forge_block(default_bb);

        // Deduplicate preserving first arm (left-to-right shell `case` semantics),
        // and bucket deterministically by byte length.
        let mut seen: BTreeSet<&[u8]> = BTreeSet::new();
        let mut buckets: BTreeMap<usize, Vec<SwitchArm>> = BTreeMap::new();
        for (lit, arm_bb) in &tbl.arms {
            let bytes = lit.as_bytes();
            if u32::try_from(bytes.len()).is_err() {
                continue;
            }
            if seen.insert(bytes) {
                let target_fbb = self.forge_block(*arm_bb);
                buckets
                    .entry(bytes.len())
                    .or_default()
                    .push((lit.clone(), target_fbb));
            }
        }

        if buckets.is_empty() {
            self.builder.jump(default_fbb, &[]);
            return Ok(());
        }

        let Some(slices_ptr) = self.slices_ptr else {
            return Err(JitCompileError::UnsupportedTerminator {
                block: bb,
                term: "switch.bytes",
            });
        };

        let scrut_val = self.val(scrutinee);
        let shift = self.builder.iconst(Type::I64, FAST_SLICE_SHIFT);
        let byte_off = self.builder.ishl(scrut_val, shift);
        let elem_ptr = self.builder.iadd(slices_ptr, byte_off);
        let len32 = self.ld(Type::I32, elem_ptr, FAST_SLICE_LEN_OFFSET);

        let bucket_list: Vec<(usize, Block, Vec<SwitchArm>)> = buckets
            .into_iter()
            .map(|(len, entries)| (len, self.builder.create_block(), entries))
            .collect();

        if bucket_list.len() == 1 {
            let (only_len, only_bb, _) = &bucket_list[0];
            let eq = self.builder.icmp_imm(IntCC::Eq, len32, *only_len as i64);
            self.builder.brif(eq, *only_bb, &[], default_fbb, &[]);
        } else {
            let cases: Vec<(u64, Block)> = bucket_list
                .iter()
                .map(|(len, bbb, _)| (*len as u64, *bbb))
                .collect();
            self.builder.switch(len32, &cases, default_fbb);
        }

        for (bucket_len, bucket_bb, entries) in bucket_list {
            self.builder.switch_to_block(bucket_bb);
            if bucket_len == 0 {
                self.builder.jump(entries[0].1, &[]);
                continue;
            }
            let data_ptr = self.ld(Type::I64, elem_ptr, FAST_SLICE_PTR_OFFSET);
            if bucket_len <= 8 {
                self.lower_short_bucket(data_ptr, bucket_len, &entries, default_fbb);
            } else {
                self.lower_long_bucket(data_ptr, &entries, default_fbb);
            }
        }

        Ok(())
    }

    fn lower_short_bucket(
        &mut self,
        data_ptr: Value,
        bucket_len: usize,
        entries: &[SwitchArm],
        default_fbb: Block,
    ) {
        let packed = self.emit_load_packed_bytes(data_ptr, bucket_len);
        if entries.len() >= SWITCH_THRESHOLD {
            let cases: Vec<(u64, Block)> = entries
                .iter()
                .map(|(lit, target)| (pack_bytes_u64(lit.as_bytes()), *target))
                .collect();
            self.builder.switch(packed, &cases, default_fbb);
        } else {
            for (idx, (lit, target)) in entries.iter().enumerate() {
                let is_last = idx + 1 == entries.len();
                let next_bb = if is_last {
                    default_fbb
                } else {
                    self.builder.create_block()
                };
                let expected = pack_bytes_u64(lit.as_bytes()) as i64;
                let eq = self.builder.icmp_imm(IntCC::Eq, packed, expected);
                self.builder.brif(eq, *target, &[], next_bb, &[]);
                if !is_last {
                    self.builder.switch_to_block(next_bb);
                }
            }
        }
    }

    fn lower_long_bucket(&mut self, data_ptr: Value, entries: &[SwitchArm], default_fbb: Block) {
        if entries.len() >= SWITCH_THRESHOLD {
            let mut prefix_groups: BTreeMap<u64, Vec<SwitchArm>> = BTreeMap::new();
            for (lit, target) in entries {
                let key = pack_bytes_u64(&lit.as_bytes()[..8]);
                prefix_groups
                    .entry(key)
                    .or_default()
                    .push((lit.clone(), *target));
            }
            if prefix_groups.len() >= SWITCH_THRESHOLD {
                let head = self.emit_load_packed_bytes(data_ptr, 8);
                let sub_list: Vec<(u64, Block, Vec<SwitchArm>)> = prefix_groups
                    .into_iter()
                    .map(|(key, group)| (key, self.builder.create_block(), group))
                    .collect();
                let cases: Vec<(u64, Block)> =
                    sub_list.iter().map(|(key, bbb, _)| (*key, *bbb)).collect();
                self.builder.switch(head, &cases, default_fbb);
                for (_, sub_bb, group) in sub_list {
                    self.builder.switch_to_block(sub_bb);
                    self.lower_long_chain(data_ptr, &group, 8, default_fbb);
                }
                return;
            }
        }
        self.lower_long_chain(data_ptr, entries, 0, default_fbb);
    }

    fn lower_long_chain(
        &mut self,
        data_ptr: Value,
        entries: &[SwitchArm],
        start_off: usize,
        default_fbb: Block,
    ) {
        for (idx, (lit, target)) in entries.iter().enumerate() {
            let is_last = idx + 1 == entries.len();
            let next_bb = if is_last {
                default_fbb
            } else {
                self.builder.create_block()
            };
            self.emit_bytes_eq_chunks(data_ptr, lit.as_bytes(), start_off, *target, next_bb);
            if !is_last {
                self.builder.switch_to_block(next_bb);
            }
        }
    }

    fn emit_bytes_eq_chunks(
        &mut self,
        data_ptr: Value,
        lit: &[u8],
        start_off: usize,
        hit_bb: Block,
        miss_bb: Block,
    ) {
        let mut off = start_off;
        while off < lit.len() {
            let rem = lit.len() - off;
            let chunk_len = if rem >= 8 {
                8
            } else if rem >= 4 {
                4
            } else if rem >= 2 {
                2
            } else {
                1
            };
            let slice = &lit[off..off + chunk_len];
            let (ty, expected) = match chunk_len {
                8 => (
                    Type::I64,
                    i64::from_ne_bytes([
                        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6],
                        slice[7],
                    ]),
                ),
                4 => (
                    Type::I32,
                    i64::from(i32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]])),
                ),
                2 => (
                    Type::I16,
                    i64::from(i16::from_ne_bytes([slice[0], slice[1]])),
                ),
                1 => (Type::I8, i64::from(slice[0] as i8)),
                _ => unreachable!("chunk sizes are 8, 4, 2, or 1"),
            };
            let loaded = if let Ok(off_i32) = i32::try_from(off) {
                self.ld(ty, data_ptr, off_i32)
            } else {
                let addr = self.builder.iadd_imm(data_ptr, off as i64);
                self.ld(ty, addr, 0)
            };
            let eq = self.builder.icmp_imm(IntCC::Eq, loaded, expected);
            off += chunk_len;
            if off == lit.len() {
                self.builder.brif(eq, hit_bb, &[], miss_bb, &[]);
            } else {
                let next_chunk_bb = self.builder.create_block();
                self.builder.brif(eq, next_chunk_bb, &[], miss_bb, &[]);
                self.builder.switch_to_block(next_chunk_bb);
            }
        }
    }

    #[cfg(target_endian = "little")]
    fn emit_load_packed_bytes(&mut self, data_ptr: Value, len: usize) -> Value {
        let zext64 = |b: &mut forge_ir::builder::FunctionBuilder<'_>, v: Value| {
            b.int_cast(v, Type::I64, false)
        };
        match len {
            1 => {
                let b0 = self.ld(Type::I8, data_ptr, 0);
                zext64(&mut self.builder, b0)
            }
            2 => {
                let w = self.ld(Type::I16, data_ptr, 0);
                zext64(&mut self.builder, w)
            }
            3 => {
                let lo = self.ld(Type::I16, data_ptr, 0);
                let lo64 = zext64(&mut self.builder, lo);
                let hi = self.ld(Type::I8, data_ptr, 2);
                let hi64 = zext64(&mut self.builder, hi);
                let sh = self.c64(16);
                let shifted = self.builder.ishl(hi64, sh);
                self.builder.bor(lo64, shifted)
            }
            4 => {
                let d = self.ld(Type::I32, data_ptr, 0);
                zext64(&mut self.builder, d)
            }
            5 => {
                let lo = self.ld(Type::I32, data_ptr, 0);
                let lo64 = zext64(&mut self.builder, lo);
                let hi = self.ld(Type::I8, data_ptr, 4);
                let hi64 = zext64(&mut self.builder, hi);
                let sh = self.c64(32);
                let shifted = self.builder.ishl(hi64, sh);
                self.builder.bor(lo64, shifted)
            }
            6 => {
                let lo = self.ld(Type::I32, data_ptr, 0);
                let lo64 = zext64(&mut self.builder, lo);
                let hi = self.ld(Type::I16, data_ptr, 4);
                let hi64 = zext64(&mut self.builder, hi);
                let sh = self.c64(32);
                let shifted = self.builder.ishl(hi64, sh);
                self.builder.bor(lo64, shifted)
            }
            7 => {
                // Overlapping [0..4) and [3..7) never read past byte 7; byte 3 ORs with itself.
                let lo = self.ld(Type::I32, data_ptr, 0);
                let lo64 = zext64(&mut self.builder, lo);
                let hi = self.ld(Type::I32, data_ptr, 3);
                let hi64 = zext64(&mut self.builder, hi);
                let sh = self.c64(24);
                let shifted = self.builder.ishl(hi64, sh);
                self.builder.bor(lo64, shifted)
            }
            8 => self.ld(Type::I64, data_ptr, 0),
            _ => unreachable!("packed byte load length must be 1..=8"),
        }
    }

    #[cfg(not(target_endian = "little"))]
    fn emit_load_packed_bytes(&mut self, data_ptr: Value, len: usize) -> Value {
        let mut acc = self.c64(0);
        for i in 0..len {
            let byte = self.ld(Type::I8, data_ptr, i as i32);
            let b64 = self.builder.int_cast(byte, Type::I64, false);
            let part = if i == 0 {
                b64
            } else {
                let sh = self.c64((i * 8) as i64);
                self.builder.ishl(b64, sh)
            };
            acc = if i == 0 {
                part
            } else {
                self.builder.bor(acc, part)
            };
        }
        acc
    }
}

fn pack_bytes_u64(bytes: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(buf)
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::sync::atomic::AtomicU64;

    use forge_codegen::{CodegenContext, CompiledFunction, TargetIsa, Triple};
    #[cfg(feature = "opt-o2")]
    use forge_opt::OptLevel;
    use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
    use osh_mir::{LocalSlotMeta, MirBuilder, MirFuncId, MirFunction, MirTy, SwitchTable};

    use crate::{
        ForgeJitBackend, JitBackend, JitExitCode, JitOptTier, OsrRuntimeEnv, RuntimeHelpers,
        default_runtime_helpers, invoke_osr_ext, lower_mir_to_forge,
    };

    #[cfg(target_arch = "x86_64")]
    fn host_isa() -> Box<dyn TargetIsa> {
        forge_x86_64::isa(Triple::host())
    }

    #[cfg(target_arch = "aarch64")]
    fn host_isa() -> Box<dyn TargetIsa> {
        forge_aarch64::isa(Triple::host())
    }

    fn compile_raw(
        mir: &MirFunction,
        helpers: &RuntimeHelpers,
        tier: JitOptTier,
    ) -> CompiledFunction {
        #[cfg(feature = "opt-o2")]
        let (mut module, func_id) = lower_mir_to_forge(mir, helpers).expect("lower");
        #[cfg(not(feature = "opt-o2"))]
        let (module, func_id) = lower_mir_to_forge(mir, helpers).expect("lower");
        #[cfg(feature = "opt-o2")]
        if matches!(tier, JitOptTier::Optimizing) {
            forge_opt::optimize_module(&mut module, OptLevel::O2);
        }
        let func = module
            .bodies
            .get(func_id.index())
            .and_then(Option::as_ref)
            .expect("body");
        let mut cg = CodegenContext::new();
        cg.fast = matches!(tier, JitOptTier::FastOsr);
        host_isa()
            .compile_function(&module.decls, func, &mut cg)
            .expect("codegen")
    }

    fn build_switch_mir(arms: &[(&[u8], i64)], default_code: i64) -> MirFunction {
        let mut interner = Interner::new();
        let sp = Span::new(SourceId(0), 0, 1);
        let mut b = MirBuilder::new(Some(interner.intern_str("sw_test")), DialectId::Zsh);
        let slot_key = b.add_local(LocalSlotMeta {
            name: interner.intern_str("k"),
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let slot_out = b.add_local(LocalSlotMeta {
            name: interner.intern_str("out"),
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });

        let entry = b.create_block();
        let default_bb = b.create_block();
        let mut table = SwitchTable::default();
        let mut arm_bbs = Vec::with_capacity(arms.len());
        for &(lit, code) in arms {
            let bb = b.create_block();
            table.arms.push((SmallBytes::from_slice(lit), bb));
            arm_bbs.push((bb, code));
        }

        b.switch_to_block(entry);
        let key = b.load_local_bytes(slot_key, sp);
        let tbl = b.add_switch_table(table);
        b.switch_bytes(key, tbl, default_bb);

        for (bb, code) in arm_bbs {
            b.switch_to_block(bb);
            let v = b.const_int(code, sp);
            b.store_local_int(slot_out, v, sp);
            let st = b.int_to_status(v, sp);
            b.ret(st);
        }

        b.switch_to_block(default_bb);
        let dv = b.const_int(default_code, sp);
        b.store_local_int(slot_out, dv, sp);
        let dst = b.int_to_status(dv, sp);
        b.ret(dst);

        b.build_verified().expect("valid SwitchBytes MIR")
    }

    fn run_switch(mir: &MirFunction, key: &[u8]) -> i64 {
        let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
        let pending = AtomicU64::new(0);
        let epoch = 0u64;
        let mut results = [0i64; 2];
        for (i, tier) in [JitOptTier::FastOsr, JitOptTier::Optimizing]
            .into_iter()
            .enumerate()
        {
            let compiled = backend
                .compile_function(MirFuncId(200 + i as u32), mir, tier)
                .expect("compile switch");
            let mut local_slots = [0u64, 0u64];
            let mut bytes_vars = [SmallBytes::from_slice(key)];
            let mut env = OsrRuntimeEnv {
                local_slots: &mut local_slots,
                literals: &[],
                bytes_vars: &mut bytes_vars,
                bytes_var_local_slots: &[0],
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
            let out = invoke_osr_ext(&*compiled, &mut env);
            assert_eq!(out.exit, JitExitCode::Completed, "tier={tier:?}");
            results[i] = local_slots[1] as i64;
        }
        assert_eq!(results[0], results[1], "tier mismatch for key={key:?}");
        results[0]
    }

    #[test]
    fn empty_and_lengths_one_through_eight() {
        let arms: &[(&[u8], i64)] = &[
            (b"", 10),
            (b"a", 11),
            (b"ab", 12),
            (b"abc", 13),
            (b"abcd", 14),
            (b"abcde", 15),
            (b"abcdef", 16),
            (b"abcdefg", 17),
            (b"abcdefgh", 18),
            // High-bit byte in position 7 tests full 64-bit unsigned comparison.
            (b"\x01\x02\x03\x04\x05\x06\x07\xff", 19),
        ];
        let mir = build_switch_mir(arms, -1);
        for &(k, expected) in arms {
            assert_eq!(run_switch(&mir, k), expected, "key={k:?}");
        }
        assert_eq!(run_switch(&mir, b"abcdefgx"), -1);
        assert_eq!(run_switch(&mir, b"z"), -1);
    }

    #[test]
    fn long_literals_shared_prefix_and_distinct_prefixes() {
        let arms: &[(&[u8], i64)] = &[
            (b"configure_all", 1),
            (b"uninstall_all", 2),
            (b"benchmark_all", 3),
            (b"translate_all", 4),
            (b"abcdefgh_alpha", 5),
            (b"abcdefgh_bravo", 6),
            (b"ijklmnop_charlie", 7),
            (b"very_long_literal_exceeding_32_bytes_0123456789_end", 8),
        ];
        let mir = build_switch_mir(arms, 99);
        for &(k, expected) in arms {
            assert_eq!(run_switch(&mir, k), expected, "key={k:?}");
        }
        assert_eq!(run_switch(&mir, b"abcdefgh_delta"), 99);
        assert_eq!(
            run_switch(&mir, b"very_long_literal_exceeding_32_bytes_0123456789_enX"),
            99
        );
    }

    #[test]
    fn dense_same_length_buckets_use_switch_dispatch() {
        let arms: &[(&[u8], i64)] = &[
            (b"add", 1),
            (b"sub", 2),
            (b"mul", 3),
            (b"div", 4),
            (b"mod", 5),
            (b"and", 6),
            (b"xor", 7),
            (b"shl", 8),
            (b"shr", 9),
        ];
        let mir = build_switch_mir(arms, 0);
        for &(k, expected) in arms {
            assert_eq!(run_switch(&mir, k), expected);
        }
        assert_eq!(run_switch(&mir, b"nop"), 0);
    }

    #[test]
    fn duplicate_literal_keeps_first_arm_precedence() {
        let arms: &[(&[u8], i64)] = &[
            (b"dup", 101),
            (b"other", 102),
            (b"dup", 999),
            (b"long_duplicate_key", 201),
            (b"long_duplicate_key", 888),
        ];
        let mir = build_switch_mir(arms, -5);
        assert_eq!(run_switch(&mir, b"dup"), 101);
        assert_eq!(run_switch(&mir, b"other"), 102);
        assert_eq!(run_switch(&mir, b"long_duplicate_key"), 201);
        assert_eq!(run_switch(&mir, b"miss"), -5);
    }

    #[test]
    fn embedded_nul_bytes_compare_exactly() {
        let arms: &[(&[u8], i64)] = &[
            (b"a\x00b", 1),
            (b"a\x00c", 2),
            (b"a\x00\x00", 3),
            (b"prefix\x00\x00suffix_one", 4),
            (b"prefix\x00\x00suffix_two", 5),
        ];
        let mir = build_switch_mir(arms, -1);
        for &(k, expected) in arms {
            assert_eq!(run_switch(&mir, k), expected, "key={k:?}");
        }
        assert_eq!(run_switch(&mir, b"a"), -1);
        assert_eq!(run_switch(&mir, b"a\x00d"), -1);
    }

    #[test]
    fn switch_bytes_codegen_is_byte_deterministic() {
        let arms: &[(&[u8], i64)] = &[
            (b"", 1),
            (b"k", 2),
            (b"aa", 3),
            (b"bb", 4),
            (b"cc", 5),
            (b"start", 6),
            (b"stop", 7),
            (b"restart", 8),
            (b"configure_target", 9),
            (b"uninstall_target", 10),
            (b"benchmark_target", 11),
            (b"translate_target", 12),
            (b"a\x00b", 13),
        ];
        let mir = build_switch_mir(arms, 0);
        let helpers = default_runtime_helpers();
        for tier in [JitOptTier::FastOsr, JitOptTier::Optimizing] {
            let first = compile_raw(&mir, &helpers, tier);
            let second = compile_raw(&mir, &helpers, tier);
            assert!(!first.code.is_empty());
            assert_eq!(first.code, second.code, "tier={tier:?}");
        }
    }
}
