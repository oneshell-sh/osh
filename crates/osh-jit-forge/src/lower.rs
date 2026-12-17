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
use crate::osr_rt::{
    FAST_PAT_SIZE, FAST_PAT_SLOT_A_OFFSET, FAST_PAT_SLOT_B_OFFSET, FAST_PAT_TOGGLE_OFFSET,
    FAST_SLICE_LEN_OFFSET, FAST_SLICE_PAD_OFFSET, FAST_SLICE_PTR_OFFSET, FAST_SLICE_SHIFT,
    OSR_BRIDGE_FAST_PATS_PTR_OFFSET, OSR_BRIDGE_SLICES_PTR_OFFSET,
};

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

const H_TRIM_FAST: usize = 0;
const H_TRIM_PRE: usize = 1;
const H_TRIM_SUF: usize = 2;
const H_BYTES_EQ: usize = 3;
const H_PAT_MATCH: usize = 4;
const H_BYTES_COPY: usize = 5;
const H_ARR_GET: usize = 6;
const H_ASSOC_GET: usize = 7;
const H_ASSOC_SET: usize = 8;

struct Lowerer<'a, 'b> {
    mir: &'a MirFunction,
    helpers: &'a RuntimeHelpers,
    module: &'a mut Module,
    builder: FunctionBuilder<'b>,
    ctx_ptr: Value,
    slots_ptr: Value,
    sig_ptr: Value,
    slices_ptr: Option<Value>,
    fast_pats_ptr: Option<Value>,
    block_map: Vec<Option<Block>>,
    val_map: Vec<Option<Value>>,
    const_ints: Vec<Option<i64>>,
    callees: [Option<FuncId>; 9],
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
        let mf = MemFlags::default();
        let slots_ptr = builder.load(Type::I64, mf, ctx_ptr, JitExecCtx::OFFSET_LOCAL_SLOTS_PTR);
        let sig_ptr = builder.load(
            Type::I64,
            mf,
            ctx_ptr,
            JitExecCtx::OFFSET_PENDING_SIGNALS_PTR,
        );
        let (mut uses_slices, mut uses_fast_pats) = (false, false);
        for (inst, _) in mir.blocks.iter().flat_map(|b| &b.insts) {
            match *inst {
                MirInst::BytesLen { .. } => uses_slices = true,
                MirInst::TrimFast { pat, .. }
                    if matches!(
                        mir.patterns.get(pat as usize),
                        Some(CompiledPattern::Literal(lit)) if (1..=8).contains(&lit.len())
                    ) =>
                {
                    (uses_slices, uses_fast_pats) = (true, true);
                }
                _ => {}
            }
        }
        let (slices_ptr, fast_pats_ptr) = if uses_slices {
            let bridge = builder.load(Type::I64, mf, ctx_ptr, JitExecCtx::OFFSET_STATE_PTR);
            let sp = builder.load(Type::I64, mf, bridge, OSR_BRIDGE_SLICES_PTR_OFFSET);
            let fp = uses_fast_pats
                .then(|| builder.load(Type::I64, mf, bridge, OSR_BRIDGE_FAST_PATS_PTR_OFFSET));
            (Some(sp), fp)
        } else {
            (None, None)
        };

