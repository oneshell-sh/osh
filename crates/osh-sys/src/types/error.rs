//! Platform-neutral OS error wrapper and classified error kinds.

use std::error::Error;
use std::fmt;
use std::io;

/// Classified category for [`SysError`] so downstream crates never match raw `errno` integers.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SysErrorKind {
    Interrupted,
    WouldBlock,
    NotFound,
    PermissionDenied,
    ExecFormat,
    NoChild,
    BadFd,
    BrokenPipe,
    Io,
    Invalid,
    Unsupported,
    TooManyOpenFiles,
    Other(i32),
}

/// OS syscall error preserving the raw POSIX `errno` and operation context.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[must_use]
pub struct SysError {
    errno: i32,
    context: &'static str,
}

impl SysError {
    /// Constructs a `SysError` from a raw POSIX `errno` and operation label.
    #[inline]
    pub const fn new(errno: i32, context: &'static str) -> Self {
        Self { errno, context }
    }

    /// Constructs a `SysError` for `EPIPE` (broken pipe).
    #[inline]
    pub const fn broken_pipe(context: &'static str) -> Self {
        Self::new(libc::EPIPE, context)
    }

    /// Constructs a `SysError` for `EIO` (I/O error).
    #[inline]
    pub const fn io_error(context: &'static str) -> Self {
        Self::new(libc::EIO, context)
    }

    /// Constructs a `SysError` for `EINVAL` (invalid argument).
    #[inline]
    pub const fn invalid(context: &'static str) -> Self {
        Self::new(libc::EINVAL, context)
    }

    /// Constructs a `SysError` for `EACCES` (permission denied).
    #[inline]
    pub const fn permission_denied(context: &'static str) -> Self {
        Self::new(libc::EACCES, context)
    }

    /// Constructs a `SysError` for `EMFILE` (too many open files).
    #[inline]
    pub const fn too_many_open_files(context: &'static str) -> Self {
        Self::new(libc::EMFILE, context)
    }

    /// Constructs a `SysError` for `EINTR` (interrupted syscall).
    #[inline]
    pub const fn interrupted(context: &'static str) -> Self {
        Self::new(libc::EINTR, context)
    }

    /// Constructs a `SysError` for `EAGAIN` (resource temporarily unavailable).
    #[inline]
    pub const fn would_block(context: &'static str) -> Self {
        Self::new(libc::EAGAIN, context)
    }

    /// Captures the current thread's `errno` for `context`.
    #[inline]
    pub fn last_os_error(context: &'static str) -> Self {
        let errno = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        Self { errno, context }
    }

    /// Converts an [`io::Error`] into a `SysError` with an operation label.
    #[inline]
    pub fn from_io(err: io::Error, context: &'static str) -> Self {
        let errno = err.raw_os_error().unwrap_or_else(|| match err.kind() {
            io::ErrorKind::NotFound => libc::ENOENT,
            io::ErrorKind::PermissionDenied => libc::EACCES,
            io::ErrorKind::AlreadyExists => libc::EEXIST,
            io::ErrorKind::WouldBlock => libc::EAGAIN,
            io::ErrorKind::InvalidInput => libc::EINVAL,
            io::ErrorKind::Interrupted => libc::EINTR,
            io::ErrorKind::BrokenPipe => libc::EPIPE,
            _ => libc::EIO,
        });
        Self { errno, context }
    }

    pub const NOT_FOUND: Self = Self::new(libc::ENOENT, "lookup");
    pub const PERMISSION_DENIED: Self = Self::new(libc::EACCES, "lookup");
    pub const IS_A_DIRECTORY: Self = Self::new(libc::EISDIR, "lookup");

    /// Returns the classified [`SysErrorKind`] for this error.
    #[inline]
    #[must_use]
    pub const fn kind(self) -> SysErrorKind {
        match self.errno {
            libc::EINTR => SysErrorKind::Interrupted,
            libc::EAGAIN => SysErrorKind::WouldBlock,
            #[cfg(any(target_os = "windows", target_os = "vxworks"))]
            libc::EWOULDBLOCK => SysErrorKind::WouldBlock,
            libc::ENOENT => SysErrorKind::NotFound,
            libc::EACCES => SysErrorKind::PermissionDenied,
            libc::ENOEXEC => SysErrorKind::ExecFormat,
            libc::ECHILD => SysErrorKind::NoChild,
            libc::EBADF => SysErrorKind::BadFd,
            libc::EPIPE => SysErrorKind::BrokenPipe,
            libc::EIO => SysErrorKind::Io,
            libc::EINVAL => SysErrorKind::Invalid,
            libc::ENOSYS => SysErrorKind::Unsupported,
            libc::EMFILE => SysErrorKind::TooManyOpenFiles,
            other => SysErrorKind::Other(other),
        }
    }

