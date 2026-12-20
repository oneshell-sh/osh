use std::ffi::c_void;
use std::fmt;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use forge_codegen::{CompiledFunction, Reloc, RelocKind, RelocTarget};
use forge_ir::ModuleDecls;
use rustc_hash::FxHashMap;

use crate::abi::{CompiledJitEntry, JitCompileError, JitExecCtx, JitExitCode, RuntimeHelpers};

/// Maximum per-relocation tail reservation in bytes (alignment + GOT slot or indirect veneer).
pub(crate) const BYTES_PER_RELOC_BUDGET: usize = 32;
pub(crate) const SLAB_TAIL_SLACK: usize = 64;

/// RAII guard that unmaps an in-progress RW mapping if relocation or `mprotect` fails.
pub(crate) struct MmapGuard {
    ptr: *mut c_void,
    len: usize,
    armed: bool,
}

impl MmapGuard {
    pub(crate) fn new(ptr: *mut c_void, len: usize) -> Self {
        Self {
            ptr,
            len,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for MmapGuard {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: `self.ptr` and `self.len` came from a successful `libc::mmap`
            // and ownership has not been transferred to a `JitSlab`.
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }
}

/// Compile-time metadata attached to a [`JitSlab`] so safe bridges validate runtime bounds
/// before transferring control to native machine code.
#[derive(Clone, Default, Debug)]
pub(crate) struct JitSlabMeta {
    pub(crate) required_local_slots: usize,
    pub(crate) required_literals: usize,
    pub(crate) required_patterns: usize,
    pub(crate) bytes_local_slots: Box<[u16]>,
    pub(crate) produces_owned_bytes: bool,
}

/// W^X executable memory slab holding one compiled native function plus its GOT/veneer slots.
///
/// Pages are allocated `PROT_READ | PROT_WRITE`, patched while non-executable, transitioned
/// to `PROT_READ | PROT_EXEC` via `mprotect`, and unmapped on `Drop`.
pub struct JitSlab {
    ptr: *mut u8,
    len: usize,
    code_bytes: usize,
    meta: JitSlabMeta,
    tracked_mapped: Option<Arc<AtomicUsize>>,
}

// SAFETY: After `JitSlab::load` succeeds, the mapped region is `PROT_READ | PROT_EXEC`
// immutable machine code and read-only GOT/veneer data; it is never mutated again and is
// unmapped once in `Drop` when exclusive ownership ends.
unsafe impl Send for JitSlab {}

// SAFETY: Concurrent invocations only execute immutable `PROT_READ | PROT_EXEC` code and
// operate exclusively on their caller-provided `&mut JitExecCtx`.
unsafe impl Sync for JitSlab {}

impl fmt::Debug for JitSlab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JitSlab")
            .field("ptr", &self.ptr)
            .field("mapped_bytes", &self.len)
            .field("code_bytes", &self.code_bytes)
            .field("required_local_slots", &self.meta.required_local_slots)
            .finish()
    }
}

