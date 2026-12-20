use std::fmt;
use std::sync::{Arc, Mutex};

use forge_codegen::{CodegenContext, TargetIsa, Triple};
#[cfg(feature = "opt-o2")]
use forge_opt::OptLevel;
use osh_mir::{MirFuncId, MirFunction, MirTy, verify_mir};

use crate::abi::{CompiledJitEntry, JitBackend, JitCompileError, JitOptTier, RuntimeHelpers};
use crate::arena::{ArenaObserver, CodeArena, MAX_JIT_CODE_BYTES};
use crate::lower::lower_mir_to_forge;
use crate::osr_rt::default_runtime_helpers;
use crate::slab::JitSlabMeta;

/// Tier-2 native JIT backend built on `0xtlt/forge` (`forge-ir`, `forge-opt`,
/// `forge-codegen`, and the host ISA backend).
pub struct ForgeJitBackend {
    helpers: RuntimeHelpers,
    isa: Box<dyn TargetIsa>,
    ctx: Mutex<CodegenContext>,
    arena: CodeArena,
}

impl fmt::Debug for ForgeJitBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForgeJitBackend")
            .field("isa", &self.isa.name())
            .field("triple", self.isa.triple())
            .field("helpers", &self.helpers)
            .field("arena", &self.arena)
            .finish()
    }
}

impl ForgeJitBackend {
    /// Creates a new backend targeting the host ISA with an empty [`RuntimeHelpers`] table.
    ///
    /// # Errors
    ///
    /// Returns [`JitCompileError::UnsupportedTarget`] on architectures other than
    /// `x86_64` and `aarch64`.
    pub fn new() -> Result<Self, JitCompileError> {
        Self::with_helpers(RuntimeHelpers::new())
    }

    /// Creates a new backend pre-registered with the built-in OSR runtime helpers
    /// (such as [`crate::RT_TRIM_FAST_SYMBOL`]).
    ///
    /// # Errors
    ///
    /// Returns [`JitCompileError::UnsupportedTarget`] on architectures other than
    /// `x86_64` and `aarch64`.
    pub fn new_with_runtime() -> Result<Self, JitCompileError> {
        Self::with_helpers(default_runtime_helpers())
    }

    /// Creates a new backend targeting the host ISA with the given runtime helper symbols.
    ///
    /// # Errors
    ///
    /// Returns [`JitCompileError::UnsupportedTarget`] on architectures other than
    /// `x86_64` and `aarch64`.
    pub fn with_helpers(helpers: RuntimeHelpers) -> Result<Self, JitCompileError> {
        let isa = host_isa()?;
        Ok(Self {
            helpers,
            isa,
            ctx: Mutex::new(CodegenContext::new()),
            arena: CodeArena::new(),
        })
    }

    /// Returns the registered runtime helper symbol table.
    #[must_use]
    pub fn helpers(&self) -> &RuntimeHelpers {
        &self.helpers
    }

    /// Returns a mutable reference to the registered runtime helper symbol table.
    pub fn helpers_mut(&mut self) -> &mut RuntimeHelpers {
        self.arena.release_active_chunk();
        &mut self.helpers
    }

    /// Returns the host target triple configured for code generation.
    #[must_use]
    pub fn target_triple(&self) -> &Triple {
        self.isa.triple()
    }

    /// Attaches an optional observer receiving `CodeArena` lifecycle trace events.
    pub fn set_arena_observer(&mut self, observer: Option<ArenaObserver>) {
        self.arena.set_observer(observer);
    }
}

impl JitBackend for ForgeJitBackend {
    fn compile_function(
        &mut self,
        _id: MirFuncId,
        mir: &MirFunction,
        opt_tier: JitOptTier,
    ) -> Result<Arc<dyn CompiledJitEntry>, JitCompileError> {
        verify_mir(mir)?;

        #[cfg(feature = "opt-o2")]
        let (mut module, func_id) = lower_mir_to_forge(mir, &self.helpers)?;
        #[cfg(not(feature = "opt-o2"))]
        let (module, func_id) = lower_mir_to_forge(mir, &self.helpers)?;

        let fast_cg = matches!(opt_tier, JitOptTier::FastOsr);

        #[cfg(feature = "opt-o2")]
        if matches!(opt_tier, JitOptTier::Optimizing) {
            forge_opt::optimize_module(&mut module, OptLevel::O2);
        }

        let func = module
            .bodies
            .get(func_id.index())
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                JitCompileError::Codegen(format!(
                    "compiled function body missing after optimization (func_id={})",
                    func_id.index()
                ))
            })?;

        let cg_ctx = self.ctx.get_mut().expect("codegen context lock poisoned");
        cg_ctx.fast = fast_cg;

        let compiled = self
            .isa
            .compile_function(&module.decls, func, cg_ctx)
            .map_err(|err| JitCompileError::Codegen(err.to_string()))?;

        let bytes_local_slots: Box<[u16]> = mir
            .local_slots
            .iter()
            .enumerate()
            .filter(|(_, meta)| matches!(meta.speculated_ty, MirTy::Bytes))
            .map(|(idx, _)| {
                u16::try_from(idx)
                    .map_err(|_| JitCompileError::LayoutOverflow("local slot index exceeds u16"))
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_boxed_slice();
        let meta = JitSlabMeta {
            required_local_slots: mir.local_slots.len(),
            required_literals: mir.literals.len(),
            required_patterns: mir.patterns.len(),
            bytes_local_slots,
            produces_owned_bytes: mir.blocks.iter().flat_map(|b| &b.insts).any(|(inst, _)| {
                matches!(
                    inst,
                    osh_mir::MirInst::IntToBytes { .. } | osh_mir::MirInst::BytesConcat { .. }
                )
            }),
        };

        if compiled.code.len() > MAX_JIT_CODE_BYTES {
            return Err(JitCompileError::CodeTooLarge {
                bytes: compiled.code.len(),
                limit: MAX_JIT_CODE_BYTES,
            });
        }

        // SAFETY: `compiled` was emitted by Forge for the host ISA from `mir` after
        // `verify_mir` and lowering in `lower_mir_to_forge`, `meta` records exact MIR bounds,
        // and `self.helpers` only contains pointers registered via `unsafe` or audited built-ins.
        unsafe {
            self.arena
                .load(&compiled, &module.decls, &self.helpers, meta)
        }
    }

    fn mapped_bytes(&self) -> usize {
        self.arena.mapped_bytes()
    }

    fn code_budget_bytes(&self) -> usize {
        self.arena.budget_bytes()
    }

    fn set_code_budget_bytes(&mut self, bytes: usize) {
        self.arena.set_budget_bytes(bytes);
    }

    fn release_active_chunk(&mut self) {
        self.arena.release_active_chunk();
    }
}

#[cfg(target_arch = "x86_64")]
fn host_isa() -> Result<Box<dyn TargetIsa>, JitCompileError> {
    Ok(forge_x86_64::isa(Triple::host()))
}

#[cfg(target_arch = "aarch64")]
fn host_isa() -> Result<Box<dyn TargetIsa>, JitCompileError> {
    Ok(forge_aarch64::isa(Triple::host()))
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn host_isa() -> Result<Box<dyn TargetIsa>, JitCompileError> {
    Err(JitCompileError::UnsupportedTarget(
        "osh-jit-forge supports only x86_64 and aarch64 hosts",
    ))
}
