use forge_ir::builder::{FunctionBuilder, SsaState};
use forge_ir::{
    BinaryOp, Block, FuncId, Function, IntCC, Linkage, MemFlags, Module, Signature, Type, Value,
};
use osh_mir::{
    CmpOp, CompiledPattern, MirBlockId, MirFunction, MirInst, MirTerm, MirTy, MirVal, TrimSide,
    verify_mir,
};

use crate::abi::{
    JitCompileError, JitExecCtx, JitExitCode, RT_ARRAY_GET_SYMBOL, RT_ASSOC_GET_SYMBOL,
    RT_ASSOC_SET_SYMBOL, RT_BYTES_COPY_SYMBOL, RT_BYTES_EQ_SYMBOL, RT_PATTERN_MATCH_SYMBOL,
    RT_TRIM_FAST_SYMBOL, RT_TRIM_LIT_PREFIX_SYMBOL, RT_TRIM_LIT_SUFFIX_SYMBOL, RuntimeHelpers,
};
use crate::osr_rt::{FAST_SLICE_LEN_OFFSET, FAST_SLICE_SHIFT, OSR_BRIDGE_SLICES_PTR_OFFSET};

/// Lowers a verified [`MirFunction`] into a self-contained [`forge_ir::Module`] exporting
/// a single C-ABI entry function `fn(ctx_ptr: i64) -> i32`.
///
/// Runs [`verify_mir`] before lowering so invalid MIR never reaches native codegen.
/// In debug and test builds, also verifies the generated Forge IR via
/// [`forge_ir::verify::verify_module`].
///
/// # Errors
///
/// Returns [`JitCompileError`] if MIR verification fails, the entry block declares
/// parameters, the function contains unsupported MIR types, instructions, or terminators,
/// a required runtime helper is missing from `helpers`, or Forge IR verification fails.
pub fn lower_mir_to_forge(
    mir: &MirFunction,
    helpers: &RuntimeHelpers,
) -> Result<(Module, FuncId), JitCompileError> {
    verify_mir(mir)?;

    let entry_params = mir.blocks[0].params.len();
    if entry_params != 0 {
        return Err(JitCompileError::EntryBlockHasParams {
            count: entry_params,
        });
    }

    let rpo = compute_rpo(mir);
    let mut module = Module::new();
    let func_name = match mir.name {
        Some(sym) => format!("osh_jit_sym_{}", sym.0),
        None => "osh_jit_entry".to_owned(),
    };
    let sig = Signature::new(&[Type::I64], &[Type::I32]);
    let func_id = module.declare_func(&func_name, sig.clone(), Linkage::Export);

    let mut func = Function::new(&func_name, sig);
    let mut ssa = SsaState::default();
    {
        let builder = FunctionBuilder::new(&mut func, &mut ssa);
        let mut lowerer = Lowerer::new(mir, helpers, &mut module, builder);
        lowerer.lower_blocks(&rpo)?;
        lowerer.finish();
    }

    module.define_func(func_id, func);

    #[cfg(any(debug_assertions, test))]
    forge_ir::verify::verify_module(&module)
        .map_err(|err| JitCompileError::ForgeVerify(err.to_string()))?;

    Ok((module, func_id))
}

struct Lowerer<'a, 'b> {
    mir: &'a MirFunction,
    helpers: &'a RuntimeHelpers,
    module: &'a mut Module,
    builder: FunctionBuilder<'b>,
    ctx_ptr: Value,
    slots_ptr: Value,
    sig_ptr: Value,
    block_map: Vec<Option<Block>>,
    val_map: Vec<Option<Value>>,
    const_ints: Vec<Option<i64>>,
    trim_fast_callee: Option<FuncId>,
    trim_lit_prefix_callee: Option<FuncId>,
    trim_lit_suffix_callee: Option<FuncId>,
    bytes_eq_callee: Option<FuncId>,
    pattern_match_callee: Option<FuncId>,
    bytes_copy_callee: Option<FuncId>,
    array_get_callee: Option<FuncId>,
    assoc_get_callee: Option<FuncId>,
    assoc_set_callee: Option<FuncId>,
}

