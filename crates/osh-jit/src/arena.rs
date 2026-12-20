mod mem;
mod trace;

#[cfg(target_os = "macos")]
use mem::JitWriteGuard;
#[cfg(test)]
use mem::fill_trap_bytes;
#[cfg(not(target_os = "macos"))]
use mem::set_region_prot;
use mem::{BudgetGuard, alloc_chunk_mmap, fill_trap_padding, veneer_size, write_veneer};
pub use trace::{ArenaObserver, ArenaTraceEvent};
use trace::{FrameTraceGuard, emit};

use std::ffi::c_void;
use std::fmt;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use forge_codegen::{CompiledFunction, RelocKind};
use forge_ir::ModuleDecls;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::abi::*;
use crate::slab::{
    JitSlab, JitSlabMeta, MmapGuard, SlabPatcher, align_up, apply_addend, flush_icache,
    host_page_size, last_os_errno, resolve_reloc_target, slab_total_size,
};

/// Default per-backend executable memory budget (8 MiB).
pub const DEFAULT_JIT_CODE_BUDGET_BYTES: usize = 8 * 1024 * 1024;
/// Maximum emitted machine-code size accepted for a single JIT function (64 KiB).
pub const MAX_JIT_CODE_BYTES: usize = 64 * 1024;

const KNOWN_HELPER_SYMBOLS: &[&str] = &[
    RT_ARRAY_COMMIT_SYMBOL,
    RT_ARRAY_GET_INT_SYMBOL,
    RT_ARRAY_GET_SYMBOL,
    RT_ARRAY_SET_SYMBOL,
    RT_ASSOC_EXISTS_SYMBOL,
    RT_ASSOC_GET_SYMBOL,
    RT_ASSOC_SET_SYMBOL,
    RT_BYTES_CONCAT_SYMBOL,
    RT_BYTES_COPY_SYMBOL,
    RT_BYTES_EQ_SYMBOL,
    RT_INT_TO_BYTES_SYMBOL,
    RT_PATTERN_MATCH_SYMBOL,
    RT_TRIM_FAST_SYMBOL,
    RT_TRIM_LIT_PREFIX_SYMBOL,
    RT_TRIM_LIT_SUFFIX_SYMBOL,
];
const INLINE_TAIL_SLOT_BYTES: usize = 16;

/// Shared executable chunk with a permanently sealed page-0 GOT/veneer table and bump region.
struct CodeChunk {
    chunk_id: u32,
    base: *mut u8,
    len: usize,
    page_size: usize,
    mapped_bytes: Arc<AtomicUsize>,
    observer: Option<ArenaObserver>,
    shared_got: FxHashMap<usize, usize>,
    shared_stub: FxHashMap<usize, usize>,
}

// SAFETY: `CodeChunk` owns its mapping until all `Arc` references drop. Only `ActiveChunk`
// (uniquely owned by `CodeArena`, requiring `&mut self`) writes into unused bump offsets past
// published handles, and page 0 is permanently RX.
unsafe impl Send for CodeChunk {}

// SAFETY: Published slices occupy permanently RX pages (`0..page_size` for page 0, and disjoint
// `patch_start..patch_end` pages for each appended function). `CodeArena` (`&mut self`) only
// transitions fresh untouched pages (`>= code_cursor`) from `PROT_NONE -> RW -> RX` on Linux,
// never remapping any page containing published RX code back to writable. On macOS `MAP_JIT`,
// `pthread_jit_write_protect_np` is per-thread and writes still target only untouched pages.
unsafe impl Sync for CodeChunk {}

impl fmt::Debug for CodeChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeChunk")
            .field("base", &self.base)
            .field("len", &self.len)
            .field("page_size", &self.page_size)
            .field("shared_helpers", &self.shared_got.len())
            .finish()
    }
}

impl Drop for CodeChunk {
    fn drop(&mut self) {
        emit(
            &self.observer,
            ArenaTraceEvent::UnmapChunk {
                chunk_id: self.chunk_id,
                len: self.len,
            },
        );
        // SAFETY: `self.base` and `self.len` came from `libc::mmap` in `CodeChunk::new`
        // and are unmapped once when the last `Arc<CodeChunk>` drops.
        unsafe { libc::munmap(self.base.cast::<c_void>(), self.len) };
        self.mapped_bytes.fetch_sub(self.len, Ordering::Release);
    }
}