    /// Returns the raw POSIX `errno` value.
    #[inline]
    #[must_use]
    pub const fn errno(self) -> i32 {
        self.errno
    }

    /// Returns the static syscall or operation label.
    #[inline]
    #[must_use]
    pub const fn context(self) -> &'static str {
        self.context
    }

    /// Converts this error into an [`io::Error`] with the same `errno`.
    #[inline]
    #[must_use]
    pub fn to_io_error(self) -> io::Error {
        io::Error::from_raw_os_error(self.errno)
    }

    /// Returns `true` if `errno` is `EINTR`.
    #[inline]
    #[must_use]
    pub const fn is_interrupted(self) -> bool {
        self.errno == libc::EINTR
    }

    /// Returns `true` if `errno` is `EAGAIN` or `EWOULDBLOCK`.
    #[inline]
    #[must_use]
    pub const fn is_would_block(self) -> bool {
        self.errno == libc::EAGAIN || self.errno == libc::EWOULDBLOCK
    }

    /// Returns `true` if `errno` is `ENOENT`.
    #[inline]
    #[must_use]
    pub const fn is_not_found(self) -> bool {
        self.errno == libc::ENOENT
    }

    /// Returns `true` if `errno` is `EEXIST`.
    #[inline]
    #[must_use]
    pub const fn is_already_exists(self) -> bool {
        self.errno == libc::EEXIST
    }

    /// Returns `true` if `errno` is `EACCES`.
    #[inline]
    #[must_use]
    pub const fn is_permission_denied(self) -> bool {
        self.errno == libc::EACCES
    }

    /// Returns `true` if `errno` is `ENOEXEC`.
    #[inline]
    #[must_use]
    pub const fn is_exec_format(self) -> bool {
        self.errno == libc::ENOEXEC
    }

    /// Returns `true` if `errno` is `ECHILD`.
    #[inline]
    #[must_use]
    pub const fn is_no_child(self) -> bool {
        self.errno == libc::ECHILD
    }

    /// Returns `true` if `errno` is `EBADF`.
    #[inline]
    #[must_use]
    pub const fn is_bad_fd(self) -> bool {
        self.errno == libc::EBADF
    }

    /// Returns `true` if `errno` is `EPIPE`.
    #[inline]
    #[must_use]
    pub const fn is_broken_pipe(self) -> bool {
        self.errno == libc::EPIPE
    }

    /// Returns `true` if `errno` is `EIO`.
    #[inline]
    #[must_use]
    pub const fn is_io_error(self) -> bool {
        self.errno == libc::EIO
    }

    /// Returns `true` if `errno` is `EINVAL`.
    #[inline]
    #[must_use]
    pub const fn is_invalid(self) -> bool {
        self.errno == libc::EINVAL
    }

    /// Returns `true` if `errno` is `ENOSYS`.
    #[inline]
    #[must_use]
    pub const fn is_unsupported(self) -> bool {
        self.errno == libc::ENOSYS
    }

    /// The text of the C library for `errno`, such as `No such file or directory`.
    #[must_use]
    pub fn reason(self) -> String {
        let mut text = self.to_io_error().to_string();
        if let Some(end) = text.rfind(" (os error ") {
            text.truncate(end);
        }
        text
    }
}

impl From<SysError> for io::Error {
    #[inline]
    fn from(err: SysError) -> Self {
        err.to_io_error()
    }
}

impl From<io::Error> for SysError {
    #[inline]
    fn from(err: io::Error) -> Self {
        Self::from_io(err, "io")
    }
}

impl fmt::Display for SysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}",
            self.context,
            io::Error::from_raw_os_error(self.errno)
        )
    }
}

impl Error for SysError {}