impl<'a, 'b> Lowerer<'a, 'b> {
    fn new(
        mir: &'a MirFunction,
        helpers: &'a RuntimeHelpers,
        module: &'a mut Module,
        mut builder: FunctionBuilder<'b>,
    ) -> Self {
        let prologue = builder.create_block();
        let ctx_ptr = builder.append_block_param(prologue, Type::I64);
        builder.switch_to_block(prologue);
        let slots_ptr = builder.load(
            Type::I64,
            MemFlags::default(),
            ctx_ptr,
            JitExecCtx::OFFSET_LOCAL_SLOTS_PTR,
        );
        let sig_ptr = builder.load(
            Type::I64,
            MemFlags::default(),
            ctx_ptr,
            JitExecCtx::OFFSET_PENDING_SIGNALS_PTR,
        );

        Self {
            mir,
            helpers,
            module,
            builder,
            ctx_ptr,
            slots_ptr,
            sig_ptr,
            block_map: vec![None; mir.blocks.len()],
            val_map: vec![None; mir.val_types.len()],
            const_ints: vec![None; mir.val_types.len()],
            trim_fast_callee: None,
            trim_lit_prefix_callee: None,
            trim_lit_suffix_callee: None,
            bytes_eq_callee: None,
            pattern_match_callee: None,
            bytes_copy_callee: None,
            array_get_callee: None,
            assoc_get_callee: None,
            assoc_set_callee: None,
        }
    }

    fn lower_blocks(&mut self, rpo: &[MirBlockId]) -> Result<(), JitCompileError> {
        // Pass 1: create all reachable Forge blocks and their SSA block parameters.
        for &bb in rpo {
            let fbb = self.builder.create_block();
            self.block_map[bb.index()] = Some(fbb);
            for &(mir_val, mir_ty) in &self.mir.blocks[bb.index()].params {
                let fty = mir_ty_to_forge(mir_ty)?;
                let fval = self.builder.append_block_param(fbb, fty);
                self.val_map[mir_val.index()] = Some(fval);
            }
        }

        // Branch from the ABI prologue into MIR entry block `bb0`.
        let entry_fbb = self.forge_block(MirBlockId(0));
        self.builder.jump(entry_fbb, &[]);

        // Pass 2: lower instructions and terminators in RPO (dominators before uses).
        for &bb in rpo {
            let fbb = self.forge_block(bb);
            self.builder.switch_to_block(fbb);
            let mir_block = &self.mir.blocks[bb.index()];
            for (inst, _span) in &mir_block.insts {
                self.lower_inst(bb, inst)?;
            }
            self.lower_term(bb, &mir_block.term)?;
        }

        Ok(())
    }

    fn finish(self) {
        self.builder.finalize();
    }

    fn forge_block(&self, bb: MirBlockId) -> Block {
        self.block_map[bb.index()].expect("reachable MIR block must have a mapped Forge block")
    }

    fn val(&self, v: MirVal) -> Value {
        self.val_map[v.index()].expect("verified MIR value must be defined before use in RPO")
    }

    fn def(&mut self, dst: MirVal, fval: Value) {
        self.val_map[dst.index()] = Some(fval);
    }

    fn map_args(&self, args: &[MirVal]) -> Vec<Value> {
        args.iter().map(|&v| self.val(v)).collect()
    }