impl CodeChunk {
    fn new(
        chunk_id: u32,
        chunk_size: usize,
        page_size: usize,
        helpers: &RuntimeHelpers,
        mapped_bytes: Arc<AtomicUsize>,
        budget_bytes: usize,
        observer: Option<ArenaObserver>,
    ) -> Result<Self, JitCompileError> {
        let budget_guard = BudgetGuard::reserve(&mapped_bytes, chunk_size, budget_bytes)?;
        let mem = alloc_chunk_mmap(chunk_size)?;
        let mut mmap_guard = MmapGuard::new(mem, chunk_size);
        let base = mem.cast::<u8>();
        emit(
            &observer,
            ArenaTraceEvent::AllocChunk {
                chunk_id,
                len: chunk_size,
            },
        );

        let (shared_got, shared_stub) = {
            #[cfg(target_os = "macos")]
            let _jit_write_guard = JitWriteGuard::enter();

            let (shared_got, shared_stub, p0_end) = populate_page0(base, page_size, helpers)?;
            // SAFETY: `base` is writable for `page_size` bytes and `p0_end <= page_size`.
            unsafe { fill_trap_padding(base, align_up(p0_end, 4)?, page_size) };
            (shared_got, shared_stub)
        };
        #[cfg(not(target_os = "macos"))]
        {
            if set_region_prot(base, page_size, libc::PROT_READ | libc::PROT_EXEC) != 0 {
                return Err(JitCompileError::MprotectFailed {
                    errno: last_os_errno(),
                });
            }
            if chunk_size > page_size {
                // SAFETY: `page_size..chunk_size` is page-aligned inside the new mapping.
                let tail_ptr = unsafe { base.add(page_size) };
                if set_region_prot(tail_ptr, chunk_size - page_size, libc::PROT_NONE) != 0 {
                    return Err(JitCompileError::MprotectFailed {
                        errno: last_os_errno(),
                    });
                }
            }
        }

        flush_icache(base, page_size);
        emit(&observer, ArenaTraceEvent::SealStubPage { chunk_id });
        mmap_guard.disarm();
        budget_guard.disarm();
        Ok(Self {
            chunk_id,
            base,
            len: chunk_size,
            page_size,
            mapped_bytes,
            observer,
            shared_got,
            shared_stub,
        })
    }

    fn append(
        &self,
        cursor: usize,
        compiled: &CompiledFunction,
        decls: &ModuleDecls,
        helpers: &RuntimeHelpers,
        inline_tail_bytes: usize,
    ) -> Result<(usize, usize), JitCompileError> {
        let code_len = compiled.code.len();
        // Always start on a fresh untouched page boundary so previously sealed RX pages are
        // never remapped writable during `append`.
        let entry_off = align_up(cursor, self.page_size)?;
        let aligned_code_end = entry_off
            .checked_add(align_up(code_len, 16)?)
            .ok_or(JitCompileError::LayoutOverflow("arena code end"))?;
        let alloc_end = aligned_code_end
            .checked_add(inline_tail_bytes)
            .ok_or(JitCompileError::LayoutOverflow("arena tail end"))?;
        if alloc_end > self.len {
            return Err(JitCompileError::LayoutOverflow("active chunk full"));
        }

        let patch_start = entry_off;
        let patch_end = align_up(alloc_end, self.page_size)?;
        assert!(
            patch_start >= self.page_size,
            "page 0 shared helper table is permanently sealed"
        );
        assert!(patch_end <= self.len, "patch window must stay within chunk");
        let patch_len = patch_end - patch_start;
        // SAFETY: `patch_start..patch_end` is page-aligned within `self.base..+self.len`
        // and covers only untouched pages past all previously sealed RX handles.
        let patch_ptr = unsafe { self.base.add(patch_start) };

        let write_result: Result<(), JitCompileError> = {
            #[cfg(target_os = "macos")]
            let _jit_write_guard = JitWriteGuard::enter();
            #[cfg(not(target_os = "macos"))]
            if set_region_prot(patch_ptr, patch_len, libc::PROT_READ | libc::PROT_WRITE) != 0 {
                return Err(JitCompileError::MprotectFailed {
                    errno: last_os_errno(),
                });
            }
            emit(
                &self.observer,
                ArenaTraceEvent::BeginPatchTail {
                    chunk_id: self.chunk_id,
                },
            );

            (|| {
                // SAFETY: `entry_off..patch_end` lies inside the writable patch window and
                // is disjoint from `compiled.code`.
                unsafe {
                    ptr::copy_nonoverlapping(
                        compiled.code.as_ptr(),
                        self.base.add(entry_off),
                        code_len,
                    );
                    fill_trap_padding(self.base, entry_off + code_len, aligned_code_end);
                }
                let mut patcher = SlabPatcher::new(
                    self.base,
                    entry_off,
                    code_len,
                    alloc_end,
                    aligned_code_end,
                    Some((&self.shared_got, &self.shared_stub)),
                );
                for rel in &compiled.relocs {
                    patcher.apply_reloc(rel, decls, helpers)?;
                }
                // SAFETY: `patcher.cursor()..patch_end` lies inside the writable patch window.
                unsafe {
                    fill_trap_padding(self.base, patcher.cursor(), patch_end);
                }
                Ok(())
            })()
        };

        #[cfg(not(target_os = "macos"))]
        let final_prot = if write_result.is_ok() {
            libc::PROT_READ | libc::PROT_EXEC
        } else {
            libc::PROT_NONE
        };
        #[cfg(not(target_os = "macos"))]
        let rx_rc = set_region_prot(patch_ptr, patch_len, final_prot);
        #[cfg(target_os = "macos")]
        let rx_rc = 0;
        if rx_rc != 0 {
            return Err(JitCompileError::MprotectFailed {
                errno: last_os_errno(),
            });
        }
        write_result?;
        flush_icache(patch_ptr, patch_len);
        emit(
            &self.observer,
            ArenaTraceEvent::FinishPatchTail {
                chunk_id: self.chunk_id,
            },
        );
        Ok((entry_off, patch_end))
    }
}

