#![forbid(unsafe_code)]

//! Layer 2 typed SSA Shell Mid-Level IR (`osh-mir`).
//!
//! Target-independent SSA Control-Flow Graph with block parameters (isomorphic to
//! `forge-ir`) bridging Layer 1 [`osh_hir`] to Tier-1 bytecode and Tier-2 Forge JIT.
//!
//! # Examples
//!
//! ```
//! use osh_core::{DialectId, Interner, SourceId, Span};
//! use osh_mir::{MirBuilder, format_mir, verify_mir};
//!
//! let mut interner = Interner::new();
//! let name = interner.intern_str("zero");
//! let span = Span::new(SourceId(0), 0, 1);
//!
//! let mut b = MirBuilder::new(Some(name), DialectId::Zsh);
//! let entry = b.create_block();
//! b.switch_to_block(entry);
//! let a = b.const_int(2, span);
//! let c = b.const_int(3, span);
//! let sum = b.iadd(a, c, span);
//! let st = b.int_to_status(sum, span);
//! b.ret(st);
//!
//! let mut func = b.build_verified().expect("valid MIR");
//! let stats = osh_mir::optimize_mir(&mut func);
//! assert!(stats.consts_folded >= 1);
//! assert!(func.effects.pure_arith);
//! assert_eq!(verify_mir(&func), Ok(()));
//! assert!(format_mir(&func, &interner).contains("fn @zero"));
//! ```

mod builder;
pub mod ir;
pub mod opt;
pub mod print;
pub mod types;
pub mod verify;