    fn lower_inst(&mut self, bb: MirBlockId, inst: &MirInst) -> Result<(), JitCompileError> {
        match *inst {
            MirInst::ConstInt { dst, val } => {
                self.const_ints[dst.index()] = Some(val);
                let v = self.builder.iconst(Type::I64, val);
                self.def(dst, v);
            }
            MirInst::ConstFloat { dst, val } => {
                let v = self.builder.f64const(val);
                self.def(dst, v);
            }
            MirInst::ConstBytes { dst, lit } => {
                let v = self.builder.iconst(Type::I64, i64::from(lit));
                self.def(dst, v);
            }
            MirInst::IAdd { dst, lhs, rhs } => {
                let v = if let Some(imm) = self.const_ints[rhs.index()] {
                    self.builder.iadd_imm(self.val(lhs), imm)
                } else if let Some(imm) = self.const_ints[lhs.index()] {
                    self.builder.iadd_imm(self.val(rhs), imm)
                } else {
                    self.builder.iadd(self.val(lhs), self.val(rhs))
                };
                self.def(dst, v);
            }
            MirInst::ISub { dst, lhs, rhs } => {
                let v = if let Some(imm) = self.const_ints[rhs.index()]
                    && let Some(neg) = imm.checked_neg()
                {
                    self.builder.iadd_imm(self.val(lhs), neg)
                } else {
                    self.builder.isub(self.val(lhs), self.val(rhs))
                };
                self.def(dst, v);
            }
            MirInst::IMul { dst, lhs, rhs } => {
                let v = if let Some(imm) = self.const_ints[rhs.index()] {
                    self.builder.imul_imm(self.val(lhs), imm)
                } else if let Some(imm) = self.const_ints[lhs.index()] {
                    self.builder.imul_imm(self.val(rhs), imm)
                } else {
                    self.builder.imul(self.val(lhs), self.val(rhs))
                };
                self.def(dst, v);
            }
            MirInst::IDiv { dst, lhs, rhs } => {
                self.lower_idiv(dst, lhs, rhs);
            }
            MirInst::ICmp { dst, op, lhs, rhs } => {
                let v = if let Some(imm) = self.const_ints[rhs.index()] {
                    self.builder
                        .icmp_imm(cmp_op_to_intcc(op), self.val(lhs), imm)
                } else {
                    self.builder
                        .icmp(cmp_op_to_intcc(op), self.val(lhs), self.val(rhs))
                };
                self.def(dst, v);
            }
            MirInst::BoolNot { dst, src } => {
                let v = self.builder.icmp_imm(IntCC::Eq, self.val(src), 0);
                self.def(dst, v);
            }
            MirInst::IntToStatus { dst, src } => {
                // Shell arithmetic status: 0 => exit 1 (falsy), non-zero => exit 0 (truthy).
                let is_zero = self.builder.icmp_imm(IntCC::Eq, self.val(src), 0);
                let one = self.builder.iconst(Type::I32, 1);
                let zero = self.builder.iconst(Type::I32, 0);
                let status = self.builder.select(is_zero, one, zero);
                self.def(dst, status);
            }
            MirInst::LoadLocalInt { dst, slot } | MirInst::LoadLocalBytes { dst, slot } => {
                let byte_off = i32::from(slot.0) * 8;
                let v = self
                    .builder
                    .load(Type::I64, MemFlags::default(), self.slots_ptr, byte_off);
                self.def(dst, v);
            }
            MirInst::StoreLocalInt { slot, val } | MirInst::StoreLocalBytes { slot, val } => {
                let byte_off = i32::from(slot.0) * 8;
                self.builder
                    .store(MemFlags::default(), self.val(val), self.slots_ptr, byte_off);
            }
            MirInst::GuardEpoch {
                expected_epoch_val,
                deopt,
            } => {
                let epoch_ptr = self.builder.load(
                    Type::I64,
                    MemFlags::default(),
                    self.ctx_ptr,
                    JitExecCtx::OFFSET_SCOPE_EPOCH_PTR,
                );
                let actual = self
                    .builder
                    .load(Type::I64, MemFlags::default(), epoch_ptr, 0);
                let expected = self.val(expected_epoch_val);
                let mismatch = self.builder.icmp(IntCC::Ne, actual, expected);
                self.emit_cold_guard(mismatch, deopt.0, JitExitCode::DeoptScopeEpochChanged);
            }
            MirInst::Safepoint { deopt } | MirInst::LoopBackedgeTick { deopt, .. } => {
                // Volatile load prevents forge-opt from hoisting or eliminating signal polls.
                let pending = self
                    .builder
                    .load(Type::I64, MemFlags::VOLATILE, self.sig_ptr, 0);
                let has_signal = self.builder.icmp_imm(IntCC::Ne, pending, 0);
                self.emit_cold_guard(has_signal, deopt.0, JitExitCode::DeoptSignalPending);
            }
            MirInst::BytesLen { dst, src } => {
                // Direct inline load of `FastSlice::len` (`u32`) from `OsrBridge::slices_ptr` — zero call.
                let bridge_ptr = self.builder.load(
                    Type::I64,
                    MemFlags::default(),
                    self.ctx_ptr,
                    JitExecCtx::OFFSET_STATE_PTR,
                );
                let slices_ptr = self.builder.load(
                    Type::I64,
                    MemFlags::default(),
                    bridge_ptr,
                    OSR_BRIDGE_SLICES_PTR_OFFSET,
                );
                let shift = self.builder.iconst(Type::I64, FAST_SLICE_SHIFT);
                let byte_off = self.builder.ishl(self.val(src), shift);
                let elem_ptr = self.builder.iadd(slices_ptr, byte_off);
                let len32 = self.builder.load(
                    Type::I32,
                    MemFlags::default(),
                    elem_ptr,
                    FAST_SLICE_LEN_OFFSET,
                );
                let len64 = self.builder.int_cast(len32, Type::I64, false);
                self.def(dst, len64);
            }
            MirInst::BytesEq { dst, lhs, rhs } => {
                let callee =
                    self.ensure_helper_3_to_1(RT_BYTES_EQ_SYMBOL, |s| &mut s.bytes_eq_callee)?;
                let l = self.val(lhs);
                let r = self.val(rhs);
                let call = self
                    .builder
                    .call(callee, &[self.ctx_ptr, l, r], &[Type::I64]);
                let raw = self.builder.func.first_result(call);
                let flag = self.builder.icmp_imm(IntCC::Ne, raw, 0);
                self.def(dst, flag);
            }
            MirInst::PatternMatch { dst, src, pat } => {
                let callee = self.ensure_helper_3_to_1(RT_PATTERN_MATCH_SYMBOL, |s| {
                    &mut s.pattern_match_callee
                })?;
                let s = self.val(src);
                let p = self.builder.iconst(Type::I64, i64::from(pat));
                let call = self
                    .builder
                    .call(callee, &[self.ctx_ptr, s, p], &[Type::I64]);
                let raw = self.builder.func.first_result(call);
                let flag = self.builder.icmp_imm(IntCC::Ne, raw, 0);
                self.def(dst, flag);
            }
            MirInst::BytesCopy { dst, src, slot } => {
                let callee =
                    self.ensure_helper_3_to_1(RT_BYTES_COPY_SYMBOL, |s| &mut s.bytes_copy_callee)?;
                let s = self.val(src);
                let slot_val = self.builder.iconst(Type::I64, i64::from(slot.0));
                let call = self
                    .builder
                    .call(callee, &[self.ctx_ptr, s, slot_val], &[Type::I64]);
                let res = self.builder.func.first_result(call);
                self.def(dst, res);
            }
            MirInst::ArrayGet {
                dst,
                arr_slot,
                index,
                one_based,
            } => {
                let callee =
                    self.ensure_helper_4_to_1(RT_ARRAY_GET_SYMBOL, |s| &mut s.array_get_callee)?;
                let a = self.builder.iconst(Type::I64, i64::from(arr_slot));
                let idx = self.val(index);
                let base = self.builder.iconst(Type::I64, i64::from(one_based));
                let call = self
                    .builder
                    .call(callee, &[self.ctx_ptr, a, idx, base], &[Type::I64]);
                let res = self.builder.func.first_result(call);
                self.def(dst, res);
            }
            MirInst::AssocGet {
                dst,
                key,
                cache_slot,
                ..
            } => {
                let callee =
                    self.ensure_helper_3_to_1(RT_ASSOC_GET_SYMBOL, |s| &mut s.assoc_get_callee)?;
                let slot_val = self.builder.iconst(Type::I64, i64::from(cache_slot));
                let k = self.val(key);
                let call = self
                    .builder
                    .call(callee, &[self.ctx_ptr, slot_val, k], &[Type::I64]);
                let res = self.builder.func.first_result(call);
                self.def(dst, res);
            }
            MirInst::AssocSet {
                key,
                val,
                cache_slot,
                ..
            } => {
                let callee = self.ensure_assoc_set_callee()?;
                let slot_val = self.builder.iconst(Type::I64, i64::from(cache_slot));
                let k = self.val(key);
                let v = self.val(val);
                let _ = self
                    .builder
                    .call(callee, &[self.ctx_ptr, slot_val, k, v], &[]);
            }
            MirInst::TrimFast {
                dst,
                src,
                pat,
                side,
                longest,
            } => {
                let src_val = self.val(src);
                let pat_val = self.builder.iconst(Type::I64, i64::from(pat));
                let is_lit = matches!(
                    self.mir.patterns.get(pat as usize),
                    Some(CompiledPattern::Literal(_))
                );
                let call_inst = if is_lit && let Some(spec_callee) = self.try_trim_lit_callee(side)
                {
                    self.builder
                        .call(spec_callee, &[self.ctx_ptr, src_val, pat_val], &[Type::I64])
                } else {
                    let callee = self.ensure_trim_fast_callee()?;
                    let side_val = self.builder.iconst(
                        Type::I64,
                        match side {
                            TrimSide::Prefix => 0,
                            TrimSide::Suffix => 1,
                        },
                    );
                    let longest_val = self.builder.iconst(Type::I64, i64::from(longest));
                    self.builder.call(
                        callee,
                        &[self.ctx_ptr, src_val, pat_val, side_val, longest_val],
                        &[Type::I64],
                    )
                };
                let res = self.builder.func.first_result(call_inst);
                self.def(dst, res);
            }
            MirInst::LoadDynVar { .. } => return unsupported_inst(bb, "load.dyn"),
            MirInst::StoreDynVar { .. } => return unsupported_inst(bb, "store.dyn"),
            MirInst::GuardInt { .. } => return unsupported_inst(bb, "guard.int"),
            MirInst::ReplaceFast { .. } => return unsupported_inst(bb, "replace.fast"),
            MirInst::AssocExists { .. } => return unsupported_inst(bb, "assoc.exists"),
            MirInst::ParamExpandGeneral { .. } => return unsupported_inst(bb, "param.expand"),
            MirInst::WordBuild { .. } => return unsupported_inst(bb, "word.build"),
            MirInst::ExecBuiltinFast { .. } => return unsupported_inst(bb, "exec.builtin"),
            MirInst::ExecSimple { .. } => return unsupported_inst(bb, "exec.simple"),
            MirInst::ExecPipeline { .. } => return unsupported_inst(bb, "exec.pipeline"),
            MirInst::ExecSubshell { .. } => return unsupported_inst(bb, "exec.subshell"),
            MirInst::CallShellFunc { .. } => return unsupported_inst(bb, "call.func"),
        }
        Ok(())
    }