struct ActiveChunk {
    chunk: Arc<CodeChunk>,
    code_cursor: usize,
}

enum CodeBacking {
    Chunk {
        chunk: Arc<CodeChunk>,
        entry_offset: usize,
        code_bytes: usize,
        meta: JitSlabMeta,
    },
    Slab(JitSlab),
}

/// Executable handle to a compiled native machine-code region (chunk or standalone slab).
pub struct CompiledCode {
    backing: CodeBacking,
}

impl fmt::Debug for CompiledCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledCode")
            .field("code_bytes", &self.code_bytes())
            .field("required_local_slots", &self.required_local_slots())
            .finish()
    }
}

impl CompiledCode {
    /// Invokes the compiled function with `ctx`.
    ///
    /// # Safety
    ///
    /// Callers must guarantee that for the entire duration of the call:
    /// - `ctx.local_slots_ptr` is non-null, 8-byte aligned, and valid for reads and writes of at
    ///   least [`Self::required_local_slots`] contiguous `u64` entries whenever
    ///   `required_local_slots() > 0`.
    /// - `ctx.pending_signals_ptr` is non-null, 8-byte aligned, and valid for volatile `u64`
    ///   reads whenever the compiled MIR contains safepoints or backedge ticks.
    /// - `ctx.scope_epoch_ptr` is non-null, 8-byte aligned, and valid for `u64` reads whenever
    ///   the compiled MIR contains `GuardEpoch`.
    /// - `ctx.state_ptr` points to a valid, uniquely borrowed runtime bridge matching every
    ///   runtime helper and inline byte-slice load emitted for this entry, with all literal,
    ///   pattern, and [`Self::bytes_local_slots`] slice handles in bounds.
    pub unsafe fn invoke(&self, ctx: &mut JitExecCtx) -> JitExitCode {
        match &self.backing {
            CodeBacking::Chunk {
                chunk,
                entry_offset,
                ..
            } => {
                let _frame = chunk
                    .observer
                    .is_some()
                    .then(|| FrameTraceGuard::enter(&chunk.observer, chunk.chunk_id));
                // SAFETY: `chunk.base + entry_offset` points to RX machine code with signature
                // `extern "C" fn(*mut JitExecCtx) -> i32`, relocations are resolved, and `chunk`
                // stays alive for the call.
                let entry: extern "C" fn(*mut JitExecCtx) -> i32 =
                    unsafe { std::mem::transmute(chunk.base.add(*entry_offset)) };
                JitExitCode::from_raw(entry(ptr::from_mut(ctx)))
            }
            // SAFETY: Forwarded directly to `JitSlab::invoke` with identical caller contract.
            CodeBacking::Slab(slab) => unsafe { slab.invoke(ctx) },
        }
    }