impl Drop for JitSlab {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` were allocated by `libc::mmap` in `JitSlab::load`
        // and are unmapped exactly once when `self` is dropped.
        unsafe {
            libc::munmap(self.ptr.cast::<c_void>(), self.len);
        }
        if let Some(mapped) = &self.tracked_mapped {
            mapped.fetch_sub(self.len, Ordering::Release);
        }
    }
}

impl CompiledJitEntry for JitSlab {
    unsafe fn invoke(&self, ctx: &mut JitExecCtx) -> JitExitCode {
        // SAFETY: `self.ptr` points to the start of a `PROT_READ | PROT_EXEC` machine-code
        // buffer compiled with C ABI signature `extern "C" fn(*mut JitExecCtx) -> i32`,
        // all relocations were resolved prior to `mprotect`, `self` remains alive for
        // the entire call, and the caller upholds `CompiledJitEntry::invoke`'s pointer contract.
        let entry: extern "C" fn(*mut JitExecCtx) -> i32 = unsafe { std::mem::transmute(self.ptr) };
        let raw = entry(ptr::from_mut(ctx));
        JitExitCode::from_raw(raw)
    }

    fn code_bytes(&self) -> usize {
        self.code_bytes
    }

    fn required_local_slots(&self) -> usize {
        self.meta.required_local_slots
    }

    fn required_literals(&self) -> usize {
        self.meta.required_literals
    }

    fn required_patterns(&self) -> usize {
        self.meta.required_patterns
    }

    fn bytes_local_slots(&self) -> &[u16] {
        &self.meta.bytes_local_slots
    }

    fn produces_owned_bytes(&self) -> bool {
        self.meta.produces_owned_bytes
    }
}

pub(crate) fn slab_total_size(
    compiled: &CompiledFunction,
    page_size: usize,
) -> Result<usize, JitCompileError> {
    let aligned_code = align_up(compiled.code.len(), 16)?;
    let extra = compiled
        .relocs
        .len()
        .checked_mul(BYTES_PER_RELOC_BUDGET)
        .and_then(|n| n.checked_add(SLAB_TAIL_SLACK))
        .ok_or(JitCompileError::LayoutOverflow("relocation table size"))?;
    let raw_total = aligned_code
        .checked_add(extra)
        .ok_or(JitCompileError::LayoutOverflow("total slab size"))?;
    align_up(raw_total, page_size)
}

impl JitSlab {
    /// Copies `compiled` machine code into an anonymous page-aligned slab, patches
    /// relocations against `helpers`, and flips memory protection to RX (W^X).
    ///
    /// # Safety
    /// Same entry-signature and helper-ABI contract as [`CompiledJitEntry::invoke`].
    #[allow(dead_code, reason = "kept for standalone slab construction and tests")]
    pub(crate) unsafe fn load(
        compiled: &CompiledFunction,
        decls: &ModuleDecls,
        helpers: &RuntimeHelpers,
        meta: JitSlabMeta,
    ) -> Result<Self, JitCompileError> {
        // SAFETY: Forwarded directly to `load_tracked` with identical contract.
        unsafe { Self::load_tracked(compiled, decls, helpers, meta, None) }
    }

    /// Like [`Self::load`], optionally subtracting `total` from `tracked_mapped` on `Drop`.
    ///
    /// # Safety
    /// Same safety contract as [`Self::load`]; caller pre-reserves [`slab_total_size`] bytes.
    pub(crate) unsafe fn load_tracked(
        compiled: &CompiledFunction,
        decls: &ModuleDecls,
        helpers: &RuntimeHelpers,
        meta: JitSlabMeta,
        tracked_mapped: Option<Arc<AtomicUsize>>,
    ) -> Result<Self, JitCompileError> {
        let code_len = compiled.code.len();
        if code_len == 0 {
            return Err(JitCompileError::Codegen(
                "compiled function produced 0 bytes of machine code".into(),
            ));
        }

        let page_size = host_page_size();
        let aligned_code = align_up(code_len, 16)?;
        let total = slab_total_size(compiled, page_size)?;

        // SAFETY: Anonymous private RW mapping with page-aligned non-zero `total` length.
        let mem = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if mem == libc::MAP_FAILED {
            return Err(JitCompileError::MmapFailed {
                errno: last_os_errno(),
            });
        }
        let mut guard = MmapGuard::new(mem, total);
        let base = mem.cast::<u8>();

        // SAFETY: `base` points to `total >= code_len` writable bytes disjoint from `compiled.code`.
        unsafe {
            ptr::copy_nonoverlapping(compiled.code.as_ptr(), base, code_len);
        }

        let mut patcher = SlabPatcher::new(base, 0, code_len, total, aligned_code, None);
        for rel in &compiled.relocs {
            patcher.apply_reloc(rel, decls, helpers)?;
        }

        // SAFETY: Transitioning the entire page-aligned slab from RW to RX enforces W^X.
        let rc = unsafe { libc::mprotect(mem, total, libc::PROT_READ | libc::PROT_EXEC) };
        if rc != 0 {
            return Err(JitCompileError::MprotectFailed {
                errno: last_os_errno(),
            });
        }

        flush_icache(base, total);
        guard.disarm();

        Ok(Self {
            ptr: base,
            len: total,
            code_bytes: code_len,
            meta,
            tracked_mapped,
        })
    }
}

pub(crate) type SharedRelocTables<'a> = (&'a FxHashMap<usize, usize>, &'a FxHashMap<usize, usize>);

pub(crate) struct SlabPatcher<'a> {
    base: *mut u8,
    code_start: usize,
    code_len: usize,
    total: usize,
    cursor: usize,
    got_map: FxHashMap<usize, usize>,
    stub_map: FxHashMap<usize, usize>,
    shared_got: Option<&'a FxHashMap<usize, usize>>,
    shared_stub: Option<&'a FxHashMap<usize, usize>>,
}

impl<'a> SlabPatcher<'a> {
    pub(crate) fn new(
        base: *mut u8,
        code_start: usize,
        code_len: usize,
        total: usize,
        cursor: usize,
        shared: Option<SharedRelocTables<'a>>,
    ) -> Self {
        let (shared_got, shared_stub) = shared.map_or((None, None), |(g, s)| (Some(g), Some(s)));
        Self {
            base,
            code_start,
            code_len,
            total,
            cursor,
            got_map: FxHashMap::default(),
            stub_map: FxHashMap::default(),
            shared_got,
            shared_stub,
        }
    }

    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(crate) fn apply_reloc(
        &mut self,
        rel: &Reloc,
        decls: &ModuleDecls,
        helpers: &RuntimeHelpers,
    ) -> Result<(), JitCompileError> {
        let target_addr = resolve_reloc_target(rel.target, decls, helpers)?;
        let target_with_addend = apply_addend(target_addr, rel.addend)?;
        let allow_shared = rel.addend == 0;
        let patch_off = rel.offset as usize;
        let abs_off = self.abs_patch_off(patch_off)?;

        match rel.kind {
            RelocKind::X86GotPcRel32 => {
                let patch_addr = self.checked_patch_addr(patch_off, 4, "X86GotPcRel32")?;
                let next_pc = patch_addr
                    .checked_add(4)
                    .ok_or(JitCompileError::LayoutOverflow("relocation next pc"))?;
                let got_off = self.intern_got_slot(target_with_addend, allow_shared)?;
                let got_addr = self
                    .base
                    .addr()
                    .checked_add(got_off)
                    .ok_or(JitCompileError::LayoutOverflow("GOT slot address"))?;
                let disp = pc_rel_disp32(got_addr, next_pc, "X86GotPcRel32")?;
                self.write_i32(abs_off, disp);
            }
            RelocKind::X86CallPc32 => {
                let patch_addr = self.checked_patch_addr(patch_off, 4, "X86CallPc32")?;
                let next_pc = patch_addr
                    .checked_add(4)
                    .ok_or(JitCompileError::LayoutOverflow("relocation next pc"))?;
                let stub_off = self.intern_x86_veneer(target_with_addend, allow_shared)?;
                let stub_addr = self
                    .base
                    .addr()
                    .checked_add(stub_off)
                    .ok_or(JitCompileError::LayoutOverflow("veneer stub address"))?;
                let disp = pc_rel_disp32(stub_addr, next_pc, "X86CallPc32")?;
                self.write_i32(abs_off, disp);
            }
            RelocKind::X86PcRel32 => {
                let patch_addr = self.checked_patch_addr(patch_off, 4, "X86PcRel32")?;
                let next_pc = patch_addr
                    .checked_add(4)
                    .ok_or(JitCompileError::LayoutOverflow("relocation next pc"))?;
                let disp = pc_rel_disp32(target_with_addend, next_pc, "X86PcRel32")?;
                self.write_i32(abs_off, disp);
            }
            RelocKind::Abs64 => {
                self.check_patch_bounds(patch_off, 8, "Abs64")?;
                self.write_u64(abs_off, target_with_addend as u64);
            }
            #[cfg(target_arch = "aarch64")]
            RelocKind::Arm64Call26 => {
                self.patch_arm64_call26(patch_off, target_with_addend, allow_shared)?;
            }
            #[cfg(target_arch = "aarch64")]
            RelocKind::Arm64GotPage21 => {
                self.patch_arm64_got_page21(patch_off, target_with_addend, allow_shared)?;
            }
            #[cfg(target_arch = "aarch64")]
            RelocKind::Arm64GotPageOff12 => {
                self.patch_arm64_got_page_off12(patch_off, target_with_addend, allow_shared)?;
            }
            other => {
                return Err(JitCompileError::Relocation {
                    kind: "kind",
                    detail: format!("unsupported relocation kind {other:?}"),
                });
            }
        }
        Ok(())
    }

    fn abs_patch_off(&self, patch_off: usize) -> Result<usize, JitCompileError> {
        self.code_start
            .checked_add(patch_off)
            .ok_or(JitCompileError::LayoutOverflow("relocation patch offset"))
    }

    fn checked_patch_addr(
        &self,
        patch_off: usize,
        width: usize,
        kind: &'static str,
    ) -> Result<usize, JitCompileError> {
        self.check_patch_bounds(patch_off, width, kind)?;
        let abs_off = self.abs_patch_off(patch_off)?;
        self.base
            .addr()
            .checked_add(abs_off)
            .ok_or(JitCompileError::LayoutOverflow("relocation patch address"))
    }

    fn check_patch_bounds(
        &self,
        patch_off: usize,
        width: usize,
        kind: &'static str,
    ) -> Result<(), JitCompileError> {
        let end = patch_off
            .checked_add(width)
            .ok_or(JitCompileError::LayoutOverflow("relocation patch offset"))?;
        if end > self.code_len {
            return Err(JitCompileError::Relocation {
                kind,
                detail: format!(
                    "patch range {patch_off}..{end} exceeds code length {}",
                    self.code_len
                ),
            });
        }
        Ok(())
    }

    fn alloc_tail(&mut self, align: usize, size: usize) -> Result<usize, JitCompileError> {
        let off = align_up(self.cursor, align)?;
        let end = off
            .checked_add(size)
            .ok_or(JitCompileError::LayoutOverflow("slab tail allocation"))?;
        if end > self.total {
            return Err(JitCompileError::LayoutOverflow(
                "relocation GOT/veneer exhausted slab capacity",
            ));
        }
        self.cursor = end;
        Ok(off)
    }

    fn lookup_cached(
        target: usize,
        allow_shared: bool,
        shared: Option<&FxHashMap<usize, usize>>,
        local: &FxHashMap<usize, usize>,
    ) -> Option<usize> {
        if allow_shared && let Some(&off) = shared.and_then(|m| m.get(&target)) {
            return Some(off);
        }
        local.get(&target).copied()
    }

    fn intern_got_slot(
        &mut self,
        target: usize,
        allow_shared: bool,
    ) -> Result<usize, JitCompileError> {
        if let Some(off) = Self::lookup_cached(target, allow_shared, self.shared_got, &self.got_map)
        {
            return Ok(off);
        }
        let off = self.alloc_tail(8, 8)?;
        self.write_u64(off, target as u64);
        self.got_map.insert(target, off);
        Ok(off)
    }

    fn intern_x86_veneer(
        &mut self,
        target: usize,
        allow_shared: bool,
    ) -> Result<usize, JitCompileError> {
        if let Some(off) =
            Self::lookup_cached(target, allow_shared, self.shared_stub, &self.stub_map)
        {
            return Ok(off);
        }
        // 14-byte indirect jump veneer: `jmp qword ptr [rip + 0]; .quad target`
        let off = self.alloc_tail(8, 14)?;
        // SAFETY: `alloc_tail` verified `off + 14 <= self.total` inside the writable RW region.
        unsafe { write_x86_veneer(self.base, off, target) };
        self.stub_map.insert(target, off);
        Ok(off)
    }

    #[cfg(target_arch = "aarch64")]
    fn intern_arm64_veneer(
        &mut self,
        target: usize,
        allow_shared: bool,
    ) -> Result<usize, JitCompileError> {
        if let Some(off) =
            Self::lookup_cached(target, allow_shared, self.shared_stub, &self.stub_map)
        {
            return Ok(off);
        }
        // 16-byte AArch64 veneer: `ldr x16, #8; br x16; .quad target`
        let off = self.alloc_tail(8, 16)?;
        // SAFETY: `alloc_tail` verified `off + 16 <= self.total` inside the writable RW region.
        unsafe { write_arm64_veneer(self.base, off, target) };
        self.stub_map.insert(target, off);
        Ok(off)
    }

    #[cfg(target_arch = "aarch64")]
    fn patch_arm64_call26(
        &mut self,
        patch_off: usize,
        target: usize,
        allow_shared: bool,
    ) -> Result<(), JitCompileError> {
        let patch_addr = self.checked_patch_addr(patch_off, 4, "Arm64Call26")?;
        let abs_off = self.abs_patch_off(patch_off)?;
        let stub_off = self.intern_arm64_veneer(target, allow_shared)?;
        let stub_addr = self
            .base
            .addr()
            .checked_add(stub_off)
            .ok_or(JitCompileError::LayoutOverflow("veneer stub address"))?;
        let delta = (stub_addr as isize - patch_addr as isize) >> 2;
        if !(-(1 << 25)..(1 << 25)).contains(&delta) {
            return Err(JitCompileError::Relocation {
                kind: "Arm64Call26",
                detail: format!("branch delta {delta} out of imm26 range"),
            });
        }
        let insn = self.read_u32(abs_off);
        let patched = (insn & 0xFC00_0000) | ((delta as u32) & 0x03FF_FFFF);
        self.write_u32(abs_off, patched);
        Ok(())
    }

    #[cfg(target_arch = "aarch64")]
    fn patch_arm64_got_page21(
        &mut self,
        patch_off: usize,
        target: usize,
        allow_shared: bool,
    ) -> Result<(), JitCompileError> {
        let patch_addr = self.checked_patch_addr(patch_off, 4, "Arm64GotPage21")?;
        let abs_off = self.abs_patch_off(patch_off)?;
        let got_off = self.intern_got_slot(target, allow_shared)?;
        let got_addr = self
            .base
            .addr()
            .checked_add(got_off)
            .ok_or(JitCompileError::LayoutOverflow("GOT slot address"))?;
        let page_delta = ((got_addr & !0xFFF) as isize - (patch_addr & !0xFFF) as isize) >> 12;
        if !(-(1 << 20)..(1 << 20)).contains(&page_delta) {
            return Err(JitCompileError::Relocation {
                kind: "Arm64GotPage21",
                detail: format!("page delta {page_delta} out of imm21 range"),
            });
        }
        let imm = page_delta as u32;
        let immlo = (imm & 0x3) << 29;
        let immhi = ((imm >> 2) & 0x7FFFF) << 5;
        let insn = self.read_u32(abs_off);
        let patched = (insn & !((0x3 << 29) | (0x7FFFF << 5))) | immlo | immhi;
        self.write_u32(abs_off, patched);
        Ok(())
    }

    #[cfg(target_arch = "aarch64")]
    fn patch_arm64_got_page_off12(
        &mut self,
        patch_off: usize,
        target: usize,
        allow_shared: bool,
    ) -> Result<(), JitCompileError> {
        self.check_patch_bounds(patch_off, 4, "Arm64GotPageOff12")?;
        let abs_off = self.abs_patch_off(patch_off)?;
        let got_off = self.intern_got_slot(target, allow_shared)?;
        let got_addr = self
            .base
            .addr()
            .checked_add(got_off)
            .ok_or(JitCompileError::LayoutOverflow("GOT slot address"))?;
        let scaled = ((got_addr & 0xFFF) >> 3) as u32;
        let insn = self.read_u32(abs_off);
        let patched = (insn & !(0xFFF << 10)) | ((scaled & 0xFFF) << 10);
        self.write_u32(abs_off, patched);
        Ok(())
    }

    #[cfg(target_arch = "aarch64")]
    fn read_u32(&self, off: usize) -> u32 {
        // SAFETY: Callers bounds-check `off + 4 <= self.code_len <= self.total`.
        unsafe { self.base.add(off).cast::<u32>().read_unaligned() }
    }

    #[cfg(target_arch = "aarch64")]
    fn write_u32(&mut self, off: usize, val: u32) {
        // SAFETY: Callers bounds-check `off + 4 <= self.total` inside the writable RW slab.
        unsafe {
            self.base.add(off).cast::<u32>().write_unaligned(val);
        }
    }

    fn write_i32(&mut self, off: usize, val: i32) {
        // SAFETY: Callers bounds-check `off + 4 <= self.total` inside the writable RW slab.
        unsafe {
            self.base.add(off).cast::<i32>().write_unaligned(val);
        }
    }

    fn write_u64(&mut self, off: usize, val: u64) {
        // SAFETY: Callers bounds-check `off + 8 <= self.total` inside the writable RW slab.
        unsafe {
            self.base.add(off).cast::<u64>().write_unaligned(val);
        }
    }
}

