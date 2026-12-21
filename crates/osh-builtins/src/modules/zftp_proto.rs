//! RFC 959 FTP control and data channel helpers for `zsh/zftp`.

use osh_core::{Fd, SmallBytes};
use osh_sys::OsWorld;

use crate::util::write_all_fd;

pub(super) struct FtpReply {
    pub code: u16,
    pub text: SmallBytes,
}

fn read_line<W: OsWorld>(world: &mut W, fd: Fd) -> Result<Option<String>, ()> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => {
                if line.is_empty() {
                    return Ok(None);
                }
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if byte[0] != b'\r' {
                    line.push(byte[0]);
                }
            }
            Err(e) if e.is_interrupted() => {}
            Err(_) => return Err(()),
        }
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

/// Reads a single-line or multi-line FTP reply from `fd`.
pub(super) fn read_reply<W: OsWorld>(world: &mut W, fd: Fd) -> Result<FtpReply, ()> {
    let Some(first) = read_line(world, fd)? else {
        return Err(());
    };
    let code = first
        .get(..3)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let is_multi = first.len() >= 4 && first.as_bytes()[3] == b'-';
    if !is_multi {
        let text = first.get(4..).unwrap_or(&first);
        return Ok(FtpReply {
            code,
            text: SmallBytes::from(text),
        });
    }
    let end_prefix = format!("{code:03} ");
    let mut last_text = first.get(4..).unwrap_or(&first).to_owned();
    while let Some(line) = read_line(world, fd)? {
        if line.starts_with(&end_prefix) {
            last_text = line.get(4..).unwrap_or(&line).to_owned();
            break;
        }
        last_text = line;
    }
    Ok(FtpReply {
        code,
        text: SmallBytes::from(last_text),
    })
}

/// Sends an FTP command terminated with CRLF and reads its reply.
pub(super) fn send_cmd<W: OsWorld>(world: &mut W, fd: Fd, cmd: &str) -> Result<FtpReply, ()> {
    let mut wire = Vec::with_capacity(cmd.len() + 2);
    wire.extend_from_slice(cmd.as_bytes());
    wire.extend_from_slice(b"\r\n");
    write_all_fd(world, fd, &wire).map_err(|_| ())?;
    read_reply(world, fd)
}

/// Parses `(h1,h2,h3,h4,p1,p2)` from a `227 Entering Passive Mode (...)` reply.
pub(super) fn parse_pasv_reply(text: &str) -> Option<(String, u16)> {
    let start = text.find('(')?;
    let end = text[start + 1..].find(')')? + start + 1;
    let parts: Vec<u16> = text[start + 1..end]
        .split(',')
        .filter_map(|p| p.trim().parse::<u16>().ok())
        .collect();
    if parts.len() != 6 || parts.iter().any(|&v| v > 255) {
        return None;
    }
    let host = format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3]);
    let port = (parts[4] << 8) | parts[5];
    (port > 0).then_some((host, port))
}

/// Parses `(|||port|)` from a `229 Entering Extended Passive Mode (...)` reply.
pub(super) fn parse_epsv_reply(text: &str) -> Option<u16> {
    let start = text.find('(')?;
    let end = text[start + 1..].find(')')? + start + 1;
    let inner = &text[start + 1..end];
    let mut chars = inner.chars();
    let delim = chars.next()?;
    let parts: Vec<&str> = inner.split(delim).collect();
    if parts.len() < 4 {
        return None;
    }
    parts[3].trim().parse::<u16>().ok().filter(|&p| p > 0)
}

/// Opens a passive (`PASV`/`EPSV`) data connection to the server.
pub(super) fn open_passive_data<W: OsWorld>(
    world: &mut W,
    ctrl_fd: Fd,
    host: &str,
) -> Result<(Fd, FtpReply), String> {
    let pasv = send_cmd(world, ctrl_fd, "PASV").map_err(|()| "PASV send failed".to_owned())?;
    if (200..300).contains(&pasv.code)
        && let Some((ip, port)) = parse_pasv_reply(&String::from_utf8_lossy(pasv.text.as_bytes()))
    {
        let (dfd, _) = world
            .tcp_connect(&ip, port, None, Some(10_000))
            .map_err(|e| e.to_io_error().to_string())?;
        return Ok((dfd, pasv));
    }
    let epsv = send_cmd(world, ctrl_fd, "EPSV").map_err(|()| "EPSV send failed".to_owned())?;
    if (200..300).contains(&epsv.code)
        && let Some(port) = parse_epsv_reply(&String::from_utf8_lossy(epsv.text.as_bytes()))
    {
        let (dfd, _) = world
            .tcp_connect(host, port, None, Some(10_000))
            .map_err(|e| e.to_io_error().to_string())?;
        return Ok((dfd, epsv));
    }
    Err("could not open passive data connection".to_owned())
}

/// Copies all bytes from `src` to `dst`, returning the byte count transferred.
pub(super) fn copy_stream<W: OsWorld>(world: &mut W, src: Fd, dst: Fd) -> Result<u64, ()> {
    let mut buf = [0u8; 8192];
    let mut total = 0u64;
    loop {
        match world.read_fd(src, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                write_all_fd(world, dst, &buf[..n]).map_err(|_| ())?;
                total = total.saturating_add(n as u64);
            }
            Err(e) if e.is_interrupted() => {}
            Err(_) => return Err(()),
        }
    }
    Ok(total)
}

/// Extracts quoted directory path from a `257 "..."` `PWD` reply.
pub(super) fn parse_pwd_reply(text: &str) -> SmallBytes {
    if let Some(start) = text.find('"') {
        let rest = &text[start + 1..];
        if let Some(end) = rest.find('"') {
            return SmallBytes::from(&rest[..end]);
        }
    }
    SmallBytes::from(text.trim())
}
