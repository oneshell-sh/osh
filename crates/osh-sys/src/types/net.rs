//! Platform-neutral network socket trait ([`NetOps`]) and endpoint metadata.

use osh_core::{Fd, NulFreeBytes, SmallBytes};

use super::SysError;

/// Local and remote endpoint metadata returned by TCP socket operations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TcpEndpointInfo {
    pub local_ip: SmallBytes,
    pub local_port: u16,
    pub remote_ip: SmallBytes,
    pub remote_port: u16,
}

/// TCP and Unix-domain stream socket operations behind [`super::OsWorld`].
pub trait NetOps {
    /// Connects a TCP stream socket to `(host, port)`, optionally placing it on `target_fd`.
    fn tcp_connect(
        &mut self,
        _host: &str,
        _port: u16,
        _target_fd: Option<Fd>,
        _timeout_ms: Option<i32>,
    ) -> Result<(Fd, TcpEndpointInfo), SysError> {
        Err(SysError::new(libc::ENOSYS, "tcp_connect"))
    }

    /// Creates a listening TCP socket bound to `0.0.0.0:port`.
    fn tcp_listen(
        &mut self,
        _port: u16,
        _target_fd: Option<Fd>,
    ) -> Result<(Fd, TcpEndpointInfo), SysError> {
        Err(SysError::new(libc::ENOSYS, "tcp_listen"))
    }

    /// Accepts an incoming TCP connection on `listen_fd`.
    fn tcp_accept(
        &mut self,
        _listen_fd: Fd,
        _target_fd: Option<Fd>,
        _timeout_ms: Option<i32>,
    ) -> Result<(Fd, TcpEndpointInfo), SysError> {
        Err(SysError::new(libc::ENOSYS, "tcp_accept"))
    }

    /// Connects a Unix-domain stream socket to `path`.
    fn unix_connect(
        &mut self,
        _path: &NulFreeBytes,
        _target_fd: Option<Fd>,
    ) -> Result<Fd, SysError> {
        Err(SysError::new(libc::ENOSYS, "unix_connect"))
    }

    /// Creates a listening Unix-domain stream socket bound to `path`.
    fn unix_listen(
        &mut self,
        _path: &NulFreeBytes,
        _target_fd: Option<Fd>,
    ) -> Result<Fd, SysError> {
        Err(SysError::new(libc::ENOSYS, "unix_listen"))
    }

    /// Accepts an incoming Unix-domain stream connection on `listen_fd`.
    fn unix_accept(
        &mut self,
        _listen_fd: Fd,
        _target_fd: Option<Fd>,
        _timeout_ms: Option<i32>,
    ) -> Result<Fd, SysError> {
        Err(SysError::new(libc::ENOSYS, "unix_accept"))
    }
}
