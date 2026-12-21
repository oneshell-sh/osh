//! Unix TCP and Unix-domain stream socket implementation for [`UnixWorld`].

use std::ffi::OsStr;
use std::mem;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::IntoRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

use osh_core::{Fd, NulFreeBytes, SmallBytes};

use super::UnixWorld;
use crate::types::{NetOps, SysError, TcpEndpointInfo};

const LISTEN_MIN_FD: libc::c_int = 10;

fn clear_cloexec(fd: libc::c_int) -> Result<(), SysError> {
    // SAFETY: `fd` is a valid open descriptor owned by this call.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(SysError::last_os_error("fcntl(F_GETFD)"));
    }
    let next = flags & !libc::FD_CLOEXEC;
    // SAFETY: `fd` is open and `next` is a valid descriptor flag bitmask.
    if next != flags && unsafe { libc::fcntl(fd, libc::F_SETFD, next) } < 0 {
        return Err(SysError::last_os_error("fcntl(F_SETFD)"));
    }
    Ok(())
}

fn place_socket_fd(
    raw_fd: libc::c_int,
    target_fd: Option<Fd>,
    min_fd: Option<libc::c_int>,
) -> Result<Fd, SysError> {
    let final_raw = if let Some(target) = target_fd {
        let tgt = target.as_raw();
        if raw_fd != tgt {
            // SAFETY: `raw_fd` is valid and `tgt` is a caller-chosen FD number.
            if unsafe { libc::dup2(raw_fd, tgt) } < 0 {
                let err = SysError::last_os_error("dup2");
                // SAFETY: `raw_fd` is closed on error.
                unsafe {
                    let _ = libc::close(raw_fd);
                }
                return Err(err);
            }
            // SAFETY: `raw_fd` was duplicated onto `tgt` and is no longer needed.
            unsafe {
                let _ = libc::close(raw_fd);
            }
        }
        tgt
    } else if let Some(min) = min_fd {
        // SAFETY: `raw_fd` is valid and `min >= 0`.
        let moved = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD, min) };
        if moved < 0 {
            let err = SysError::last_os_error("fcntl(F_DUPFD)");
            // SAFETY: `raw_fd` is closed on error.
            unsafe {
                let _ = libc::close(raw_fd);
            }
            return Err(err);
        }
        // SAFETY: `raw_fd` was duplicated onto `moved` and is no longer needed.
        unsafe {
            let _ = libc::close(raw_fd);
        }
        moved
    } else {
        raw_fd
    };
    if let Err(err) = clear_cloexec(final_raw) {
        // SAFETY: `final_raw` is closed on error.
        unsafe {
            let _ = libc::close(final_raw);
        }
        return Err(err);
    }
    Fd::new(final_raw).map_err(|_| SysError::new(libc::EBADF, "socket"))
}