pub use builder::MirBuilder;
pub use ir::{MirBlock, MirFunction, MirInst, MirTerm};
pub use opt::effects::analyze_effects;
pub use opt::{OptStats, optimize_mir};
pub use osh_hir::TrimSide;
pub use print::format_mir;
pub use types::{
    BuiltinId, CmpOp, CompiledPattern, DeoptPoint, DeoptPointId, EffectSummary, LocalSlot,
    LocalSlotMeta, MirBlockId, MirFuncId, MirTy, MirUnwindKind, MirUnwindRegion, MirVal,
    SwitchTable,
};
pub use verify::{MirVerifyError, verify_mir};

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
    use smallvec::smallvec;

    use super::*;

    fn test_span() -> Span {
        Span::new(SourceId(0), 0, 1)
    }

    #[test]
    fn valid_ssa_arith_loop_with_safepoint_deopt_and_trim_fast() {
        let mut interner = Interner::new();
        let fn_name = interner.intern_str("sum_and_trim");
        let sym_acc = interner.intern_str("acc");
        let sym_s = interner.intern_str("s");
        let span = test_span();

        let mut b = MirBuilder::new(Some(fn_name), DialectId::Zsh);
        b.set_effects(EffectSummary {
            pure_arith: false,
            pure_inprocess: true,
            spawns_external: false,
            mutates_process_state: false,
            dynamic_eval: false,
            jit_eligible: true,
        });

        let slot_acc = b.add_local(LocalSlotMeta {
            name: sym_acc,
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let slot_s = b.add_local(LocalSlotMeta {
            name: sym_s,
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let lit_in = b.add_literal("foo_payload_longer_than_22_bytes");
        let pat_prefix = b.add_pattern(CompiledPattern::SuffixWildcard {
            prefix: SmallBytes::from("foo_"),
        });

        let entry = b.create_block();
        let header = b.create_loop_header();
        let body = b.create_block();
        let exit = b.create_block();

        let i_phi = b.add_block_param(header, MirTy::Int64);
        let acc_phi = b.add_block_param(header, MirTy::Int64);
        let final_acc = b.add_block_param(exit, MirTy::Int64);

        let deopt = b.add_deopt_point(DeoptPoint {
            tier1_pc: 12,
            live_mappings: smallvec![(0, i_phi), (1, acc_phi)],
        });

        // Entry block: initialize i = 0, acc = 0, s = "foo_...", trim prefix.
        b.switch_to_block(entry);
        let zero = b.const_int(0, span);
        let limit = b.const_int(100, span);
        let one = b.const_int(1, span);
        let raw_s = b.const_bytes(lit_in, span);
        let trimmed = b.trim_fast(raw_s, pat_prefix, TrimSide::Prefix, false, span);
        b.store_local_bytes(slot_s, trimmed, span);
        b.jump(header, smallvec![zero, zero]);

        // Loop header: safepoint + condition check.
        b.switch_to_block(header);
        b.safepoint(deopt, span);
        let cond = b.icmp(CmpOp::Lt, i_phi, limit, span);
        b.branch(cond, body, smallvec![], exit, smallvec![acc_phi]);

        // Loop body: acc += i, i += 1, backedge tick, jump to header.
        b.switch_to_block(body);
        let next_acc = b.iadd(acc_phi, i_phi, span);
        let next_i = b.iadd(i_phi, one, span);
        b.loop_backedge_tick(0, deopt, span);
        b.jump(header, smallvec![next_i, next_acc]);

        // Exit block: store final acc and return status 0.
        b.switch_to_block(exit);
        b.store_local_int(slot_acc, final_acc, span);
        let status = b.int_to_status(zero, span);
        b.ret(status);

        let func = b.build_verified().expect("valid SSA loop");
        assert_eq!(verify_mir(&func), Ok(()));

        let printed = format_mir(&func, &interner);
        assert!(printed.contains("fn @sum_and_trim (dialect=Zsh)"));
        assert!(printed.contains("bb1(v0: i64, v1: i64) [loop_header]:"));
        assert!(printed.contains("safepoint deopt0"));
        assert!(printed.contains("trim.fast"));
        assert!(printed.contains("loop.tick loop#0, deopt0"));
    }

    #[test]
    fn verify_rejects_block_param_type_mismatch() {
        let span = test_span();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        let target = b.create_block();
        let _p_bytes = b.add_block_param(target, MirTy::Bytes);

        b.switch_to_block(entry);
        let x_int = b.const_int(7, span);
        // Pass Int64 to a Bytes block parameter.
        b.jump(target, smallvec![x_int]);

        b.switch_to_block(target);
        let st = b.int_to_status(x_int, span);
        b.ret(st);

        let func = b.try_finish().expect("blocks terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::BranchArgTypeMismatch {
                from: entry,
                target,
                arg_index: 0,
                expected: MirTy::Bytes,
                actual: MirTy::Int64,
            })
        );
    }

    #[test]
    fn verify_rejects_undefined_val_out_of_bounds_slot_and_bad_branch_cond() {
        let span = test_span();

        // 1. Undefined MirVal (out of bounds and in-bounds-but-never-defined).
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        b.switch_to_block(entry);
        let bad = b.iadd(MirVal(99), MirVal(99), span);
        let st = b.int_to_status(bad, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::InvalidValId {
                block: entry,
                val: MirVal(99),
                val_count: 2,
            })
        );

        // In-bounds val_types slot that has no defining instruction or block param.
        let mut undef_func = MirFunction {
            name: None,
            dialect: DialectId::Zsh,
            effects: EffectSummary::default(),
            local_slots: vec![],
            blocks: vec![MirBlock {
                params: smallvec![],
                insts: vec![],
                term: MirTerm::Return { status: MirVal(0) },
                is_loop_header: false,
            }],
            val_types: vec![MirTy::Status],
            deopt_points: vec![],
            unwind_regions: vec![],
            patterns: vec![],
            literals: vec![],
            switch_tables: vec![],
            sub_funcs: vec![],
        };
        assert_eq!(
            verify_mir(&undef_func),
            Err(MirVerifyError::UndefinedValue {
                block: MirBlockId(0),
                val: MirVal(0),
            })
        );
        // Silence unused mut warning while keeping construction direct.
        undef_func.val_types.clear();

        // 2. Out-of-bounds LocalSlot.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        b.switch_to_block(entry);
        let v = b.load_local_int(LocalSlot(4), span);
        let st = b.int_to_status(v, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::InvalidLocalSlot {
                block: entry,
                slot: LocalSlot(4),
                slot_count: 0,
            })
        );

        // 3. Invalid Branch condition type (Int64 instead of Bool).
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        let exit = b.create_block();
        b.switch_to_block(entry);
        let not_bool = b.const_int(1, span);
        b.branch(not_bool, exit, smallvec![], exit, smallvec![]);
        b.switch_to_block(exit);
        let st = b.int_to_status(not_bool, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::TypeMismatch {
                block: entry,
                val: not_bool,
                expected: MirTy::Bool,
                actual: MirTy::Int64,
            })
        );
    }

    #[test]
    fn verify_rejects_dominance_violation_across_blocks() {
        let span = test_span();
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        let then_bb = b.create_block();
        let else_bb = b.create_block();

        b.switch_to_block(entry);
        let z = b.const_int(0, span);
        let cond = b.icmp(CmpOp::Eq, z, z, span);
        b.branch(cond, then_bb, smallvec![], else_bb, smallvec![]);

        b.switch_to_block(then_bb);
        let only_in_then = b.const_int(42, span);
        let st_then = b.int_to_status(only_in_then, span);
        b.ret(st_then);

        // else_bb illegally uses `only_in_then` defined in sibling block `then_bb`.
        b.switch_to_block(else_bb);
        let bad_st = b.int_to_status(only_in_then, span);
        b.ret(bad_st);

        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::DominanceViolation {
                use_block: else_bb,
                def_block: then_bb,
                val: only_in_then,
            })
        );
    }

    #[test]
    fn verify_checks_switch_bytes_and_table_bounds() {
        let span = test_span();

        // Valid SwitchBytes dispatch.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let entry = b.create_block();
        let arm_a = b.create_block();
        let default_bb = b.create_block();
        let lit = b.add_literal("alpha");
        let tbl = b.add_switch_table(SwitchTable {
            arms: smallvec![(SmallBytes::from("alpha"), arm_a)],
        });

        b.switch_to_block(entry);
        let key = b.const_bytes(lit, span);
        b.switch_bytes(key, tbl, default_bb);

        b.switch_to_block(arm_a);
        let z0 = b.const_int(0, span);
        let s0 = b.int_to_status(z0, span);
        b.ret(s0);

        b.switch_to_block(default_bb);
        let z1 = b.const_int(1, span);
        let s1 = b.int_to_status(z1, span);
        b.ret(s1);

        let valid = b.build_verified().expect("valid switch_bytes");
        assert_eq!(verify_mir(&valid), Ok(()));

        // Out-of-bounds pattern index in TrimFast.
        let mut bad_pat = MirBuilder::new(None, DialectId::Zsh);
        let bb = bad_pat.create_block();
        let l0 = bad_pat.add_literal("abc");
        bad_pat.switch_to_block(bb);
        let raw = bad_pat.const_bytes(l0, span);
        let _t = bad_pat.trim_fast(raw, 9, TrimSide::Prefix, false, span);
        let zero = bad_pat.const_int(0, span);
        let st = bad_pat.int_to_status(zero, span);
        bad_pat.ret(st);
        let func = bad_pat.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::InvalidPattern {
                block: bb,
                pat: 9,
                pat_count: 0,
            })
        );

        // Out-of-bounds DeoptPointId in Safepoint.
        let mut bad_deopt = MirBuilder::new(None, DialectId::Zsh);
        let bb = bad_deopt.create_block();
        bad_deopt.switch_to_block(bb);
        bad_deopt.safepoint(DeoptPointId(3), span);
        let zero = bad_deopt.const_int(0, span);
        let st = bad_deopt.int_to_status(zero, span);
        bad_deopt.ret(st);
        let func = bad_deopt.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::InvalidDeoptPoint {
                block: bb,
                deopt: DeoptPointId(3),
                deopt_count: 0,
            })
        );

        // Empty MirFunction rejected.
        let empty = MirBuilder::new(None, DialectId::Zsh)
            .try_finish()
            .expect("0 blocks");
        assert_eq!(verify_mir(&empty), Err(MirVerifyError::EmptyFunction));
    }

    #[test]
    fn verify_opt_and_print_extended_osr_instructions() {
        let mut interner = Interner::new();
        let sym_s = interner.intern_str("s");
        let sym_m = interner.intern_str("m");
        let span = test_span();

        let mut b = MirBuilder::new(Some(interner.intern_str("osr_ext")), DialectId::Zsh);
        let slot_s = b.add_local(LocalSlotMeta {
            name: sym_s,
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let lit_k = b.add_literal("k");
        let pat0 = b.add_pattern(CompiledPattern::Glob(SmallBytes::from("k*")));

        let entry = b.create_block();
        b.switch_to_block(entry);
        let zero = b.const_int(0, span);
        let lit = b.const_bytes(lit_k, span);
        let elem = b.array_get(0, zero, false, span);
        let copied = b.bytes_copy(elem, slot_s, span);
        let _eq = b.bytes_eq(copied, lit, span);
        let mflag = b.pattern_match(copied, pat0, span);
        let _inv = b.bool_not(mflag, span);
        let len = b.bytes_len(copied, span);
        b.assoc_set(sym_m, lit, copied, 0, span);
        let got = b.assoc_get(sym_m, lit, 0, span);
        b.store_local_bytes(slot_s, got, span);
        let st = b.int_to_status(len, span);
        b.ret(st);

        let mut func = b.build_verified().expect("valid extended MIR");
        let _ = optimize_mir(&mut func);
        assert_eq!(verify_mir(&func), Ok(()));
        assert!(func.effects.jit_eligible);
        assert!(!func.effects.pure_arith);

        let text = format_mir(&func, &interner);
        assert!(text.contains("array.get"));
        assert!(text.contains("bytes.copy"));
        assert!(text.contains("bytes.len"));
        assert!(text.contains("assoc.set"));
        assert!(text.contains("assoc.get"));
    }

    #[test]
    fn verify_rejects_local_slot_type_mismatches() {
        let mut interner = Interner::new();
        let sym_i = interner.intern_str("i");
        let sym_s = interner.intern_str("s");
        let span = test_span();

        // 1. StoreLocalInt writing MirTy::Int64 into a MirTy::Bytes slot.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let bytes_slot = b.add_local(LocalSlotMeta {
            name: sym_s,
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let n = b.const_int(999, span);
        b.store_local_int(bytes_slot, n, span);
        let st = b.int_to_status(n, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::TypeMismatch {
                block: entry,
                val: n,
                expected: MirTy::Bytes,
                actual: MirTy::Int64,
            })
        );

        // 2. StoreLocalBytes writing MirTy::Bytes into a MirTy::Int64 slot.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let int_slot = b.add_local(LocalSlotMeta {
            name: sym_i,
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let lit = b.add_literal("abc");
        let entry = b.create_block();
        b.switch_to_block(entry);
        let raw = b.const_bytes(lit, span);
        b.store_local_bytes(int_slot, raw, span);
        let zero = b.const_int(0, span);
        let st = b.int_to_status(zero, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::TypeMismatch {
                block: entry,
                val: raw,
                expected: MirTy::Int64,
                actual: MirTy::Bytes,
            })
        );

        // 3. LoadLocalInt reading from a MirTy::Bytes slot.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let bytes_slot = b.add_local(LocalSlotMeta {
            name: sym_s,
            speculated_ty: MirTy::Bytes,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let bad_int = b.load_local_int(bytes_slot, span);
        let st = b.int_to_status(bad_int, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::TypeMismatch {
                block: entry,
                val: bad_int,
                expected: MirTy::Bytes,
                actual: MirTy::Int64,
            })
        );

        // 4. LoadLocalBytes reading from a MirTy::Int64 slot.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let int_slot = b.add_local(LocalSlotMeta {
            name: sym_i,
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let entry = b.create_block();
        b.switch_to_block(entry);
        let bad_bytes = b.load_local_bytes(int_slot, span);
        let len = b.bytes_len(bad_bytes, span);
        let st = b.int_to_status(len, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::TypeMismatch {
                block: entry,
                val: bad_bytes,
                expected: MirTy::Int64,
                actual: MirTy::Bytes,
            })
        );

        // 5. BytesCopy targeting a MirTy::Int64 slot.
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let int_slot = b.add_local(LocalSlotMeta {
            name: sym_i,
            speculated_ty: MirTy::Int64,
            escapes_to_dynamic: false,
        });
        let lit = b.add_literal("payload");
        let entry = b.create_block();
        b.switch_to_block(entry);
        let raw = b.const_bytes(lit, span);
        let copied = b.bytes_copy(raw, int_slot, span);
        let len = b.bytes_len(copied, span);
        let st = b.int_to_status(len, span);
        b.ret(st);
        let func = b.try_finish().expect("terminated");
        assert_eq!(
            verify_mir(&func),
            Err(MirVerifyError::TypeMismatch {
                block: entry,
                val: copied,
                expected: MirTy::Int64,
                actual: MirTy::Bytes,
            })
        );
    }
}