    fn lower_idiv(&mut self, dst: MirVal, lhs: MirVal, rhs: MirVal) {
        let lhs_val = self.val(lhs);
        let rhs_val = self.val(rhs);

        // Guard divisor == 0 so x86-64 `idiv` never traps with SIGFPE.
        let is_zero = self.builder.icmp_imm(IntCC::Eq, rhs_val, 0);
        self.emit_cold_guard(is_zero, 0, JitExitCode::DeoptRuntimeError);

        // Guard `i64::MIN / -1` signed overflow, which also raises SIGFPE on x86-64.
        let is_min = self.builder.icmp_imm(IntCC::Eq, lhs_val, i64::MIN);
        let is_neg1 = self.builder.icmp_imm(IntCC::Eq, rhs_val, -1);
        let is_overflow = self.builder.band(is_min, is_neg1);
        self.emit_cold_guard(is_overflow, 0, JitExitCode::DeoptIntOverflow);

        let quotient = self.builder.binary(BinaryOp::Sdiv, lhs_val, rhs_val);
        self.def(dst, quotient);
    }

    fn emit_cold_guard(&mut self, fail_cond: Value, deopt_id: u32, exit_code: JitExitCode) {
        let deopt_bb = self.builder.create_block();
        let cont_bb = self.builder.create_block();
        self.builder.set_cold(deopt_bb);
        self.builder.brif(fail_cond, deopt_bb, &[], cont_bb, &[]);

        self.builder.switch_to_block(deopt_bb);
        let deopt_val = self.builder.iconst(Type::I32, i64::from(deopt_id));
        self.builder.store(
            MemFlags::default(),
            deopt_val,
            self.ctx_ptr,
            JitExecCtx::OFFSET_DEOPT_ID,
        );
        let code_val = self.builder.iconst(Type::I32, i64::from(exit_code as i32));
        self.builder.ret(&[code_val]);

        self.builder.switch_to_block(cont_bb);
    }

