//! Low-level mmap, W^X protection, trap padding, and veneer helpers for `CodeArena`.

use std::ffi::c_void;
use std::ptr;

use crate::abi::JitCompileError;
use crate::slab::last_os_errno;

#[cfg(target_os = "linux")]
const PR_SET_VMA: libc::c_int = 0x5356_4d41;
#[cfg(target_os = "linux")]
const PR_SET_VMA_ANON_NAME: libc::c_ulong = 0;

pub(super) fn alloc_chunk_mmap(chunk_size: usize) -> Result<*mut c_void, JitCompileError> {
    #[cfg(target_os = "macos")]
    let (prot, flags) = (
        libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_JIT,
    );
    #[cfg(not(target_os = "macos"))]
    let (prot, flags) = (
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
    );
    // SAFETY: Anonymous private mapping with page-aligned non-zero `chunk_size`.
    let mem = unsafe { libc::mmap(ptr::null_mut(), chunk_size, prot, flags, -1, 0) };
    if mem == libc::MAP_FAILED {
        return Err(JitCompileError::MmapFailed {
            errno: last_os_errno(),
        });
    }
    #[cfg(target_os = "linux")]
    // SAFETY: Best-effort anonymous VMA naming on the newly mapped chunk; errors are ignored.
    unsafe {
        libc::prctl(
            PR_SET_VMA,
            PR_SET_VMA_ANON_NAME,
            mem.addr() as libc::c_ulong,
            chunk_size as libc::c_ulong,
            c"osh-jit-code".as_ptr() as libc::c_ulong,
        );
    }
    Ok(mem)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn set_region_prot(base: *mut u8, len: usize, prot: libc::c_int) -> libc::c_int {
    // SAFETY: Callers pass page-aligned `base` and `len` within an active chunk mapping.
    unsafe { libc::mprotect(base.cast::<c_void>(), len, prot) }
}

#[cfg(target_os = "macos")]
pub(super) fn set_jit_writable(writable: bool) {
    unsafe extern "C" {
        fn pthread_jit_write_protect_np(enabled: libc::c_int);
    }
    // SAFETY: Toggles per-thread `MAP_JIT` write protection (0 = RW, 1 = RX).
    unsafe { pthread_jit_write_protect_np(i32::from(!writable)) };
}

/// RAII guard restoring per-thread `MAP_JIT` RX protection on early return or error.
#[cfg(target_os = "macos")]
pub(super) struct JitWriteGuard;

#[cfg(target_os = "macos")]
impl JitWriteGuard {
    pub(super) fn enter() -> Self {
        set_jit_writable(true);
        Self
    }
}

#[cfg(target_os = "macos")]
impl Drop for JitWriteGuard {
    fn drop(&mut self) {
        set_jit_writable(false);
    }
}

pub(super) fn veneer_size() -> usize {
    if cfg!(target_arch = "aarch64") {
        16
    } else {
        14
    }
}

/// # Safety
/// `base + off` must be writable for [`veneer_size`] bytes.
pub(super) unsafe fn write_veneer(base: *mut u8, off: usize, target: usize) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Caller guarantees 16 writable bytes at `base + off`.
    unsafe {
        crate::slab::write_arm64_veneer(base, off, target)
    };
    #[cfg(not(target_arch = "aarch64"))]
    // SAFETY: Caller guarantees 14 writable bytes at `base + off`.
    unsafe {
        crate::slab::write_x86_veneer(base, off, target)
    };
}

pub(super) fn fill_trap_bytes(dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    {
        let (chunks, rem) = dst.as_chunks_mut::<4>();
        for c in chunks {
            *c = 0xD420_0000u32.to_le_bytes();
        }
        rem.fill(0);
    }
    #[cfg(target_arch = "x86_64")]
    dst.fill(0xCC);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    dst.fill(0);
}

/// # Safety
/// `base[start..end]` must be valid for writes and exclusively accessible.
pub(super) unsafe fn fill_trap_padding(base: *mut u8, start: usize, end: usize) {
    if start >= end {
        return;
    }
    // SAFETY: Caller guarantees `base + start..base + end` is writable and uniquely accessed.
    fill_trap_bytes(unsafe { std::slice::from_raw_parts_mut(base.add(start), end - start) });
}

pub(super) struct BudgetGuard<'a> {
    mapped: &'a std::sync::atomic::AtomicUsize,
    bytes: usize,
    armed: bool,
}

impl<'a> BudgetGuard<'a> {
    pub(super) fn reserve(
        mapped: &'a std::sync::atomic::AtomicUsize,
        bytes: usize,
        budget: usize,
    ) -> Result<Self, crate::abi::JitCompileError> {
        use std::sync::atomic::Ordering;
        let mut cur = mapped.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(bytes).filter(|&n| n <= budget).ok_or(
                crate::abi::JitCompileError::BudgetExhausted {
                    mapped: cur,
                    budget,
                },
            )?;
            match mapped.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Ok(Self {
                        mapped,
                        bytes,
                        armed: true,
                    });
                }
                Err(observed) => cur = observed,
            }
        }
    }

    pub(super) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for BudgetGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.mapped
                .fetch_sub(self.bytes, std::sync::atomic::Ordering::Release);
        }
    }
}