        Self {
            mir,
            helpers,
            module,
            builder,
            ctx_ptr,
            slots_ptr,
            sig_ptr,
            slices_ptr,
            fast_pats_ptr,
            block_map: vec![None; mir.blocks.len()],
            val_map: vec![None; mir.val_types.len()],
            const_ints: vec![None; mir.val_types.len()],
            callees: [None; 9],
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

    fn ld(&mut self, ty: Type, base: Value, off: i32) -> Value {
        self.builder.load(ty, MemFlags::default(), base, off)
    }

    fn st(&mut self, val: Value, base: Value, off: i32) {
        self.builder.store(MemFlags::default(), val, base, off);
    }

    fn c64(&mut self, v: i64) -> Value {
        self.builder.iconst(Type::I64, v)
    }

    fn call_helper_i64(
        &mut self,
        idx: usize,
        sym: &str,
        args: &[Value],
    ) -> Result<Value, JitCompileError> {
        let params = [Type::I64; 5];
        let callee = self.ensure_helper(idx, sym, &params[..args.len()], &[Type::I64])?;
        let call = self.builder.call(callee, args, &[Type::I64]);
        Ok(self.builder.func.first_result(call))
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
                let v = self.ld(Type::I64, self.slots_ptr, i32::from(slot.0) * 8);
                self.def(dst, v);
            }
            MirInst::StoreLocalInt { slot, val } | MirInst::StoreLocalBytes { slot, val } => {
                let v = self.val(val);
                self.st(v, self.slots_ptr, i32::from(slot.0) * 8);
            }
            MirInst::GuardEpoch {
                expected_epoch_val,
                deopt,
            } => {
                let epoch_ptr =
                    self.ld(Type::I64, self.ctx_ptr, JitExecCtx::OFFSET_SCOPE_EPOCH_PTR);
                let actual = self.ld(Type::I64, epoch_ptr, 0);
                let mismatch = self
                    .builder
                    .icmp(IntCC::Ne, actual, self.val(expected_epoch_val));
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
                let slices_ptr = self.slices_ptr.expect("hoisted slices_ptr");
                let shift = self.builder.iconst(Type::I64, FAST_SLICE_SHIFT);
                let byte_off = self.builder.ishl(self.val(src), shift);
                let elem_ptr = self.builder.iadd(slices_ptr, byte_off);
                let len32 = self.ld(Type::I32, elem_ptr, FAST_SLICE_LEN_OFFSET);
                let len64 = self.builder.int_cast(len32, Type::I64, false);
                self.def(dst, len64);
            }
            MirInst::BytesEq { dst, lhs, rhs } => {
                let (l, r) = (self.val(lhs), self.val(rhs));
                let raw =
                    self.call_helper_i64(H_BYTES_EQ, RT_BYTES_EQ_SYMBOL, &[self.ctx_ptr, l, r])?;
                let flag = self.builder.icmp_imm(IntCC::Ne, raw, 0);
                self.def(dst, flag);
            }
            MirInst::PatternMatch { dst, src, pat } => {
                let (s, p) = (
                    self.val(src),
                    self.builder.iconst(Type::I64, i64::from(pat)),
                );
                let raw = self.call_helper_i64(
                    H_PAT_MATCH,
                    RT_PATTERN_MATCH_SYMBOL,
                    &[self.ctx_ptr, s, p],
                )?;
                let flag = self.builder.icmp_imm(IntCC::Ne, raw, 0);
                self.def(dst, flag);
            }
            MirInst::BytesCopy { dst, src, slot } => {
                let (s, sv) = (
                    self.val(src),
                    self.builder.iconst(Type::I64, i64::from(slot.0)),
                );
                let res = self.call_helper_i64(
                    H_BYTES_COPY,
                    RT_BYTES_COPY_SYMBOL,
                    &[self.ctx_ptr, s, sv],
                )?;
                self.def(dst, res);
            }
            MirInst::ArrayGet {
                dst,
                arr_slot,
                index,
                one_based,
            } => {
                let a = self.builder.iconst(Type::I64, i64::from(arr_slot));
                let idx = self.val(index);
                let base = self.builder.iconst(Type::I64, i64::from(one_based));
                let res = self.call_helper_i64(
                    H_ARR_GET,
                    RT_ARRAY_GET_SYMBOL,
                    &[self.ctx_ptr, a, idx, base],
                )?;
                self.def(dst, res);
            }
            MirInst::AssocGet {
                dst,
                key,
                cache_slot,
                ..
            } => {
                let sv = self.builder.iconst(Type::I64, i64::from(cache_slot));
                let k = self.val(key);
                let res =
                    self.call_helper_i64(H_ASSOC_GET, RT_ASSOC_GET_SYMBOL, &[self.ctx_ptr, sv, k])?;
                self.def(dst, res);
            }
            MirInst::AssocSet {
                key,
                val,
                cache_slot,
                ..
            } => {
                let callee = self.ensure_helper(
                    H_ASSOC_SET,
                    RT_ASSOC_SET_SYMBOL,
                    &[Type::I64, Type::I64, Type::I64, Type::I64],
                    &[],
                )?;
                let sv = self.builder.iconst(Type::I64, i64::from(cache_slot));
                let (k, v) = (self.val(key), self.val(val));
                let _ = self.builder.call(callee, &[self.ctx_ptr, sv, k, v], &[]);
            }
            MirInst::TrimFast {
                dst,
                src,
                pat,
                side,
                longest,
            } => {
                let inline_lit = match self.mir.patterns.get(pat as usize) {
                    Some(CompiledPattern::Literal(lit)) if (1..=8).contains(&lit.len()) => {
                        let mut buf = [0u8; 8];
                        buf[..lit.len()].copy_from_slice(lit.as_bytes());
                        Some((buf, lit.len()))
                    }
                    _ => None,
                };
                if let Some((buf, len)) = inline_lit {
                    self.lower_trim_lit_inline(dst, src, pat, side, longest, &buf[..len])?;
                } else {
                    let res = self.emit_trim_helper_call(self.val(src), pat, side, longest)?;
                    self.def(dst, res);
                }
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
        self.st(deopt_val, self.ctx_ptr, JitExecCtx::OFFSET_DEOPT_ID);
        let code_val = self.builder.iconst(Type::I32, i64::from(exit_code as i32));
        self.builder.ret(&[code_val]);
        self.builder.switch_to_block(cont_bb);
    }

    fn lower_trim_lit_inline(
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

    fn emit_trim_helper_call(
        &mut self,
        src_val: Value,
        pat: u32,
        side: TrimSide,
        longest: bool,
    ) -> Result<Value, JitCompileError> {
        let pat_val = self.c64(i64::from(pat));
        let is_lit = matches!(
            self.mir.patterns.get(pat as usize),
            Some(CompiledPattern::Literal(_))
        );
        let (idx, sym) = match side {
            TrimSide::Prefix => (H_TRIM_PRE, RT_TRIM_LIT_PREFIX_SYMBOL),
            TrimSide::Suffix => (H_TRIM_SUF, RT_TRIM_LIT_SUFFIX_SYMBOL),
        };
        if is_lit && self.helpers.addr(sym).is_some() {
            return self.call_helper_i64(idx, sym, &[self.ctx_ptr, src_val, pat_val]);
        }
        let side_val = self.c64(i64::from(matches!(side, TrimSide::Suffix)));
        let longest_val = self.c64(i64::from(longest));
        self.call_helper_i64(
            H_TRIM_FAST,
            RT_TRIM_FAST_SYMBOL,
            &[self.ctx_ptr, src_val, pat_val, side_val, longest_val],
        )
    }

    fn ensure_helper(
        &mut self,
        idx: usize,
        sym: &str,
        params: &[Type],
        rets: &[Type],
    ) -> Result<FuncId, JitCompileError> {
        if let Some(id) = self.callees[idx] {
            return Ok(id);
        }
        if self.helpers.addr(sym).is_none() {
            return Err(JitCompileError::UnresolvedSymbol {
                name: sym.to_owned(),
            });
        }
        let id = self
            .module
            .declare_func(sym, Signature::new(params, rets), Linkage::Import);
        self.callees[idx] = Some(id);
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
                self.st(status_val, self.ctx_ptr, JitExecCtx::OFFSET_LAST_STATUS);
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