/// Writes a 14-byte x86-64 indirect jump veneer (`jmp qword ptr [rip + 0]; .quad target`).
///
/// # Safety
///
/// `base + off` must be valid for 14 writable bytes.
pub(crate) unsafe fn write_x86_veneer(base: *mut u8, off: usize, target: usize) {
    // SAFETY: Caller guarantees `base + off..base + off + 14` is writable.
    unsafe {
        let p = base.add(off);
        *p = 0xFF;
        *p.add(1) = 0x25;
        p.add(2).cast::<u32>().write_unaligned(0);
        p.add(6).cast::<u64>().write_unaligned(target as u64);
    }
}

/// Writes a 16-byte AArch64 indirect jump veneer (`ldr x16, #8; br x16; .quad target`).
///
/// # Safety
///
/// `base + off` must be valid for 16 writable bytes.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn write_arm64_veneer(base: *mut u8, off: usize, target: usize) {
    // SAFETY: Caller guarantees `base + off..base + off + 16` is writable.
    unsafe {
        let p = base.add(off);
        p.cast::<u32>().write_unaligned(0x5800_0050);
        p.add(4).cast::<u32>().write_unaligned(0xD61F_0200);
        p.add(8).cast::<u64>().write_unaligned(target as u64);
    }
}

pub(crate) fn resolve_reloc_target(
    target: RelocTarget,
    decls: &ModuleDecls,
    helpers: &RuntimeHelpers,
) -> Result<usize, JitCompileError> {
    let RelocTarget::Func(fid) = target else {
        return Err(JitCompileError::Relocation {
            kind: "target",
            detail: format!("unsupported relocation target {target:?}"),
        });
    };
    let decl = decls
        .funcs
        .get(fid.index())
        .ok_or_else(|| JitCompileError::Relocation {
            kind: "Func",
            detail: format!("function id {} out of range", fid.index()),
        })?;
    helpers
        .addr(&decl.name)
        .ok_or_else(|| JitCompileError::UnresolvedSymbol {
            name: decl.name.clone(),
        })
}

