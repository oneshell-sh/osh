use forge_codegen::{CodegenContext, CompiledFunction, Reloc, TargetIsa, Triple};
#[cfg(feature = "opt-o2")]
use forge_opt::OptLevel;
use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
use osh_mir::{
    CmpOp, CompiledPattern, DeoptPoint, LocalSlotMeta, MirBuilder, MirFunction, MirTy, TrimSide,
};

use crate::{JitOptTier, RuntimeHelpers, default_runtime_helpers, lower_mir_to_forge};

fn test_span() -> Span {
    Span::new(SourceId(0), 0, 1)
}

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
    opt_tier: JitOptTier,
) -> CompiledFunction {
    #[cfg(feature = "opt-o2")]
    let (mut module, func_id) = lower_mir_to_forge(mir, helpers).expect("lower MIR to Forge");
    #[cfg(not(feature = "opt-o2"))]
    let (module, func_id) = lower_mir_to_forge(mir, helpers).expect("lower MIR to Forge");

    #[cfg(feature = "opt-o2")]
    if matches!(opt_tier, JitOptTier::Optimizing) {
        forge_opt::optimize_module(&mut module, OptLevel::O2);
    }

    let func = module
        .bodies
        .get(func_id.index())
        .and_then(Option::as_ref)
        .expect("compiled function body present");

    let isa = host_isa();
    let mut cg_ctx = CodegenContext::new();
    cg_ctx.fast = matches!(opt_tier, JitOptTier::FastOsr);
    isa.compile_function(&module.decls, func, &mut cg_ctx)
        .expect("Forge codegen succeeds")
}

fn assert_relocs_identical(left: &[Reloc], right: &[Reloc], label: &str) {
    assert_eq!(left.len(), right.len(), "{label}: reloc count mismatch");
    for (idx, (r1, r2)) in left.iter().zip(right).enumerate() {
        assert_eq!(r1.kind, r2.kind, "{label}: reloc[{idx}] kind mismatch");
        assert_eq!(
            r1.offset, r2.offset,
            "{label}: reloc[{idx}] offset mismatch"
        );
        assert_eq!(
            r1.target, r2.target,
            "{label}: reloc[{idx}] target mismatch"
        );
        assert_eq!(
            r1.addend, r2.addend,
            "{label}: reloc[{idx}] addend mismatch"
        );
    }
}

fn build_determinism_fixture() -> MirFunction {
    let mut interner = Interner::new();
    let sp = test_span();
    let mut b = MirBuilder::new(Some(interner.intern_str("det_fixture")), DialectId::Zsh);
    let slot_acc = b.add_local(LocalSlotMeta {
        name: interner.intern_str("acc"),
        speculated_ty: MirTy::Int64,
        escapes_to_dynamic: false,
    });
    let slot_s = b.add_local(LocalSlotMeta {
        name: interner.intern_str("s"),
        speculated_ty: MirTy::Bytes,
        escapes_to_dynamic: false,
    });
    let lit = b.add_literal("prefix_payload");
    let pat = b.add_pattern(CompiledPattern::SuffixWildcard {
        prefix: SmallBytes::from("prefix_"),
    });

    let entry = b.create_block();
    let header = b.create_loop_header();
    let body = b.create_block();
    let exit = b.create_block();

    let i_phi = b.add_block_param(header, MirTy::Int64);
    let acc_phi = b.add_block_param(header, MirTy::Int64);
    let s_phi = b.add_block_param(header, MirTy::Bytes);
    let deopt = b.add_deopt_point(DeoptPoint {
        tier1_pc: 12,
        live_mappings: [(0, i_phi), (1, acc_phi)].into_iter().collect(),
    });

    b.switch_to_block(entry);
    let zero = b.const_int(0, sp);
    let one = b.const_int(1, sp);
    let limit = b.const_int(64, sp);
    let epoch = b.const_int(5, sp);
    let raw = b.const_bytes(lit, sp);
    b.jump(header, vec![zero, zero, raw]);

    b.switch_to_block(header);
    b.safepoint(deopt, sp);
    b.guard_epoch(epoch, deopt, sp);
    let cond = b.icmp(CmpOp::Lt, i_phi, limit, sp);
    b.branch(cond, body, vec![], exit, vec![]);

    b.switch_to_block(body);
    let trimmed = b.trim_fast(s_phi, pat, TrimSide::Prefix, false, sp);
    let next_acc = b.iadd(acc_phi, i_phi, sp);
    let next_i = b.iadd(i_phi, one, sp);
    b.loop_backedge_tick(0, deopt, sp);
    b.jump(header, vec![next_i, next_acc, trimmed]);

    b.switch_to_block(exit);
    b.store_local_int(slot_acc, acc_phi, sp);
    b.store_local_bytes(slot_s, s_phi, sp);
    let st = b.int_to_status(acc_phi, sp);
    b.ret(st);

    b.build_verified().expect("valid determinism fixture MIR")
}

#[test]
fn compiling_same_mir_twice_is_byte_and_reloc_deterministic() {
    let mir = build_determinism_fixture();
    let helpers = default_runtime_helpers();

    for tier in [JitOptTier::FastOsr, JitOptTier::Optimizing] {
        let first = compile_raw(&mir, &helpers, tier);
        let second = compile_raw(&mir, &helpers, tier);

        assert!(!first.code.is_empty(), "tier={tier:?}: empty code buffer");
        assert!(
            !first.relocs.is_empty(),
            "tier={tier:?}: expected helper relocations in fixture"
        );
        assert_eq!(
            first.code, second.code,
            "tier={tier:?}: machine code bytes differed between compiles"
        );
        assert_relocs_identical(&first.relocs, &second.relocs, &format!("tier={tier:?}"));
    }
}