    fn try_trim_lit_callee(&mut self, side: TrimSide) -> Option<FuncId> {
        let (slot, sym) = match side {
            TrimSide::Prefix => (&mut self.trim_lit_prefix_callee, RT_TRIM_LIT_PREFIX_SYMBOL),
            TrimSide::Suffix => (&mut self.trim_lit_suffix_callee, RT_TRIM_LIT_SUFFIX_SYMBOL),
        };
        if let Some(id) = *slot {
            return Some(id);
        }
        self.helpers.addr(sym)?;
        let sig = Signature::new(&[Type::I64, Type::I64, Type::I64], &[Type::I64]);
        let id = self.module.declare_func(sym, sig, Linkage::Import);
        *slot = Some(id);
        Some(id)
    }

    fn ensure_trim_fast_callee(&mut self) -> Result<FuncId, JitCompileError> {
        if let Some(id) = self.trim_fast_callee {
            return Ok(id);
        }
        if self.helpers.addr(RT_TRIM_FAST_SYMBOL).is_none() {
            return Err(JitCompileError::UnresolvedSymbol {
                name: RT_TRIM_FAST_SYMBOL.to_owned(),
            });
        }
        let sig = Signature::new(
            &[Type::I64, Type::I64, Type::I64, Type::I64, Type::I64],
            &[Type::I64],
        );
        let id = self
            .module
            .declare_func(RT_TRIM_FAST_SYMBOL, sig, Linkage::Import);
        self.trim_fast_callee = Some(id);
        Ok(id)
    }

