//! Trust-validated, `dirfd`-pinned directory handle (`openat`/`fstat`/`renameat`/`unlinkat`).

use std::{fs::File, io, path::Path};

#[cfg(unix)]
use std::{
    ffi::{CStr, CString},
    fs::DirBuilder,
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    ptr::NonNull,
};

/// Metadata for a regular file entry enumerated inside a [`TrustedDir`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct TrustedDirEntry {
    pub name: String,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
}

/// RAII handle to a trust-validated directory pinned to its underlying inode (`OwnedFd` on Unix).
#[derive(Debug)]
pub struct TrustedDir {
    #[cfg(unix)]
    dirfd: OwnedFd,
    #[cfg(not(unix))]
    _unsupported: std::convert::Infallible,
}

#[cfg(unix)]
impl TrustedDir {
    /// Opens an existing directory without following a final symlink and verifies `S_ISDIR`,
    /// `euid` ownership, and `(mode & 0o022) == 0`. Returns `Ok(None)` when untrusted.
    pub fn open_existing(path: &Path) -> io::Result<Option<Self>> {
        let c_path = Self::path_to_cstr(path)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let raw_fd = match Self::retry_eintr(|| {
            // SAFETY: `c_path` is NUL-terminated; `open` without `O_CREAT` takes 2 args.
            unsafe { libc::open(c_path.as_ptr(), flags) }
        }) {
            Ok(fd) => fd,
            Err(e) if Self::is_skip_err(&e, false) => return Ok(None),
            Err(e) => return Err(e),
        };
        // Move the long-lived cache dirfd out of FDs 0..63 so user/Bash `{fd}`
        // redirections (`0..9` and `10..`) never collide with the cache anchor.
        // SAFETY: `raw_fd` is a valid open descriptor just returned by `libc::open`.
        let lifted = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 64) };
        let final_fd = if lifted >= 0 {
            // SAFETY: `raw_fd` was just returned by `libc::open` and replaced by `lifted`.
            unsafe { libc::close(raw_fd) };
            lifted
        } else {
            raw_fd
        };
        // SAFETY: `final_fd` is a valid open descriptor owned solely by this struct.
        let dirfd = unsafe { OwnedFd::from_raw_fd(final_fd) };
        Ok(Self::fstat_trusted(dirfd.as_raw_fd(), libc::S_IFDIR)?.map(|_| Self { dirfd }))
    }

    /// Opens or creates a `0o700` directory at `path`, pinning its validated `dirfd`.
    pub fn open_or_create(path: &Path) -> io::Result<Option<Self>> {
        match Self::open_existing(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Err(e) = DirBuilder::new().recursive(true).mode(0o700).create(path)
                    && e.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(e);
                }
                Self::open_existing(path)
            }
            other => other,
        }
    }

    /// Opens regular child `name` via `openat(O_NOFOLLOW)` and verifies `S_ISREG`, `euid`,
    /// `(mode & 0o022) == 0`, and `size <= max_bytes`.
    pub fn open_trusted_file(&self, name: &str, max_bytes: u64) -> io::Result<Option<(File, u64)>> {
        let c_name = Self::validate_rel_name(name)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let raw_fd = match Self::retry_eintr(|| {
            // SAFETY: `self.dirfd` is an open dirfd and `c_name` is a NUL-terminated relative name.
            unsafe { libc::openat(self.dirfd.as_raw_fd(), c_name.as_ptr(), flags) }
        }) {
            Ok(fd) => fd,
            Err(e) if Self::is_skip_err(&e, true) => return Ok(None),
            Err(e) => return Err(e),
        };
        // SAFETY: `raw_fd` is a newly opened descriptor returned by `libc::openat` (>= 0).
        let file = unsafe { File::from_raw_fd(raw_fd) };
        let ok = Self::fstat_trusted(file.as_raw_fd(), libc::S_IFREG)?
            .filter(|st| st.st_size >= 0 && (st.st_size as u64) <= max_bytes);
        Ok(ok.map(|st| (file, st.st_size as u64)))
    }

    /// Exclusively creates a `0o600` regular file `name` inside this directory (`O_CREAT|O_EXCL`).
    pub fn create_temp_exclusive(&self, name: &str) -> io::Result<File> {
        let c_name = Self::validate_rel_name(name)?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mode: libc::c_uint = 0o600;
        let raw_fd = Self::retry_eintr(|| {
            // SAFETY: `self.dirfd` is valid, `c_name` is NUL-terminated, and variadic `mode` is
            // promoted to `libc::c_uint` per C default argument promotions.
            unsafe { libc::openat(self.dirfd.as_raw_fd(), c_name.as_ptr(), flags, mode) }
        })?;
        // SAFETY: `raw_fd` is a newly created descriptor returned by `libc::openat` (>= 0).
        Ok(unsafe { File::from_raw_fd(raw_fd) })
    }

    /// Atomically renames `old_name` to `new_name` within this pinned directory.
    pub fn rename_at(&self, old_name: &str, new_name: &str) -> io::Result<()> {
        let c_old = Self::validate_rel_name(old_name)?;
        let c_new = Self::validate_rel_name(new_name)?;
        let fd = self.dirfd.as_raw_fd();
        // SAFETY: `fd` is an open dirfd and both names are validated NUL-terminated C strings.
        Self::check_rc(unsafe { libc::renameat(fd, c_old.as_ptr(), fd, c_new.as_ptr()) })
    }

    /// Unlinks child entry `name` within this pinned directory.
    pub fn unlink_at(&self, name: &str) -> io::Result<()> {
        let c_name = Self::validate_rel_name(name)?;
        // SAFETY: `self.dirfd` is an open dirfd and `c_name` is a validated NUL-terminated C string.
        Self::check_rc(unsafe { libc::unlinkat(self.dirfd.as_raw_fd(), c_name.as_ptr(), 0) })
    }

    /// Lists UTF-8 regular files owned by `euid` in this pinned directory without following symlinks.
    pub fn list_regular_entries(&self) -> io::Result<Vec<TrustedDirEntry>> {
        let fd = self.dirfd.as_raw_fd();
        // SAFETY: `fd` is valid; `F_DUPFD_CLOEXEC` duplicates it with `FD_CLOEXEC`.
        let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup_fd` is a valid open directory fd; `fdopendir` takes ownership on success.
        let Some(dir_ptr) = NonNull::new(unsafe { libc::fdopendir(dup_fd) }) else {
            let err = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so ownership of `dup_fd` stayed here.
            unsafe { libc::close(dup_fd) };
            return Err(err);
        };
        struct Guard(NonNull<libc::DIR>);
        impl Drop for Guard {
            fn drop(&mut self) {
                // SAFETY: `self.0` was returned by `libc::fdopendir` and has not been closed yet.
                let _ = unsafe { libc::closedir(self.0.as_ptr()) };
            }
        }
        let _guard = Guard(dir_ptr);
        // SAFETY: `dir_ptr` is a valid `DIR*` (rewind resets shared open-file-description offset)
        // and `geteuid` is always safe on POSIX.
        let (euid, mut entries) = unsafe {
            libc::rewinddir(dir_ptr.as_ptr());
            (libc::geteuid(), Vec::new())
        };
        let nofollow = libc::AT_SYMLINK_NOFOLLOW;
        loop {
            // SAFETY: `errno_ptr` is this thread's valid `errno`, `dir_ptr` is open under `_guard`.
            let (ent, err) = unsafe {
                *crate::signal::errno_ptr() = 0;
                let e = libc::readdir(dir_ptr.as_ptr());
                (
                    e,
                    if e.is_null() {
                        *crate::signal::errno_ptr()
                    } else {
                        0
                    },
                )
            };
            if ent.is_null() {
                return (err == 0)
                    .then_some(entries)
                    .ok_or_else(|| io::Error::from_raw_os_error(err));
            }
            // SAFETY: `ent` is non-null and `d_name` is NUL-terminated.
            let c_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let Some(name) = c_name.to_str().ok().filter(|&n| n != "." && n != "..") else {
                continue;
            };
            let mut st = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `fd` is valid, `c_name` is NUL-terminated, and `st` is initialized when rc==0.
            let st = unsafe {
                if libc::fstatat(fd, c_name.as_ptr(), st.as_mut_ptr(), nofollow) != 0 {
                    continue;
                }
                st.assume_init()
            };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != euid {
                continue;
            }
            #[allow(clippy::unnecessary_cast, reason = "Unix time_t/c_long widths")]
            entries.push(TrustedDirEntry {
                name: name.to_owned(),
                size: st.st_size.max(0) as u64,
                mtime_sec: st.st_mtime as i64,
                mtime_nsec: st.st_mtime_nsec as i64,
            });
        }
    }

    fn check_rc(rc: libc::c_int) -> io::Result<()> {
        (rc == 0).then_some(()).ok_or_else(io::Error::last_os_error)
    }

    fn is_skip_err(e: &io::Error, allow_noent: bool) -> bool {
        let c = e.raw_os_error();
        matches!(c, Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR))
            || (allow_noent && e.kind() == io::ErrorKind::NotFound)
    }

    fn validate_rel_name(name: &str) -> io::Result<CString> {
        if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/') {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    fn path_to_cstr(path: &Path) -> io::Result<CString> {
        let mut b = path.as_os_str().as_bytes();
        if b.is_empty() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        while b.len() > 1 && b[b.len() - 1] == b'/' {
            b = &b[..b.len() - 1];
        }
        CString::new(b).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    fn retry_eintr(mut f: impl FnMut() -> libc::c_int) -> io::Result<libc::c_int> {
        loop {
            let fd = f();
            if fd >= 0 {
                return Ok(fd);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    fn fstat_trusted(fd: RawFd, ftype: libc::mode_t) -> io::Result<Option<libc::stat>> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is valid, `st` is initialized when `fstat` returns 0, and `geteuid` is infallible.
        let (st, euid) = unsafe {
            Self::check_rc(libc::fstat(fd, st.as_mut_ptr()))?;
            (st.assume_init(), libc::geteuid())
        };
        let ok =
            (st.st_mode & libc::S_IFMT) == ftype && st.st_uid == euid && (st.st_mode & 0o022) == 0;
        Ok(ok.then_some(st))
    }
}

#[cfg(not(unix))]
impl TrustedDir {
    pub fn open_existing(_: &Path) -> io::Result<Option<Self>> {
        Ok(None)
    }
    pub fn open_or_create(_: &Path) -> io::Result<Option<Self>> {
        Ok(None)
    }
    pub fn open_trusted_file(&self, _: &str, _: u64) -> io::Result<Option<(File, u64)>> {
        match self._unsupported {}
    }
    pub fn create_temp_exclusive(&self, _: &str) -> io::Result<File> {
        match self._unsupported {}
    }
    pub fn rename_at(&self, _: &str, _: &str) -> io::Result<()> {
        match self._unsupported {}
    }
    pub fn unlink_at(&self, _: &str) -> io::Result<()> {
        match self._unsupported {}
    }
    pub fn list_regular_entries(&self) -> io::Result<Vec<TrustedDirEntry>> {
        match self._unsupported {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::PathBuf;

    #[test]
    fn trusted_dir_validates_trust_rejects_bad_names_and_pins_inode() {
        let root = std::env::temp_dir().join(format!("osh-dt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let open = |p: &Path| TrustedDir::open_or_create(p).unwrap();
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().mode() & 0o777;
        let mk = |name: &str, m: u32| {
            let d = root.join(name);
            fs::create_dir(&d).unwrap();
            fs::set_permissions(&d, Permissions::from_mode(m)).unwrap();
            d
        };
        let put = |td: &TrustedDir, tmp: &str, dst: &str, data: &[u8]| {
            let mut f = td.create_temp_exclusive(tmp).unwrap();
            f.write_all(data).unwrap();
            td.rename_at(tmp, dst).unwrap();
        };

        let (target, sym, dang) = (mk("real", 0o700), root.join("sym"), root.join("d"));
        symlink(&target, &sym).unwrap();
        symlink(root.join("missing"), &dang).unwrap();
        assert!(open(&sym).is_none() && open(&dang).is_none());
        assert!(open(&PathBuf::from(format!("{}/", sym.display()))).is_none());
        assert!(open(&mk("gw", 0o770)).is_none() && open(&mk("ww", 0o777)).is_none());
        let plain = root.join("plain");
        fs::write(&plain, b"x").unwrap();
        assert!(open(&plain).is_none());

        let (orig, moved, decoy) = (root.join("c"), root.join("m"), root.join("d2"));
        let td = open(&orig).unwrap();
        assert_eq!(mode(&orig), 0o700);
        for bad in ["", ".", "..", "a/b", "/abs", "bad\0name"] {
            assert!(td.open_trusted_file(bad, 64).is_err());
            assert!(td.create_temp_exclusive(bad).is_err());
            assert!(td.rename_at(bad, "x").is_err() && td.rename_at("x", bad).is_err());
            assert!(td.unlink_at(bad).is_err());
        }
        put(&td, "a.tmp", "a.oshbc", b"hello");
        assert_eq!(mode(&orig.join("a.oshbc")), 0o600);
        symlink(orig.join("a.oshbc"), orig.join("link.oshbc")).unwrap();
        fs::write(orig.join("gw.oshbc"), b"data").unwrap();
        fs::set_permissions(orig.join("gw.oshbc"), Permissions::from_mode(0o660)).unwrap();
        let none = |n, lim| td.open_trusted_file(n, lim).unwrap().is_none();
        assert!(none("link.oshbc", 64) && none("gw.oshbc", 64) && none("a.oshbc", 4));

        fs::create_dir(&decoy).unwrap();
        fs::rename(&orig, &moved).unwrap();
        symlink(&decoy, &orig).unwrap();

        let (rf, sz) = td.open_trusted_file("a.oshbc", 64).unwrap().unwrap();
        assert_eq!((sz, io::read_to_string(rf).unwrap().as_str()), (5, "hello"));
        put(&td, "b.tmp", "b.oshbc", b"world!");
        assert!(moved.join("b.oshbc").exists() && !decoy.join("b.oshbc").exists());

        let e1 = td.list_regular_entries().unwrap();
        let e2 = td.list_regular_entries().unwrap();
        assert_eq!(e1.len(), e2.len());
        assert!(e1.iter().any(|e| e.name == "a.oshbc" && e.size == 5));
        assert!(e1.iter().any(|e| e.name == "b.oshbc" && e.size == 6));
        assert!(!e1.iter().any(|e| e.name == "link.oshbc"));
        td.unlink_at("b.oshbc").unwrap();
        assert!(!moved.join("b.oshbc").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