/// Maps a POSIX `E*` error name (such as `b"ENOENT"` or `b"EWOULDBLOCK"`) to the
/// current platform's `libc` errno constant.
#[must_use]
pub fn errno_from_name(name: &[u8]) -> Option<i32> {
    Some(match name {
        b"EPERM" => libc::EPERM,
        b"ENOENT" => libc::ENOENT,
        b"ESRCH" => libc::ESRCH,
        b"EINTR" => libc::EINTR,
        b"EIO" => libc::EIO,
        b"ENXIO" => libc::ENXIO,
        b"E2BIG" => libc::E2BIG,
        b"ENOEXEC" => libc::ENOEXEC,
        b"EBADF" => libc::EBADF,
        b"ECHILD" => libc::ECHILD,
        b"EAGAIN" => libc::EAGAIN,
        b"EWOULDBLOCK" => libc::EWOULDBLOCK,
        b"ENOMEM" => libc::ENOMEM,
        b"EACCES" => libc::EACCES,
        b"EFAULT" => libc::EFAULT,
        #[cfg(unix)]
        b"ENOTBLK" => libc::ENOTBLK,
        b"EBUSY" => libc::EBUSY,
        b"EEXIST" => libc::EEXIST,
        b"EXDEV" => libc::EXDEV,
        b"ENODEV" => libc::ENODEV,
        b"ENOTDIR" => libc::ENOTDIR,
        b"EISDIR" => libc::EISDIR,
        b"EINVAL" => libc::EINVAL,
        b"ENFILE" => libc::ENFILE,
        b"EMFILE" => libc::EMFILE,
        b"ENOTTY" => libc::ENOTTY,
        b"ETXTBSY" => libc::ETXTBSY,
        b"EFBIG" => libc::EFBIG,
        b"ENOSPC" => libc::ENOSPC,
        b"ESPIPE" => libc::ESPIPE,
        b"EROFS" => libc::EROFS,
        b"EMLINK" => libc::EMLINK,
        b"EPIPE" => libc::EPIPE,
        b"EDOM" => libc::EDOM,
        b"ERANGE" => libc::ERANGE,
        b"EDEADLK" => libc::EDEADLK,
        b"ENAMETOOLONG" => libc::ENAMETOOLONG,
        b"ENOLCK" => libc::ENOLCK,
        b"ENOSYS" => libc::ENOSYS,
        b"ENOTEMPTY" => libc::ENOTEMPTY,
        b"ELOOP" => libc::ELOOP,
        b"ENOMSG" => libc::ENOMSG,
        b"EIDRM" => libc::EIDRM,
        b"EPROTO" => libc::EPROTO,
        b"EBADMSG" => libc::EBADMSG,
        b"EOVERFLOW" => libc::EOVERFLOW,
        b"EILSEQ" => libc::EILSEQ,
        b"ENOTSOCK" => libc::ENOTSOCK,
        b"EDESTADDRREQ" => libc::EDESTADDRREQ,
        b"EMSGSIZE" => libc::EMSGSIZE,
        b"EPROTOTYPE" => libc::EPROTOTYPE,
        b"ENOPROTOOPT" => libc::ENOPROTOOPT,
        b"EPROTONOSUPPORT" => libc::EPROTONOSUPPORT,
        b"EOPNOTSUPP" => libc::EOPNOTSUPP,
        b"ENOTSUP" => libc::ENOTSUP,
        b"EAFNOSUPPORT" => libc::EAFNOSUPPORT,
        b"EADDRINUSE" => libc::EADDRINUSE,
        b"EADDRNOTAVAIL" => libc::EADDRNOTAVAIL,
        b"ENETDOWN" => libc::ENETDOWN,
        b"ENETUNREACH" => libc::ENETUNREACH,
        b"ENETRESET" => libc::ENETRESET,
        b"ECONNABORTED" => libc::ECONNABORTED,
        b"ECONNRESET" => libc::ECONNRESET,
        b"ENOBUFS" => libc::ENOBUFS,
        b"EISCONN" => libc::EISCONN,
        b"ENOTCONN" => libc::ENOTCONN,
        b"ESHUTDOWN" => libc::ESHUTDOWN,
        b"ETIMEDOUT" => libc::ETIMEDOUT,
        b"ECONNREFUSED" => libc::ECONNREFUSED,
        b"EHOSTUNREACH" => libc::EHOSTUNREACH,
        b"EALREADY" => libc::EALREADY,
        b"EINPROGRESS" => libc::EINPROGRESS,
        b"ESTALE" => libc::ESTALE,
        b"EDQUOT" => libc::EDQUOT,
        b"ECANCELED" => libc::ECANCELED,
        b"EOWNERDEAD" => libc::EOWNERDEAD,
        b"ENOTRECOVERABLE" => libc::ENOTRECOVERABLE,
        _ => return None,
    })
}