    fn ensure_helper_3_to_1(
        &mut self,
        sym: &str,
        slot: impl Fn(&mut Self) -> &mut Option<FuncId>,
    ) -> Result<FuncId, JitCompileError> {
        if let Some(id) = *slot(self) {
            return Ok(id);
        }
        if self.helpers.addr(sym).is_none() {
            return Err(JitCompileError::UnresolvedSymbol {
                name: sym.to_owned(),
            });
        }
        let sig = Signature::new(&[Type::I64, Type::I64, Type::I64], &[Type::I64]);
        let id = self.module.declare_func(sym, sig, Linkage::Import);
        *slot(self) = Some(id);
        Ok(id)
    }

    fn ensure_helper_4_to_1(
        &mut self,
        sym: &str,
        slot: impl Fn(&mut Self) -> &mut Option<FuncId>,
    ) -> Result<FuncId, JitCompileError> {
        if let Some(id) = *slot(self) {
            return Ok(id);
        }
        if self.helpers.addr(sym).is_none() {
            return Err(JitCompileError::UnresolvedSymbol {
                name: sym.to_owned(),
            });
        }
        let sig = Signature::new(&[Type::I64, Type::I64, Type::I64, Type::I64], &[Type::I64]);
        let id = self.module.declare_func(sym, sig, Linkage::Import);
        *slot(self) = Some(id);
        Ok(id)
    }

