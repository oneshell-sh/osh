//! Bottom-up static [`EffectSummary`] analysis for Shell MIR functions.
//!
//! Computes exact purity, external-spawn, process-mutation, dynamic-eval, and Forge JIT
//! eligibility flags across reachable basic blocks and nested `sub_funcs`, marking pure
//! [`MirInst::ExecSubshell`] sites with `inprocess_pure = true`.

use crate::ir::{MirFunction, MirInst, MirTerm};
use crate::opt::compute_rpo;
use crate::types::{BuiltinId, EffectSummary, MirTy};

/// Computes and stores exact [`EffectSummary`] metadata bottom-up across `func` and all
/// nested `func.sub_funcs`, updating `ExecSubshell::inprocess_pure` flags accordingly.
pub fn analyze_effects(func: &mut MirFunction) {
    for sub in &mut func.sub_funcs {
        analyze_effects(sub);
    }
    let _ = analyze_effects_local(func);
}

/// Computes `func.effects` assuming `func.sub_funcs` have already been analyzed.
///
/// Returns the number of [`MirInst::ExecSubshell`] sites promoted from
/// `inprocess_pure = false` to `inprocess_pure = true`.
pub(crate) fn analyze_effects_local(func: &mut MirFunction) -> usize {
    if func.blocks.is_empty() {
        func.effects = EffectSummary::default();
        return 0;
    }

    let rpo = compute_rpo(func);
    let sub_effects: Vec<EffectSummary> = func.sub_funcs.iter().map(|s| s.effects).collect();

    let mut spawns_external = false;
    let mut mutates_process_state = false;
    let mut dynamic_eval = false;
    let mut pure_arith = func.unwind_regions.is_empty();
    let mut pure_inprocess_ok = true;
    let mut jit_eligible = func.unwind_regions.is_empty() && func.blocks[0].params.is_empty();
    let mut subshells_inlined = 0usize;

    for bb in rpo {
        let block = &mut func.blocks[bb.index()];

        for &(_, ty) in &block.params {
            if !is_pure_arith_ty(ty) {
                pure_arith = false;
            }
            if !is_jit_ty(ty) {
                jit_eligible = false;
            }
        }

        if matches!(block.term, MirTerm::SwitchBytes { .. }) {
            pure_arith = false;
            jit_eligible = false;
        }

        for (inst, _) in &mut block.insts {
            match inst {
                MirInst::ConstInt { .. }
                | MirInst::ConstFloat { .. }
                | MirInst::IAdd { .. }
                | MirInst::ISub { .. }
                | MirInst::IMul { .. }
                | MirInst::IDiv { .. }
                | MirInst::ICmp { .. }
                | MirInst::BoolNot { .. }
                | MirInst::IntToStatus { .. }
                | MirInst::LoadLocalInt { .. }
                | MirInst::StoreLocalInt { .. }
                | MirInst::GuardEpoch { .. }
                | MirInst::Safepoint { .. }
                | MirInst::LoopBackedgeTick { .. } => {}

                MirInst::ConstBytes { .. }
                | MirInst::LoadLocalBytes { .. }
                | MirInst::StoreLocalBytes { .. }
                | MirInst::BytesLen { .. }
                | MirInst::BytesEq { .. }
                | MirInst::PatternMatch { .. }
                | MirInst::BytesCopy { .. }
                | MirInst::ArrayGet { .. }
                | MirInst::AssocGet { .. }
                | MirInst::AssocSet { .. }
                | MirInst::TrimFast { .. } => {
                    pure_arith = false;
                }

                MirInst::ReplaceFast { .. }
                | MirInst::LoadDynVar { .. }
                | MirInst::StoreDynVar { .. }
                | MirInst::GuardInt { .. }
                | MirInst::AssocExists { .. }
                | MirInst::ParamExpandGeneral { .. }
                | MirInst::WordBuild { .. } => {
                    pure_arith = false;
                    jit_eligible = false;
                }

                MirInst::ExecBuiltinFast { builtin, .. } => {
                    pure_arith = false;
                    jit_eligible = false;
                    apply_builtin_effects(
                        *builtin,
                        &mut spawns_external,
                        &mut mutates_process_state,
                        &mut dynamic_eval,
                        &mut pure_inprocess_ok,
                    );
                }

                MirInst::ExecSimple { .. }
                | MirInst::ExecPipeline { .. }
                | MirInst::CallShellFunc { .. } => {
                    pure_arith = false;
                    jit_eligible = false;
                    spawns_external = true;
                    mutates_process_state = true;
                    pure_inprocess_ok = false;
                }

                MirInst::ExecSubshell {
                    sub,
                    inprocess_pure,
                    redirs,
                    ..
                } => {
                    pure_arith = false;
                    jit_eligible = false;

                    if let Some(&child) = sub_effects.get(*sub as usize) {
                        let can_inline = child.pure_inprocess && redirs.is_none();
                        if can_inline && !*inprocess_pure {
                            subshells_inlined += 1;
                        }
                        *inprocess_pure = can_inline;

                        if child.spawns_external {
                            spawns_external = true;
                        }
                        if child.dynamic_eval {
                            dynamic_eval = true;
                        }
                        if redirs.is_some() {
                            mutates_process_state = true;
                        }
                        if !can_inline {
                            pure_inprocess_ok = false;
                        }
                    } else {
                        *inprocess_pure = false;
                        spawns_external = true;
                        pure_inprocess_ok = false;
                    }
                }
            }
        }
    }

    let pure_inprocess =
        pure_inprocess_ok && !spawns_external && !mutates_process_state && !dynamic_eval;
    func.effects = EffectSummary {
        pure_arith: pure_arith && pure_inprocess,
        pure_inprocess,
        spawns_external,
        mutates_process_state,
        dynamic_eval,
        jit_eligible,
    };

    subshells_inlined
}