    /// Returns the size of the emitted machine code in bytes (excluding slab padding and stubs).
    #[must_use]
    pub fn code_bytes(&self) -> usize {
        match &self.backing {
            CodeBacking::Chunk { code_bytes, .. } => *code_bytes,
            CodeBacking::Slab(s) => s.code_bytes(),
        }
    }
    /// Returns the minimum number of 64-bit slots required in `ctx.local_slots_ptr`.
    #[must_use]
    pub fn required_local_slots(&self) -> usize {
        match &self.backing {
            CodeBacking::Chunk { meta, .. } => meta.required_local_slots,
            CodeBacking::Slab(s) => s.required_local_slots(),
        }
    }
    /// Returns the minimum number of literal entries required in the OSR slice table.
    #[must_use]
    pub fn required_literals(&self) -> usize {
        match &self.backing {
            CodeBacking::Chunk { meta, .. } => meta.required_literals,
            CodeBacking::Slab(s) => s.required_literals(),
        }
    }
    /// Returns the minimum number of pattern entries required in the OSR pattern table.
    #[must_use]
    pub fn required_patterns(&self) -> usize {
        match &self.backing {
            CodeBacking::Chunk { meta, .. } => meta.required_patterns,
            CodeBacking::Slab(s) => s.required_patterns(),
        }
    }
    /// Returns the local slot indices typed as [`crate::mir::MirTy::Bytes`] in the compiled MIR.
    #[must_use]
    pub fn bytes_local_slots(&self) -> &[u16] {
        match &self.backing {
            CodeBacking::Chunk { meta, .. } => &meta.bytes_local_slots,
            CodeBacking::Slab(s) => s.bytes_local_slots(),
        }
    }
    /// Returns `true` when the compiled code synthesizes fresh owned byte strings
    /// (`IntToBytes` / `BytesConcat`) and therefore needs owned scratch storage even without
    /// associative arrays.
    #[must_use]
    pub fn produces_owned_bytes(&self) -> bool {
        match &self.backing {
            CodeBacking::Chunk { meta, .. } => meta.produces_owned_bytes,
            CodeBacking::Slab(s) => s.produces_owned_bytes(),
        }
    }
}

/// Bounded bump allocator packing compiled functions into shared 64 KiB W^X chunks.
pub(crate) struct CodeArena {
    active: Option<ActiveChunk>,
    mapped_bytes: Arc<AtomicUsize>,
    budget_bytes: usize,
    page_size: usize,
    chunk_size: usize,
    next_chunk_id: u32,
    observer: Option<ArenaObserver>,
}

impl fmt::Debug for CodeArena {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodeArena")
            .field("mapped_bytes", &self.mapped_bytes())
            .field("budget_bytes", &self.budget_bytes)
            .field("chunk_size", &self.chunk_size)
            .field("has_active_chunk", &self.active.is_some())
            .finish()
    }
}

impl CodeArena {
    pub(crate) fn new() -> Self {
        let page_size = host_page_size();
        let chunk_size = arena_chunk_size(page_size);
        let raw_budget = std::env::var("OSH_JIT_MAX_CODE_BYTES").ok();
        let budget_bytes = resolve_budget_bytes(raw_budget.as_deref(), chunk_size);
        Self {
            active: None,
            mapped_bytes: Arc::new(AtomicUsize::new(0)),
            budget_bytes,
            page_size,
            chunk_size,
            next_chunk_id: 1,
            observer: None,
        }
    }

    pub(crate) fn set_observer(&mut self, observer: Option<ArenaObserver>) {
        self.observer = observer;
    }

