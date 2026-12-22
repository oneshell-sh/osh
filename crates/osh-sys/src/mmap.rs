//! Read-only `MAP_PRIVATE` file mapping wrapper for zero-copy bytecode bundle access.

use std::fmt;
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::ptr::NonNull;

/// Read-only `MAP_PRIVATE` mapping of an immutable on-disk bundle (`.oshbc` or `.zwc`).
///
/// The mapped region is guaranteed non-empty and 16-byte aligned so `rkyv` can validate and
/// lazily deserialize directly from page-cache memory without heap copies or `read()` syscalls.
pub struct ReadOnlyMmap {
    #[cfg(unix)]
    ptr: NonNull<u8>,
    #[cfg(unix)]
    len: usize,
}

#[cfg(unix)]
// SAFETY: `ReadOnlyMmap` holds an immutable `PROT_READ | MAP_PRIVATE` kernel mapping with no
// interior mutability; sending or sharing `&[u8]` across threads is safe.
unsafe impl Send for ReadOnlyMmap {}
#[cfg(unix)]
// SAFETY: `ReadOnlyMmap` exposes only shared read-only `&[u8]` access to `PROT_READ` memory.
unsafe impl Sync for ReadOnlyMmap {}

impl fmt::Debug for ReadOnlyMmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(unix)]
        {
            f.debug_struct("ReadOnlyMmap")
                .field("len", &self.len)
                .field(
                    "aligned16",
                    &(self.ptr.as_ptr() as usize).is_multiple_of(16),
                )
                .finish()
        }
        #[cfg(not(unix))]
        {
            f.debug_struct("ReadOnlyMmap").finish()
        }
    }
}

#[cfg(unix)]
impl ReadOnlyMmap {
    /// Maps `len` bytes starting at offset `0` of raw descriptor `fd` with `PROT_READ | MAP_PRIVATE`.
    ///
    /// Rejects `len == 0` and unaligned mappings (unmapping immediately if `(ptr % 16) != 0`).
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if `len == 0`, `mmap` fails, or the returned address is not
    /// 16-byte aligned.
    pub fn map_raw_fd(fd: libc::c_int, len: usize) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot mmap empty file",
            ));
        }
        // SAFETY: `addr = NULL` lets the kernel choose a fresh page-aligned region; `len > 0`
        // and `PROT_READ | MAP_PRIVATE` creates a read-only private mapping with no aliasing.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(ptr) = NonNull::new(raw.cast::<u8>()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "mmap returned null pointer",
            ));
        };
        if !(ptr.as_ptr() as usize).is_multiple_of(16) {
            // SAFETY: `raw` and `len` match the successful `mmap` call directly above.
            unsafe {
                let _ = libc::munmap(raw, len);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "mmap address is not 16-byte aligned",
            ));
        }
        Ok(Self { ptr, len })
    }

    /// Maps `len` bytes of an open read-only [`File`] with `PROT_READ | MAP_PRIVATE`.
    ///
    /// The mapping remains valid after `file` is closed or unlinked.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if `len == 0`, `mmap` fails, or alignment fails.
    pub fn map_file(file: &File, len: usize) -> io::Result<Self> {
        Self::map_raw_fd(file.as_raw_fd(), len)
    }

    /// Returns the mapped bytes as a contiguous 16-byte-aligned read-only slice.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self.ptr` points to a live `PROT_READ` mapping of exact length `self.len`
        // owned by `self` until `Drop`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyMmap {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from a successful `mmap` in `map_raw_fd`
        // and are unmapped exactly once when `ReadOnlyMmap` drops.
        unsafe {
            let _ = libc::munmap(self.ptr.as_ptr().cast::<libc::c_void>(), self.len);
        }
    }
}

#[cfg(not(unix))]
impl ReadOnlyMmap {
    /// Non-Unix fallback slice view (never constructed on non-Unix targets).
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &[]
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::ReadOnlyMmap;
    use std::fs::{self, File};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn maps_file_aligned_and_survives_close_and_unlink() {
        let dir = std::env::temp_dir().join(format!(
            "osh-mmap-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("bundle.bin");
        let payload: Vec<u8> = (0u8..=255).cycle().take(20_000).collect();
        let mut f = File::create(&path).expect("create file");
        f.write_all(&payload).expect("write payload");
        drop(f);

        let rf = File::open(&path).expect("open file");
        assert!(ReadOnlyMmap::map_file(&rf, 0).is_err());

        let mapped = ReadOnlyMmap::map_file(&rf, payload.len()).expect("mmap file");
        assert!((mapped.as_bytes().as_ptr() as usize).is_multiple_of(16));
        assert_eq!(mapped.as_bytes(), payload.as_slice());

        // Closing the descriptor and unlinking the path must keep the mapping intact.
        drop(rf);
        fs::remove_file(&path).expect("unlink file");
        assert_eq!(mapped.as_bytes(), payload.as_slice());
        drop(mapped);

        let _ = fs::remove_dir_all(&dir);
    }
}
