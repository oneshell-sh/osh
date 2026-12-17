//! Read-only RAII memory-mapped file wrapper (`mmap(2)` + `munmap(2)`).

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::slice;

/// Read-only private memory mapping (`PROT_READ | MAP_PRIVATE`) of a regular file.
///
/// Automatically unmaps the address range on [`Drop`]. Empty files succeed without calling
/// `mmap(2)` (POSIX rejects zero-length mappings with `EINVAL`) and deref to `&[]`.
pub struct MappedFile {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: `MappedFile` uniquely owns an immutable `PROT_READ | MAP_PRIVATE` mapping (or a
// zero-length dangling pointer) that is only unmapped in `Drop::drop(&mut self)`.
unsafe impl Send for MappedFile {}

// SAFETY: Shared references only allow immutable reads from the `PROT_READ` mapping.
unsafe impl Sync for MappedFile {}

impl fmt::Debug for MappedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedFile")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl MappedFile {
    /// Opens `path` and maps its entire contents read-only (`PROT_READ`, `MAP_PRIVATE`).
    ///
    /// # Safety
    ///
    /// Exposure of a file-backed mapping as an immutable Rust byte slice (`&[u8]`) cannot be
    /// enforced by POSIX `PROT_READ | MAP_PRIVATE` alone:
    ///
    /// - If the underlying file is truncated while mapped (by another process or via another
    ///   file descriptor), reading pages past the new EOF raises `SIGBUS`, terminating the
    ///   process.
    /// - If the underlying file is modified externally while mapped, bytes observed through
    ///   `&[u8]` may change without interior mutability, violating Rust's aliasing and
    ///   immutability guarantees (undefined behavior).
    ///
    /// The caller must guarantee that the file at `path` is neither modified nor truncated for
    /// the entire lifetime of the returned [`MappedFile`].
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if opening the file, querying metadata, or calling `mmap(2)`
    /// fails, or if `path` is not a regular file.
    pub unsafe fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        // SAFETY: Caller guarantees the opened file is neither modified nor truncated for the
        // entire lifetime of the returned `MappedFile`.
        unsafe { Self::from_file(&file) }
    }

    /// Maps an already-open regular [`File`] read-only (`PROT_READ`, `MAP_PRIVATE`).
    ///
    /// # Safety
    ///
    /// Even with `PROT_READ | MAP_PRIVATE`, POSIX does not isolate a file-backed mapping from
    /// concurrent external truncation or writes:
    ///
    /// - Truncating the underlying file while mapped causes accesses to pages beyond the new
    ///   EOF to raise `SIGBUS`.
    /// - Modifying the underlying file externally while mapped can mutate bytes exposed through
    ///   `&[u8]` without interior mutability, causing undefined behavior under Rust's memory
    ///   model.
    ///
    /// The caller must guarantee that the underlying file is neither modified nor truncated for
    /// the entire lifetime of the returned [`MappedFile`].
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if querying metadata, converting length, or calling `mmap(2)`
    /// fails, or if `file` is not a regular file.
    pub unsafe fn from_file(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot mmap non-regular file",
            ));
        }
        let len = usize::try_from(meta.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file too large to map"))?;
        if len == 0 {
            return Ok(Self {
                ptr: NonNull::dangling(),
                len: 0,
            });
        }
        // SAFETY: `file.as_raw_fd()` is a valid open descriptor for a regular file of length
        // `len > 0`; `addr = null` requests a kernel-chosen page-aligned mapping; `PROT_READ`
        // with `MAP_PRIVATE` creates an immutable private mapping.
        let raw = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        Ok(Self { ptr, len })
    }

    /// Returns the mapped file contents as a byte slice.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: `self.ptr` points to a valid `PROT_READ` mapping of `self.len` bytes
            // that stays mapped for the lifetime of `&self`, and the `unsafe` constructor
            // precondition guarantees the backing file is neither modified nor truncated.
            unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
        }
    }

    /// Returns the mapped file length in bytes.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the mapped file is empty.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Deref for MappedFile {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsRef<[u8]> for MappedFile {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: `self.ptr` and `self.len` come from a successful `libc::mmap` call in
            // `MappedFile::from_file` and have not been unmapped yet.
            unsafe {
                let _ = libc::munmap(self.ptr.as_ptr().cast::<libc::c_void>(), self.len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    fn temp_path(tag: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("osh-sys-mmap-{tag}-{}-{id}", std::process::id()))
    }

    #[test]
    fn mapped_file_empty_small_large_and_errors() {
        // Empty file succeeds without calling mmap(2).
        let empty_path = temp_path("empty");
        fs::write(&empty_path, b"").expect("write empty");
        // SAFETY: `empty_path` is uniquely created by this test and never mutated while mapped.
        let empty = unsafe { MappedFile::open(&empty_path) }.expect("open empty");
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(&*empty, b"");
        drop(empty);
        let _ = fs::remove_file(&empty_path);

        // Multi-page file is page-aligned and matches written bytes.
        let large_path = temp_path("large");
        let payload: Vec<u8> = (0..12_288usize).map(|i| (i % 251) as u8).collect();
        fs::write(&large_path, &payload).expect("write large");
        // SAFETY: `large_path` is uniquely created by this test and never mutated while mapped.
        let mapped = unsafe { MappedFile::open(&large_path) }.expect("open large");
        assert!(!mapped.is_empty());
        assert_eq!(mapped.len(), payload.len());
        assert_eq!(mapped.as_bytes(), payload.as_slice());
        assert_eq!(mapped.as_ptr() as usize % 4096, 0);
        drop(mapped);
        let _ = fs::remove_file(&large_path);

        // Non-existent file and directory return errors cleanly.
        // SAFETY: Test-owned non-existent path; open fails before creating any mapping.
        assert!(unsafe { MappedFile::open(temp_path("missing")) }.is_err());
        let dir_path = temp_path("dir");
        fs::create_dir_all(&dir_path).expect("create dir");
        // SAFETY: Test-owned directory path; `from_file` rejects non-regular files before mmap.
        assert!(unsafe { MappedFile::open(&dir_path) }.is_err());
        let _ = fs::remove_dir_all(&dir_path);
    }
}