    pub(crate) fn mapped_bytes(&self) -> usize {
        self.mapped_bytes.load(Ordering::Acquire)
    }
    pub(crate) fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }
    pub(crate) fn set_budget_bytes(&mut self, bytes: usize) {
        self.budget_bytes = bytes.max(self.chunk_size);
    }
    pub(crate) fn release_active_chunk(&mut self) {
        if let Some(ac) = self.active.take() {
            emit(
                &ac.chunk.observer,
                ArenaTraceEvent::BeginFlush {
                    chunk_id: ac.chunk.chunk_id,
                },
            );
        }
    }

    /// Loads `compiled` into the active chunk (or an oversized standalone [`JitSlab`]).
    ///
    /// # Safety
    /// Same entry-signature, metadata-bounds, and helper-ABI contract as [`JitSlab::load`].
    pub(crate) unsafe fn load(
        &mut self,
        compiled: &CompiledFunction,
        decls: &ModuleDecls,
        helpers: &RuntimeHelpers,
        meta: JitSlabMeta,
    ) -> Result<Arc<CompiledCode>, JitCompileError> {
        let code_len = compiled.code.len();
        if code_len == 0 {
            return Err(JitCompileError::Codegen(
                "compiled function produced 0 bytes of machine code".into(),
            ));
        }
        if code_len > MAX_JIT_CODE_BYTES {
            return Err(JitCompileError::CodeTooLarge {
                bytes: code_len,
                limit: MAX_JIT_CODE_BYTES,
            });
        }
        let aligned_code = align_up(code_len, 16)?;
        let usable = self.chunk_size - self.page_size;

        if let Some(active) = &mut self.active {
            let tail = plan_inline_tail(
                compiled,
                decls,
                helpers,
                &active.chunk.shared_got,
                &active.chunk.shared_stub,
            )?;
            let need = aligned_code
                .checked_add(tail)
                .ok_or(JitCompileError::LayoutOverflow("arena function size"))?;
            let entry_off = align_up(active.code_cursor, self.page_size)?;
            if entry_off
                .checked_add(need)
                .is_some_and(|end| end <= active.chunk.len)
            {
                match active
                    .chunk
                    .append(active.code_cursor, compiled, decls, helpers, tail)
                {
                    Ok((off, next_cursor)) => {
                        active.code_cursor = next_cursor;
                        return Ok(chunk_handle(Arc::clone(&active.chunk), off, code_len, meta));
                    }
                    Err(err) => {
                        self.release_active_chunk();
                        return Err(err);
                    }
                }
            }
            if need > usable {
                // SAFETY: Caller upholds `CodeArena::load`'s safety contract.
                return unsafe { self.load_oversized(compiled, decls, helpers, meta) };
            }
            self.release_active_chunk();
        }

        let empty = FxHashMap::default();
        let worst_tail = plan_inline_tail(compiled, decls, helpers, &empty, &empty)?;
        if aligned_code > usable {
            // SAFETY: Caller upholds `CodeArena::load`'s safety contract.
            return unsafe { self.load_oversized(compiled, decls, helpers, meta) };
        }
        let chunk_id = self.next_chunk_id;
        self.next_chunk_id = self.next_chunk_id.wrapping_add(1).max(1);
        let chunk = Arc::new(CodeChunk::new(
            chunk_id,
            self.chunk_size,
            self.page_size,
            helpers,
            Arc::clone(&self.mapped_bytes),
            self.budget_bytes,
            self.observer.clone(),
        )?);
        let tail = if worst_tail == 0 {
            0
        } else {
            plan_inline_tail(
                compiled,
                decls,
                helpers,
                &chunk.shared_got,
                &chunk.shared_stub,
            )?
        };
        let need = aligned_code
            .checked_add(tail)
            .ok_or(JitCompileError::LayoutOverflow("arena function size"))?;
        if need > usable {
            self.active = Some(ActiveChunk {
                chunk,
                code_cursor: self.page_size,
            });
            // SAFETY: Caller upholds `CodeArena::load`'s safety contract.
            return unsafe { self.load_oversized(compiled, decls, helpers, meta) };
        }
        let (off, next_cursor) = chunk.append(chunk.page_size, compiled, decls, helpers, tail)?;
        self.active = Some(ActiveChunk {
            chunk: Arc::clone(&chunk),
            code_cursor: next_cursor,
        });
        Ok(chunk_handle(chunk, off, code_len, meta))
    }

    unsafe fn load_oversized(
        &self,
        compiled: &CompiledFunction,
        decls: &ModuleDecls,
        helpers: &RuntimeHelpers,
        meta: JitSlabMeta,
    ) -> Result<Arc<CompiledCode>, JitCompileError> {
        let total = slab_total_size(compiled, self.page_size)?;
        let budget_guard = BudgetGuard::reserve(&self.mapped_bytes, total, self.budget_bytes)?;
        // SAFETY: `total` is reserved in `self.mapped_bytes` and caller upholds `JitSlab::load`.
        let slab = unsafe {
            JitSlab::load_tracked(
                compiled,
                decls,
                helpers,
                meta,
                Some(Arc::clone(&self.mapped_bytes)),
            )?
        };
        budget_guard.disarm();
        Ok(Arc::new(CompiledCode {
            backing: CodeBacking::Slab(slab),
        }))
    }
}