fn poll_accept_ready(listen_fd: Fd, timeout_ms: Option<i32>) -> Result<(), SysError> {
    let Some(ms) = timeout_ms else {
        return Ok(());
    };
    let mut pfd = libc::pollfd {
        fd: listen_fd.as_raw(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid writable `libc::pollfd`.
    let rc = unsafe { libc::poll(&mut pfd, 1, ms as libc::c_int) };
    if rc < 0 {
        return Err(SysError::last_os_error("poll"));
    }
    if rc == 0 {
        return Err(SysError::new(libc::EAGAIN, "accept"));
    }
    Ok(())
}

fn sockaddr_to_ip_port(storage: &libc::sockaddr_storage) -> (SmallBytes, u16) {
    match i32::from(storage.ss_family) {
        libc::AF_INET => {
            // SAFETY: `ss_family == AF_INET`, so `storage` holds a `libc::sockaddr_in`.
            let sin = unsafe { &*(std::ptr::from_ref(storage).cast::<libc::sockaddr_in>()) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            let port = u16::from_be(sin.sin_port);
            (SmallBytes::from(ip.to_string()), port)
        }
        libc::AF_INET6 => {
            // SAFETY: `ss_family == AF_INET6`, so `storage` holds a `libc::sockaddr_in6`.
            let sin6 = unsafe { &*(std::ptr::from_ref(storage).cast::<libc::sockaddr_in6>()) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            let port = u16::from_be(sin6.sin6_port);
            (SmallBytes::from(ip.to_string()), port)
        }
        _ => (SmallBytes::from("0.0.0.0"), 0),
    }
}

fn query_tcp_info(raw_fd: libc::c_int, with_peer: bool) -> TcpEndpointInfo {
    let mut local_ip = SmallBytes::from("0.0.0.0");
    let mut local_port = 0u16;
    let mut remote_ip = SmallBytes::from("0.0.0.0");
    let mut remote_port = 0u16;

    // SAFETY: `sockaddr_storage` is plain bytes initialized by `getsockname`.
    let mut local: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut local_len = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `local` and `local_len` are valid writable buffers.
    if unsafe {
        libc::getsockname(
            raw_fd,
            std::ptr::from_mut(&mut local).cast::<libc::sockaddr>(),
            &mut local_len,
        )
    } == 0
    {
        (local_ip, local_port) = sockaddr_to_ip_port(&local);
    }
    if with_peer {
        // SAFETY: `sockaddr_storage` is plain bytes initialized by `getpeername`.
        let mut peer: libc::sockaddr_storage = unsafe { mem::zeroed() };
        let mut peer_len = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: `peer` and `peer_len` are valid writable buffers.
        if unsafe {
            libc::getpeername(
                raw_fd,
                std::ptr::from_mut(&mut peer).cast::<libc::sockaddr>(),
                &mut peer_len,
            )
        } == 0
        {
            (remote_ip, remote_port) = sockaddr_to_ip_port(&peer);
        }
    }
    TcpEndpointInfo {
        local_ip,
        local_port,
        remote_ip,
        remote_port,
    }
}

fn addr_info(local: Option<SocketAddr>, remote: Option<SocketAddr>) -> TcpEndpointInfo {
    let (local_ip, local_port) = local.map_or_else(
        || (SmallBytes::from("0.0.0.0"), 0),
        |a| (SmallBytes::from(a.ip().to_string()), a.port()),
    );
    let (remote_ip, remote_port) = remote.map_or_else(
        || (SmallBytes::from("0.0.0.0"), 0),
        |a| (SmallBytes::from(a.ip().to_string()), a.port()),
    );
    TcpEndpointInfo {
        local_ip,
        local_port,
        remote_ip,
        remote_port,
    }
}

impl NetOps for UnixWorld {
    fn tcp_connect(
        &mut self,
        host: &str,
        port: u16,
        target_fd: Option<Fd>,
        timeout_ms: Option<i32>,
    ) -> Result<(Fd, TcpEndpointInfo), SysError> {
        let addrs: Vec<SocketAddr> = (host, port)
            .to_socket_addrs()
            .map_err(|e| SysError::from_io(e, "getaddrinfo"))?
            .collect();
        if addrs.is_empty() {
            return Err(SysError::new(libc::EHOSTUNREACH, "connect"));
        }
        let mut last_err = None;
        let mut connected = None;
        for addr in addrs {
            let res = match timeout_ms {
                Some(ms) if ms >= 0 => {
                    TcpStream::connect_timeout(&addr, Duration::from_millis(ms as u64))
                }
                _ => TcpStream::connect(addr),
            };
            match res {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let stream = connected.ok_or_else(|| {
            last_err.map_or_else(
                || SysError::new(libc::ECONNREFUSED, "connect"),
                |e| SysError::from_io(e, "connect"),
            )
        })?;
        let info = addr_info(stream.local_addr().ok(), stream.peer_addr().ok());
        let raw_fd = stream.into_raw_fd();
        let fd = place_socket_fd(raw_fd, target_fd, None)?;
        Ok((fd, info))
    }

    fn tcp_listen(
        &mut self,
        port: u16,
        target_fd: Option<Fd>,
    ) -> Result<(Fd, TcpEndpointInfo), SysError> {
        // SAFETY: Creating an IPv4 TCP socket with standard POSIX constants.
        let raw_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return Err(SysError::last_os_error("socket"));
        }
        let optval: libc::c_int = 1;
        // SAFETY: `optval` is a valid `c_int` for `SO_REUSEADDR`.
        unsafe {
            let _ = libc::setsockopt(
                raw_fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                std::ptr::from_ref(&optval).cast(),
                mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        // SAFETY: `libc::sockaddr_in` is a plain C struct; zero-init fills `sin_zero` and BSD `sin_len`.
        let mut sin: libc::sockaddr_in = unsafe { mem::zeroed() };
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        {
            sin.sin_len = mem::size_of::<libc::sockaddr_in>() as u8;
        }
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = port.to_be();
        sin.sin_addr = libc::in_addr {
            s_addr: u32::from(Ipv4Addr::UNSPECIFIED).to_be(),
        };
        // SAFETY: `sin` is a properly initialized `sockaddr_in`.
        let bound = unsafe {
            libc::bind(
                raw_fd,
                std::ptr::from_ref(&sin).cast::<libc::sockaddr>(),
                mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if bound < 0 {
            let err = SysError::last_os_error("bind");
            // SAFETY: `raw_fd` is closed on error.
            unsafe {
                let _ = libc::close(raw_fd);
            }
            return Err(err);
        }
        // SAFETY: `raw_fd` is a bound TCP socket.
        if unsafe { libc::listen(raw_fd, 16) } < 0 {
            let err = SysError::last_os_error("listen");
            // SAFETY: `raw_fd` is closed on error.
            unsafe {
                let _ = libc::close(raw_fd);
            }
            return Err(err);
        }
        let info = query_tcp_info(raw_fd, false);
        let fd = place_socket_fd(raw_fd, target_fd, Some(LISTEN_MIN_FD))?;
        Ok((fd, info))
    }

    fn tcp_accept(
        &mut self,
        listen_fd: Fd,
        target_fd: Option<Fd>,
        timeout_ms: Option<i32>,
    ) -> Result<(Fd, TcpEndpointInfo), SysError> {
        poll_accept_ready(listen_fd, timeout_ms)?;
        // SAFETY: `sockaddr_storage` is plain bytes initialized by `accept`.
        let mut peer: libc::sockaddr_storage = unsafe { mem::zeroed() };
        let mut peer_len = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: `listen_fd` is a caller-supplied listening FD; `peer` is writable.
        let conn = unsafe {
            libc::accept(
                listen_fd.as_raw(),
                std::ptr::from_mut(&mut peer).cast::<libc::sockaddr>(),
                &mut peer_len,
            )
        };
        if conn < 0 {
            return Err(SysError::last_os_error("accept"));
        }
        let info = query_tcp_info(conn, true);
        let fd = place_socket_fd(conn, target_fd, None)?;
        Ok((fd, info))
    }

    fn unix_connect(&mut self, path: &NulFreeBytes, target_fd: Option<Fd>) -> Result<Fd, SysError> {
        let p = Path::new(OsStr::from_bytes(path.as_bytes()));
        let stream = UnixStream::connect(p).map_err(|e| SysError::from_io(e, "connect"))?;
        place_socket_fd(stream.into_raw_fd(), target_fd, None)
    }

    fn unix_listen(&mut self, path: &NulFreeBytes, target_fd: Option<Fd>) -> Result<Fd, SysError> {
        let p = Path::new(OsStr::from_bytes(path.as_bytes()));
        let listener = UnixListener::bind(p).map_err(|e| SysError::from_io(e, "bind"))?;
        place_socket_fd(listener.into_raw_fd(), target_fd, Some(LISTEN_MIN_FD))
    }

    fn unix_accept(
        &mut self,
        listen_fd: Fd,
        target_fd: Option<Fd>,
        timeout_ms: Option<i32>,
    ) -> Result<Fd, SysError> {
        poll_accept_ready(listen_fd, timeout_ms)?;
        // SAFETY: `accept` with null peer buffers accepts a Unix stream connection safely.
        let conn = unsafe {
            libc::accept(
                listen_fd.as_raw(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if conn < 0 {
            return Err(SysError::last_os_error("accept"));
        }
        place_socket_fd(conn, target_fd, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_listen_connect_accept_roundtrip() {
        let mut world = UnixWorld::new();
        let (lfd, linfo) = world.tcp_listen(0, None).expect("tcp_listen");
        assert!(linfo.local_port > 0);
        let (cfd, _) = world
            .tcp_connect("127.0.0.1", linfo.local_port, None, Some(2000))
            .expect("tcp_connect");
        let (afd, ainfo) = world.tcp_accept(lfd, None, Some(2000)).expect("tcp_accept");
        assert_eq!(ainfo.local_port, linfo.local_port);
        assert_eq!(
            Ipv4Addr::LOCALHOST.to_string(),
            String::from_utf8_lossy(ainfo.remote_ip.as_bytes())
        );
        use crate::FdIo;
        world.write_fd(cfd, b"ping\n").expect("write");
        let mut buf = [0u8; 16];
        let n = world.read_fd(afd, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"ping\n");
        let _ = world.close_fd(cfd);
        let _ = world.close_fd(afd);
        let _ = world.close_fd(lfd);
    }
}
