//! Zsh `zsh/zftp` module builtin (`zftp`).

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, VarFlags, ZftpSessionData};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use super::zftp_proto::{
    FtpReply, copy_stream, open_passive_data, parse_pwd_reply, read_reply, send_cmd,
};
use crate::util::{write_all_fd, write_builtin_stderr};

fn set_scalar(state: &mut ShellState, name: &str, val: SmallBytes) {
    let sym = state.intern_str(name);
    let policy = state.core.options;
    let _ = state
        .core
        .scopes
        .set_var(sym, Value::Scalar(val), AssignScope::Global, &policy);
}

fn set_readonly_scalar(state: &mut ShellState, name: &str, val: SmallBytes) {
    let sym = state.intern_str(name);
    state.core.scopes.set_slot_raw(
        osh_state::GLOBAL_FRAME_IDX,
        sym,
        Some(Value::Scalar(val)),
        VarFlags::READONLY,
    );
}

/// Initializes default `ZFTP_*` parameters when `zsh/zftp` is loaded.
pub(crate) fn init_zftp_params(state: &mut ShellState) {
    let zp = state.session.zftp.get_or_insert_with(Default::default);
    let cur = zp.current.clone();
    set_scalar(state, "ZFTP_VERBOSE", SmallBytes::from("450"));
    let tmout_sym = state.intern_str("ZFTP_TMOUT");
    if state.core.scopes.get(tmout_sym).is_none() {
        let policy = state.core.options;
        let _ =
            state
                .core
                .scopes
                .set_var(tmout_sym, Value::Integer(60), AssignScope::Global, &policy);
    }
    set_scalar(state, "ZFTP_PREFS", SmallBytes::from("PS"));
    set_readonly_scalar(state, "ZFTP_SESSION", cur);
    sync_zftp_vars(state);
}

/// Closes any open `zftp` control descriptors when `zsh/zftp` is unloaded.
pub(crate) fn cleanup_zftp_on_unload<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    if let Some(zp) = state.session.zftp.take() {
        for sess in zp.sessions.values() {
            if let Some(raw) = sess.control_fd
                && let Ok(fd) = Fd::new(raw)
            {
                let _ = world.close_fd(fd);
            }
        }
    }
}

fn sync_zftp_vars(state: &mut ShellState) {
    let Some(zp) = state.session.zftp.as_deref() else {
        return;
    };
    let cur_name = zp.current.clone();
    let sess = zp.current_session().cloned().unwrap_or_default();
    set_readonly_scalar(state, "ZFTP_SESSION", cur_name);
    let connected = sess.control_fd.is_some();
    if connected {
        set_scalar(state, "ZFTP_HOST", sess.host);
        set_scalar(state, "ZFTP_IP", sess.ip);
        set_scalar(state, "ZFTP_USER", sess.user);
        set_scalar(state, "ZFTP_ACCOUNT", sess.account);
        set_scalar(state, "ZFTP_PWD", sess.pwd);
        set_scalar(
            state,
            "ZFTP_TYPE",
            SmallBytes::from_slice(&[sess.transfer_type]),
        );
        set_scalar(state, "ZFTP_MODE", SmallBytes::from_slice(&[sess.mode]));
        set_scalar(state, "ZFTP_SYSTEM", sess.system);
        set_scalar(state, "ZFTP_SIZE", sess.size);
        set_scalar(
            state,
            "ZFTP_CODE",
            SmallBytes::from(format!("{:03}", sess.last_code)),
        );
        set_scalar(state, "ZFTP_REPLY", sess.last_reply);
        set_scalar(
            state,
            "ZFTP_COUNT",
            SmallBytes::from(sess.count.to_string()),
        );
    } else {
        for name in [
            "ZFTP_HOST",
            "ZFTP_IP",
            "ZFTP_USER",
            "ZFTP_ACCOUNT",
            "ZFTP_PWD",
            "ZFTP_TYPE",
            "ZFTP_MODE",
            "ZFTP_SYSTEM",
            "ZFTP_SIZE",
            "ZFTP_CODE",
            "ZFTP_REPLY",
            "ZFTP_COUNT",
        ] {
            set_scalar(state, name, SmallBytes::empty());
        }
    }
}