fn chunk_handle(
    chunk: Arc<CodeChunk>,
    entry_offset: usize,
    code_bytes: usize,
    meta: JitSlabMeta,
) -> Arc<CompiledCode> {
    Arc::new(CompiledCode {
        backing: CodeBacking::Chunk {
            chunk,
            entry_offset,
            code_bytes,
            meta,
        },
    })
}

pub(crate) fn arena_chunk_size(page_size: usize) -> usize {
    MAX_JIT_CODE_BYTES.max(page_size.saturating_mul(4))
}

pub(crate) fn resolve_budget_bytes(raw: Option<&str>, chunk_size: usize) -> usize {
    raw.and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_JIT_CODE_BUDGET_BYTES)
        .max(chunk_size)
}

type Page0Tables = (FxHashMap<usize, usize>, FxHashMap<usize, usize>, usize);

fn populate_page0(
    base: *mut u8,
    page_size: usize,
    helpers: &RuntimeHelpers,
) -> Result<Page0Tables, JitCompileError> {
    let (mut got, mut stub, mut cursor) = (FxHashMap::default(), FxHashMap::default(), 0usize);
    let stub_size = veneer_size();
    for &sym in KNOWN_HELPER_SYMBOLS {
        let Some(addr) = helpers.addr(sym) else {
            continue;
        };
        if got.contains_key(&addr) {
            continue;
        }
        let got_off = align_up(cursor, 8)?;
        let got_end = got_off
            .checked_add(8)
            .ok_or(JitCompileError::LayoutOverflow("page-0 GOT slot"))?;
        let stub_off = align_up(got_end, 8)?;
        let stub_end = stub_off
            .checked_add(stub_size)
            .ok_or(JitCompileError::LayoutOverflow("page-0 veneer slot"))?;
        if stub_end > page_size {
            break;
        }
        // SAFETY: Both slots lie inside writable page 0 (`0..page_size`).
        unsafe {
            base.add(got_off).cast::<u64>().write_unaligned(addr as u64);
            write_veneer(base, stub_off, addr);
        }
        got.insert(addr, got_off);
        stub.insert(addr, stub_off);
        cursor = stub_end;
    }
    Ok((got, stub, cursor))
}

fn plan_inline_tail(
    compiled: &CompiledFunction,
    decls: &ModuleDecls,
    helpers: &RuntimeHelpers,
    shared_got: &FxHashMap<usize, usize>,
    shared_stub: &FxHashMap<usize, usize>,
) -> Result<usize, JitCompileError> {
    let (mut inline_got, mut inline_stub) = (FxHashSet::default(), FxHashSet::default());
    for rel in &compiled.relocs {
        let target = apply_addend(
            resolve_reloc_target(rel.target, decls, helpers)?,
            rel.addend,
        )?;
        let shared = rel.addend == 0;
        match rel.kind {
            RelocKind::X86GotPcRel32 => {
                if !(shared && shared_got.contains_key(&target)) {
                    inline_got.insert(target);
                }
            }
            RelocKind::X86CallPc32 => {
                if !(shared && shared_stub.contains_key(&target)) {
                    inline_stub.insert(target);
                }
            }
            #[cfg(target_arch = "aarch64")]
            RelocKind::Arm64GotPage21 | RelocKind::Arm64GotPageOff12 => {
                if !(shared && shared_got.contains_key(&target)) {
                    inline_got.insert(target);
                }
            }
            #[cfg(target_arch = "aarch64")]
            RelocKind::Arm64Call26 => {
                if !(shared && shared_stub.contains_key(&target)) {
                    inline_stub.insert(target);
                }
            }
            RelocKind::X86PcRel32 | RelocKind::Abs64 => {}
            other => {
                return Err(JitCompileError::Relocation {
                    kind: "kind",
                    detail: format!("unsupported relocation kind {other:?}"),
                });
            }
        }
    }
    inline_got
        .len()
        .checked_add(inline_stub.len())
        .and_then(|n| n.checked_mul(INLINE_TAIL_SLOT_BYTES))
        .ok_or(JitCompileError::LayoutOverflow("inline relocation tail"))
}

#[cfg(test)]
mod tests;