pub(crate) fn align_up(val: usize, align: usize) -> Result<usize, JitCompileError> {
    debug_assert!(align.is_power_of_two());
    let mask = align - 1;
    val.checked_add(mask)
        .map(|v| v & !mask)
        .ok_or(JitCompileError::LayoutOverflow("alignment overflow"))
}

pub(crate) fn apply_addend(addr: usize, addend: i64) -> Result<usize, JitCompileError> {
    let signed = i128::try_from(addr)
        .ok()
        .and_then(|base| base.checked_add(i128::from(addend)))
        .ok_or(JitCompileError::LayoutOverflow("relocation addend"))?;
    usize::try_from(signed).map_err(|_| JitCompileError::LayoutOverflow("relocation target addr"))
}

pub(crate) fn pc_rel_disp32(
    target: usize,
    next_pc: usize,
    kind: &'static str,
) -> Result<i32, JitCompileError> {
    let diff = (target as i128) - (next_pc as i128);
    i32::try_from(diff).map_err(|_| JitCompileError::Relocation {
        kind,
        detail: format!("PC-relative displacement {diff} overflows i32"),
    })
}

pub(crate) fn host_page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and read-only.
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if raw > 0 {
        let size = raw as usize;
        if size.is_power_of_two() {
            return size;
        }
    }
    4096
}