fn record_reply(state: &mut ShellState, reply: &FtpReply) {
    if let Some(zp) = state.session.zftp.as_mut() {
        let sess = zp.current_session_mut();
        sess.last_code = reply.code;
        sess.last_reply = reply.text.clone();
    }
    sync_zftp_vars(state);
}

fn active_ctrl_fd(state: &ShellState) -> Option<(Fd, String)> {
    let sess = state.session.zftp.as_deref()?.current_session()?;
    let fd = Fd::new(sess.control_fd?).ok()?;
    Some((
        fd,
        String::from_utf8_lossy(sess.host.as_bytes()).into_owned(),
    ))
}

fn require_connected<W: OsWorld>(
    cmd: &str,
    state: &ShellState,
    world: &mut W,
) -> Option<(Fd, String)> {
    match active_ctrl_fd(state) {
        Some(pair) => Some(pair),
        None => {
            write_builtin_stderr(state, world, cmd, "not connected.");
            None
        }
    }
}

fn do_login<W: OsWorld>(
    ctrl_fd: Fd,
    user: &str,
    pass: &str,
    acct: Option<&str>,
    state: &mut ShellState,
    world: &mut W,
) -> ExitStatus {
    let Ok(r) = send_cmd(world, ctrl_fd, &format!("USER {user}")) else {
        write_builtin_stderr(state, world, "zftp login", "send failed");
        return ExitStatus::FAILURE;
    };
    record_reply(state, &r);
    if (300..400).contains(&r.code) {
        let Ok(pr) = send_cmd(world, ctrl_fd, &format!("PASS {pass}")) else {
            return ExitStatus::FAILURE;
        };
        record_reply(state, &pr);
        if (300..400).contains(&pr.code)
            && let Some(a) = acct
        {
            let Ok(ar) = send_cmd(world, ctrl_fd, &format!("ACCT {a}")) else {
                return ExitStatus::FAILURE;
            };
            record_reply(state, &ar);
            if !(200..300).contains(&ar.code) {
                return ExitStatus::FAILURE;
            }
        } else if !(200..300).contains(&pr.code) {
            return ExitStatus::FAILURE;
        }
    } else if !(200..300).contains(&r.code) {
        return ExitStatus::FAILURE;
    }
    if let Some(zp) = state.session.zftp.as_mut() {
        let s = zp.current_session_mut();
        s.user = SmallBytes::from(user);
        s.password = SmallBytes::from(pass);
        if let Some(a) = acct {
            s.account = SmallBytes::from(a);
        }
    }
    if let Ok(sr) = send_cmd(world, ctrl_fd, "SYST")
        && (200..300).contains(&sr.code)
        && let Some(zp) = state.session.zftp.as_mut()
    {
        zp.current_session_mut().system = sr.text;
    }
    if let Ok(pr) = send_cmd(world, ctrl_fd, "PWD")
        && (200..300).contains(&pr.code)
        && let Some(zp) = state.session.zftp.as_mut()
    {
        zp.current_session_mut().pwd =
            parse_pwd_reply(&String::from_utf8_lossy(pr.text.as_bytes()));
    }
    sync_zftp_vars(state);
    ExitStatus::SUCCESS
}