    fn ensure_assoc_set_callee(&mut self) -> Result<FuncId, JitCompileError> {
        if let Some(id) = self.assoc_set_callee {
            return Ok(id);
        }
        if self.helpers.addr(RT_ASSOC_SET_SYMBOL).is_none() {
            return Err(JitCompileError::UnresolvedSymbol {
                name: RT_ASSOC_SET_SYMBOL.to_owned(),
            });
        }
        let sig = Signature::new(&[Type::I64, Type::I64, Type::I64, Type::I64], &[]);
        let id = self
            .module
            .declare_func(RT_ASSOC_SET_SYMBOL, sig, Linkage::Import);
        self.assoc_set_callee = Some(id);
        Ok(id)
    }

    fn lower_term(&mut self, bb: MirBlockId, term: &MirTerm) -> Result<(), JitCompileError> {
        match term {
            MirTerm::Jump { target, args } => {
                let target_fbb = self.forge_block(*target);
                let fargs = self.map_args(args);
                self.builder.jump(target_fbb, &fargs);
            }
            MirTerm::Branch {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                let cond_val = self.val(*cond);
                let then_fbb = self.forge_block(*then_bb);
                let else_fbb = self.forge_block(*else_bb);
                let fthen = self.map_args(then_args);
                let felse = self.map_args(else_args);
                self.builder
                    .brif(cond_val, then_fbb, &fthen, else_fbb, &felse);
            }
            MirTerm::Return { status } => {
                let status_val = self.val(*status);
                self.builder.store(
                    MemFlags::default(),
                    status_val,
                    self.ctx_ptr,
                    JitExecCtx::OFFSET_LAST_STATUS,
                );
                let ok = self
                    .builder
                    .iconst(Type::I32, i64::from(JitExitCode::Completed as i32));
                self.builder.ret(&[ok]);
            }
            MirTerm::SwitchBytes { .. } => {
                return Err(JitCompileError::UnsupportedTerminator {
                    block: bb,
                    term: "switch.bytes",
                });
            }
        }
        Ok(())
    }
}

fn unsupported_inst(block: MirBlockId, op: &'static str) -> Result<(), JitCompileError> {
    Err(JitCompileError::UnsupportedInstruction { block, op })
}

fn mir_ty_to_forge(ty: MirTy) -> Result<Type, JitCompileError> {
    match ty {
        MirTy::Int64 | MirTy::Bytes => Ok(Type::I64),
        MirTy::Float64 => Ok(Type::F64),
        MirTy::Bool => Ok(Type::I8),
        MirTy::Status => Ok(Type::I32),
        MirTy::Fields | MirTy::RedirPlan | MirTy::DynVal => {
            Err(JitCompileError::UnsupportedType { ty })
        }
    }
}

fn cmp_op_to_intcc(op: CmpOp) -> IntCC {
    match op {
        CmpOp::Eq => IntCC::Eq,
        CmpOp::Ne => IntCC::Ne,
        CmpOp::Lt => IntCC::Slt,
        CmpOp::Le => IntCC::Sle,
        CmpOp::Gt => IntCC::Sgt,
        CmpOp::Ge => IntCC::Sge,
    }
}

/// Computes Reverse Post-Order over blocks reachable from `MirBlockId(0)`.
fn compute_rpo(mir: &MirFunction) -> Vec<MirBlockId> {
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