const fn is_pure_arith_ty(ty: MirTy) -> bool {
    matches!(
        ty,
        MirTy::Int64 | MirTy::Float64 | MirTy::Bool | MirTy::Status
    )
}

const fn is_jit_ty(ty: MirTy) -> bool {
    matches!(
        ty,
        MirTy::Int64 | MirTy::Float64 | MirTy::Bool | MirTy::Status | MirTy::Bytes
    )
}

fn apply_builtin_effects(
    builtin: BuiltinId,
    spawns_external: &mut bool,
    mutates_process_state: &mut bool,
    dynamic_eval: &mut bool,
    pure_inprocess_ok: &mut bool,
) {
    match builtin {
        BuiltinId::Eval | BuiltinId::Source => {
            *spawns_external = true;
            *mutates_process_state = true;
            *dynamic_eval = true;
            *pure_inprocess_ok = false;
        }
        BuiltinId::Builtin => {
            *mutates_process_state = true;
            *dynamic_eval = true;
            *pure_inprocess_ok = false;
        }
        BuiltinId::Command => {
            *spawns_external = true;
            *mutates_process_state = true;
            *pure_inprocess_ok = false;
        }
        BuiltinId::Exec => {
            *spawns_external = true;
            *mutates_process_state = true;
            *pure_inprocess_ok = false;
        }
        BuiltinId::Cd | BuiltinId::Exit => {
            *mutates_process_state = true;
            *pure_inprocess_ok = false;
        }
        BuiltinId::Read => {
            *pure_inprocess_ok = false;
        }
        BuiltinId::True
        | BuiltinId::False
        | BuiltinId::Colon
        | BuiltinId::Echo
        | BuiltinId::Print
        | BuiltinId::Printf
        | BuiltinId::Test
        | BuiltinId::Bracket
        | BuiltinId::Pwd
        | BuiltinId::Export
        | BuiltinId::Local
        | BuiltinId::Typeset
        | BuiltinId::Unset
        | BuiltinId::Shift
        | BuiltinId::Set
        | BuiltinId::Setopt
        | BuiltinId::Unsetopt
        | BuiltinId::Emulate
        | BuiltinId::Return
        | BuiltinId::Break
        | BuiltinId::Continue => {}
    }
}