/// `zftp subcommand [args...]`
pub(crate) fn builtin_zftp<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.session.zftp.is_none() {
        init_zftp_params(state);
    }
    let Some(sub_sb) = args.first() else {
        write_builtin_stderr(state, world, "zftp", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let sub = sub_sb.as_bytes();
    let rest = &args[1..];

    match sub {
        b"session" => {
            if let Some(name) = rest.first() {
                let zp = state.session.zftp.get_or_insert_with(Default::default);
                zp.current = name.clone();
                zp.sessions.entry(name.clone()).or_default();
                sync_zftp_vars(state);
            } else {
                let cur = state
                    .session
                    .zftp
                    .as_deref()
                    .map_or_else(|| SmallBytes::from("default"), |z| z.current.clone());
                let mut out = cur.as_bytes().to_vec();
                out.push(b'\n');
                write_all_fd(world, Fd::STDOUT, &out)?;
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"rmsession" => {
            if let Some(zp) = state.session.zftp.as_mut() {
                let target = rest.first().cloned().unwrap_or_else(|| zp.current.clone());
                if let Some(removed) = zp.sessions.remove(&target)
                    && let Some(raw) = removed.control_fd
                    && let Ok(fd) = Fd::new(raw)
                {
                    let _ = world.close_fd(fd);
                }
                if zp.current == target {
                    zp.current = SmallBytes::from("default");
                    zp.sessions.entry(zp.current.clone()).or_default();
                }
            }
            sync_zftp_vars(state);
            Ok(ExitStatus::SUCCESS)
        }
        b"params" => {
            if rest.is_empty() {
                let params = state
                    .session
                    .zftp
                    .as_deref()
                    .and_then(osh_state::ZftpState::current_session)
                    .map(|s| s.params.clone())
                    .unwrap_or_default();
                let mut out = Vec::new();
                for (i, p) in params.iter().enumerate() {
                    if i == 2 {
                        out.extend_from_slice(b"****\n");
                    } else {
                        out.extend_from_slice(p.as_bytes());
                        out.push(b'\n');
                    }
                }
                write_all_fd(world, Fd::STDOUT, &out)?;
            } else if rest.len() == 1 && rest[0].as_bytes() == b"-" {
                if let Some(zp) = state.session.zftp.as_mut() {
                    zp.current_session_mut().params.clear();
                }
            } else if let Some(zp) = state.session.zftp.as_mut() {
                zp.current_session_mut().params = rest.to_vec();
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"test" => {
            let Some((ctrl_fd, _)) = active_ctrl_fd(state) else {
                return Ok(ExitStatus::FAILURE);
            };
            match send_cmd(world, ctrl_fd, "NOOP") {
                Ok(r) => {
                    record_reply(state, &r);
                    Ok(if (200..400).contains(&r.code) {
                        ExitStatus::SUCCESS
                    } else {
                        ExitStatus::FAILURE
                    })
                }
                Err(()) => Ok(ExitStatus::FAILURE),
            }
        }
        b"open" => {
            let saved = state
                .session
                .zftp
                .as_deref()
                .and_then(osh_state::ZftpState::current_session)
                .map(|s| s.params.clone())
                .unwrap_or_default();
            let args_vec = if rest.is_empty() {
                saved
            } else {
                rest.to_vec()
            };
            let Some(host_sb) = args_vec.first() else {
                write_builtin_stderr(state, world, "zftp open", "not enough arguments");
                return Ok(ExitStatus::FAILURE);
            };
            let host_str = String::from_utf8_lossy(host_sb.as_bytes()).into_owned();
            let (host, port) = if let Some((h, p_s)) = host_str.rsplit_once(':') {
                let p = p_s.parse::<u16>().unwrap_or(21);
                (h.to_owned(), p)
            } else {
                (host_str, 21u16)
            };
            let (ctrl_fd, info) = match world.tcp_connect(&host, port, None, Some(10_000)) {
                Ok(v) => v,
                Err(err) => {
                    write_builtin_stderr(
                        state,
                        world,
                        "zftp open",
                        &format!("connect failed: {}", err.to_io_error()),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            };
            let Ok(banner) = read_reply(world, ctrl_fd) else {
                let _ = world.close_fd(ctrl_fd);
                write_builtin_stderr(state, world, "zftp open", "failed to read server banner");
                return Ok(ExitStatus::FAILURE);
            };
            if let Some(zp) = state.session.zftp.as_mut() {
                let s = zp.current_session_mut();
                if let Some(old) = s.control_fd.take()
                    && let Ok(old_fd) = Fd::new(old)
                {
                    let _ = world.close_fd(old_fd);
                }
                *s = ZftpSessionData {
                    control_fd: Some(ctrl_fd.as_raw()),
                    host: SmallBytes::from(host),
                    ip: info.remote_ip,
                    port,
                    last_code: banner.code,
                    last_reply: banner.text,
                    params: s.params.clone(),
                    ..ZftpSessionData::default()
                };
            }
            sync_zftp_vars(state);
            if args_vec.len() >= 2 {
                let user = String::from_utf8_lossy(args_vec[1].as_bytes()).into_owned();
                let pass = args_vec.get(2).map_or_else(String::new, |p| {
                    String::from_utf8_lossy(p.as_bytes()).into_owned()
                });
                let acct = args_vec
                    .get(3)
                    .map(|a| String::from_utf8_lossy(a.as_bytes()).into_owned());
                return Ok(do_login(
                    ctrl_fd,
                    &user,
                    &pass,
                    acct.as_deref(),
                    state,
                    world,
                ));
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"login" | b"user" => {
            let Some((ctrl_fd, _)) = require_connected("zftp login", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let user = rest.first().map_or("anonymous", |u| {
                std::str::from_utf8(u.as_bytes()).unwrap_or("anonymous")
            });
            let pass = rest
                .get(1)
                .map_or("", |p| std::str::from_utf8(p.as_bytes()).unwrap_or(""));
            let acct = rest
                .get(2)
                .and_then(|a| std::str::from_utf8(a.as_bytes()).ok());
            Ok(do_login(ctrl_fd, user, pass, acct, state, world))
        }
        b"close" | b"zfclose" => {
            let Some((ctrl_fd, _)) = require_connected("zftp close", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let _ = send_cmd(world, ctrl_fd, "QUIT");
            let _ = world.close_fd(ctrl_fd);
            if let Some(zp) = state.session.zftp.as_mut() {
                zp.current_session_mut().control_fd = None;
            }
            sync_zftp_vars(state);
            Ok(ExitStatus::SUCCESS)
        }
        b"cd" => {
            let Some((ctrl_fd, _)) = require_connected("zftp cd", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let dir = rest.first().map_or_else(
                || "/".to_owned(),
                |d| String::from_utf8_lossy(d.as_bytes()).into_owned(),
            );
            let Ok(r) = send_cmd(world, ctrl_fd, &format!("CWD {dir}")) else {
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r);
            if !(200..300).contains(&r.code) {
                return Ok(ExitStatus::FAILURE);
            }
            if let Ok(pr) = send_cmd(world, ctrl_fd, "PWD")
                && (200..300).contains(&pr.code)
                && let Some(zp) = state.session.zftp.as_mut()
            {
                zp.current_session_mut().pwd =
                    parse_pwd_reply(&String::from_utf8_lossy(pr.text.as_bytes()));
                sync_zftp_vars(state);
            }
            Ok(ExitStatus::SUCCESS)
        }
        b"cdup" => {
            let Some((ctrl_fd, _)) = require_connected("zftp cdup", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Ok(r) = send_cmd(world, ctrl_fd, "CDUP") else {
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r);
            Ok(if (200..300).contains(&r.code) {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            })
        }
        b"type" | b"ascii" | b"binary" => {
            let Some((ctrl_fd, _)) = require_connected("zftp type", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let t = match sub {
                b"ascii" => b'A',
                b"binary" => b'I',
                _ => match rest.first().and_then(|s| s.as_bytes().first().copied()) {
                    Some(b'A' | b'a') => b'A',
                    Some(b'I' | b'i' | b'B' | b'b') => b'I',
                    None => {
                        let cur = state
                            .session
                            .zftp
                            .as_deref()
                            .and_then(osh_state::ZftpState::current_session)
                            .map_or(b'A', |s| s.transfer_type);
                        write_all_fd(world, Fd::STDOUT, &[cur, b'\n'])?;
                        return Ok(ExitStatus::SUCCESS);
                    }
                    _ => return Ok(ExitStatus::FAILURE),
                },
            };
            let Ok(r) = send_cmd(world, ctrl_fd, &format!("TYPE {}", char::from(t))) else {
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r);
            if (200..300).contains(&r.code)
                && let Some(zp) = state.session.zftp.as_mut()
            {
                zp.current_session_mut().transfer_type = t;
                sync_zftp_vars(state);
                return Ok(ExitStatus::SUCCESS);
            }
            Ok(ExitStatus::FAILURE)
        }
        b"dir" | b"ls" | b"get" | b"getat" => {
            let Some((ctrl_fd, host)) = require_connected("zftp", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let (dfd, _) = match open_passive_data(world, ctrl_fd, &host) {
                Ok(v) => v,
                Err(msg) => {
                    write_builtin_stderr(state, world, "zftp", &msg);
                    return Ok(ExitStatus::FAILURE);
                }
            };
            let cmd = match (sub, rest.first()) {
                (b"dir", Some(arg)) => format!("LIST {}", String::from_utf8_lossy(arg.as_bytes())),
                (b"dir", None) => "LIST".to_owned(),
                (b"ls", Some(arg)) => format!("NLST {}", String::from_utf8_lossy(arg.as_bytes())),
                (b"ls", None) => "NLST".to_owned(),
                (_, Some(arg)) => format!("RETR {}", String::from_utf8_lossy(arg.as_bytes())),
                (_, None) => {
                    let _ = world.close_fd(dfd);
                    write_builtin_stderr(state, world, "zftp get", "not enough arguments");
                    return Ok(ExitStatus::FAILURE);
                }
            };
            let Ok(r1) = send_cmd(world, ctrl_fd, &cmd) else {
                let _ = world.close_fd(dfd);
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r1);
            if !(100..200).contains(&r1.code) && !(200..300).contains(&r1.code) {
                let _ = world.close_fd(dfd);
                return Ok(ExitStatus::FAILURE);
            }
            let transferred = copy_stream(world, dfd, Fd::STDOUT);
            let _ = world.close_fd(dfd);
            if let Ok(r2) = read_reply(world, ctrl_fd) {
                record_reply(state, &r2);
            }
            match transferred {
                Ok(n) => {
                    if let Some(zp) = state.session.zftp.as_mut() {
                        zp.current_session_mut().count = n;
                        sync_zftp_vars(state);
                    }
                    Ok(ExitStatus::SUCCESS)
                }
                Err(()) => Ok(ExitStatus::FAILURE),
            }
        }
        b"put" | b"putat" | b"append" | b"appendat" => {
            let Some((ctrl_fd, host)) = require_connected("zftp", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let Some(remote) = rest.first() else {
                write_builtin_stderr(state, world, "zftp put", "not enough arguments");
                return Ok(ExitStatus::FAILURE);
            };
            let (dfd, _) = match open_passive_data(world, ctrl_fd, &host) {
                Ok(v) => v,
                Err(msg) => {
                    write_builtin_stderr(state, world, "zftp", &msg);
                    return Ok(ExitStatus::FAILURE);
                }
            };
            let verb = if sub.starts_with(b"append") {
                "APPE"
            } else {
                "STOR"
            };
            let Ok(r1) = send_cmd(
                world,
                ctrl_fd,
                &format!("{verb} {}", String::from_utf8_lossy(remote.as_bytes())),
            ) else {
                let _ = world.close_fd(dfd);
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r1);
            if !(100..200).contains(&r1.code) && !(200..300).contains(&r1.code) {
                let _ = world.close_fd(dfd);
                return Ok(ExitStatus::FAILURE);
            }
            let src_fd = if let Some(local) = rest.get(1) {
                let Ok(nfb) = NulFreeBytes::new(local.as_bytes().to_vec()) else {
                    let _ = world.close_fd(dfd);
                    return Ok(ExitStatus::FAILURE);
                };
                match world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) {
                    Ok(fd) => Some(fd),
                    Err(_) => {
                        let _ = world.close_fd(dfd);
                        return Ok(ExitStatus::FAILURE);
                    }
                }
            } else {
                None
            };
            let transferred = copy_stream(world, src_fd.unwrap_or(Fd::STDIN), dfd);
            if let Some(fd) = src_fd {
                let _ = world.close_fd(fd);
            }
            let _ = world.close_fd(dfd);
            if let Ok(r2) = read_reply(world, ctrl_fd) {
                record_reply(state, &r2);
            }
            match transferred {
                Ok(n) => {
                    if let Some(zp) = state.session.zftp.as_mut() {
                        zp.current_session_mut().count = n;
                        sync_zftp_vars(state);
                    }
                    Ok(ExitStatus::SUCCESS)
                }
                Err(()) => Ok(ExitStatus::FAILURE),
            }
        }
        b"mkdir" | b"rmdir" | b"delete" | b"size" | b"mtime" | b"quote" => {
            let Some((ctrl_fd, _)) = require_connected("zftp", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            let verb = match sub {
                b"mkdir" => "MKD",
                b"rmdir" => "RMD",
                b"delete" => "DELE",
                b"size" => "SIZE",
                b"mtime" => "MDTM",
                _ => "",
            };
            let joined = rest
                .iter()
                .map(|a| String::from_utf8_lossy(a.as_bytes()).into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            let cmd = if verb.is_empty() {
                joined
            } else {
                format!("{verb} {joined}")
            };
            let Ok(r) = send_cmd(world, ctrl_fd, &cmd) else {
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r);
            if (200..300).contains(&r.code) {
                if matches!(sub, b"size" | b"mtime") {
                    if sub == b"size"
                        && let Some(zp) = state.session.zftp.as_mut()
                    {
                        zp.current_session_mut().size = r.text.clone();
                        sync_zftp_vars(state);
                    }
                    let mut out = r.text.as_bytes().to_vec();
                    out.push(b'\n');
                    write_all_fd(world, Fd::STDOUT, &out)?;
                }
                Ok(ExitStatus::SUCCESS)
            } else {
                Ok(ExitStatus::FAILURE)
            }
        }
        b"rename" => {
            let Some((ctrl_fd, _)) = require_connected("zftp rename", state, world) else {
                return Ok(ExitStatus::FAILURE);
            };
            if rest.len() < 2 {
                write_builtin_stderr(state, world, "zftp rename", "not enough arguments");
                return Ok(ExitStatus::FAILURE);
            }
            let Ok(r1) = send_cmd(
                world,
                ctrl_fd,
                &format!("RNFR {}", String::from_utf8_lossy(rest[0].as_bytes())),
            ) else {
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r1);
            if !(300..400).contains(&r1.code) {
                return Ok(ExitStatus::FAILURE);
            }
            let Ok(r2) = send_cmd(
                world,
                ctrl_fd,
                &format!("RNTO {}", String::from_utf8_lossy(rest[1].as_bytes())),
            ) else {
                return Ok(ExitStatus::FAILURE);
            };
            record_reply(state, &r2);
            Ok(if (200..300).contains(&r2.code) {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            })
        }
        _ => {
            write_builtin_stderr(
                state,
                world,
                "zftp",
                &format!("subcommand {} not recognised", String::from_utf8_lossy(sub)),
            );
            Ok(ExitStatus::FAILURE)
        }
    }
}