pub(crate) fn last_os_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(target_os = "macos")]
pub(crate) fn flush_icache(base: *mut u8, len: usize) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }
    // SAFETY: `base..base + len` is a valid mapped region owned by this slab/chunk.
    unsafe {
        sys_icache_invalidate(base.cast::<c_void>(), len);
    }
}

#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
pub(crate) fn flush_icache(base: *mut u8, len: usize) {
    unsafe extern "C" {
        fn __clear_cache(beg: *mut c_void, end: *mut c_void);
    }
    // SAFETY: `base..base + len` is a valid mapped region owned by this slab/chunk.
    unsafe {
        __clear_cache(base.cast::<c_void>(), base.add(len).cast::<c_void>());
    }
}

#[cfg(not(any(target_arch = "aarch64", target_os = "macos")))]
pub(crate) fn flush_icache(_base: *mut u8, _len: usize) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slab_math_and_patch_bounds_reject_overflow_under_miri() {
        assert_eq!(align_up(0, 16), Ok(0));
        assert_eq!(align_up(1, 16), Ok(16));
        assert!(align_up(usize::MAX, 16).is_err());

        assert_eq!(apply_addend(100, -40), Ok(60));
        assert!(apply_addend(10, -20).is_err());
        assert!(apply_addend(usize::MAX, 1).is_err());

        assert_eq!(pc_rel_disp32(0x1008, 0x1004, "test"), Ok(4));
        assert_eq!(pc_rel_disp32(0x1000, 0x1004, "test"), Ok(-4));
        assert!(pc_rel_disp32(usize::MAX, 0, "test").is_err());

        let mut buf = [0u8; 64];
        let patcher = SlabPatcher::new(buf.as_mut_ptr(), 0, 16, 64, 16, None);
        assert!(patcher.checked_patch_addr(12, 4, "X86PcRel32").is_ok());
        assert!(patcher.checked_patch_addr(13, 4, "X86PcRel32").is_err());
        assert!(
            patcher
                .checked_patch_addr(usize::MAX, 4, "X86PcRel32")
                .is_err()
        );
    }
}
