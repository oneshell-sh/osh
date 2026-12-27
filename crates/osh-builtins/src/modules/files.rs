//! `zsh/files` safe `std::fs` builtin wrappers:
//! `zf_rm`, `zf_mv`, `zf_mkdir`, `zf_rmdir`, `zf_ln`, `zf_chmod`, `zf_chown`, `zf_chgrp`,
//! and `zf_sync`.

use std::fs;
use std::path::Path;

use osh_core::{ExitStatus, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::exec_policy_fs::check_write_path;
use crate::flags::FlagParser;
use crate::util::write_builtin_stderr;

/// `zf_rm [-frRd] file...`
pub(crate) fn builtin_zf_rm<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut force = false;
    let mut recursive = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'f' => force = true,
            b'r' | b'R' => recursive = true,
            _ => {}
        }
    }
    let mut status = ExitStatus::SUCCESS;
    for arg in fp.rest() {
        if check_write_path(state, world, "zf_rm", arg.as_bytes()).is_err() {
            status = ExitStatus::FAILURE;
            continue;
        }
        let path_str = String::from_utf8_lossy(arg.as_bytes());
        let p = Path::new(path_str.as_ref());
        let res = if recursive && p.is_dir() && !p.is_symlink() {
            fs::remove_dir_all(p)
        } else if p.is_dir() && !p.is_symlink() {
            fs::remove_dir(p)
        } else {
            fs::remove_file(p)
        };
        if let Err(err) = res
            && !(force && err.kind() == std::io::ErrorKind::NotFound)
        {
            write_builtin_stderr(state, world, "zf_rm", &format!("{path_str}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_mv [-fi] src... dst`
pub(crate) fn builtin_zf_mv<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut fp = FlagParser::new(args);
    while fp.next_flag().is_some() {}
    let rest = fp.rest();
    if rest.len() < 2 {
        write_builtin_stderr(state, world, "zf_mv", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let dst_s = String::from_utf8_lossy(rest[rest.len() - 1].as_bytes());
    let dst_p = Path::new(dst_s.as_ref());
    let mut status = ExitStatus::SUCCESS;
    for src in &rest[..rest.len() - 1] {
        let src_s = String::from_utf8_lossy(src.as_bytes());
        let src_p = Path::new(src_s.as_ref());
        let target = if dst_p.is_dir() {
            match src_p.file_name() {
                Some(name) => dst_p.join(name),
                None => dst_p.to_path_buf(),
            }
        } else {
            dst_p.to_path_buf()
        };
        let target_s = target.to_string_lossy();
        if check_write_path(state, world, "zf_mv", src.as_bytes()).is_err()
            || check_write_path(state, world, "zf_mv", target_s.as_bytes()).is_err()
        {
            status = ExitStatus::FAILURE;
            continue;
        }
        if let Err(err) = fs::rename(src_p, &target) {
            write_builtin_stderr(state, world, "zf_mv", &format!("{src_s}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_mkdir [-p] [-m mode] dir...`
pub(crate) fn builtin_zf_mkdir<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut parents = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'p' => parents = true,
            b'm' => {
                let _ = fp.take_arg();
            }
            _ => {}
        }
    }
    let mut status = ExitStatus::SUCCESS;
    for arg in fp.rest() {
        if check_write_path(state, world, "zf_mkdir", arg.as_bytes()).is_err() {
            status = ExitStatus::FAILURE;
            continue;
        }
        let dir_s = String::from_utf8_lossy(arg.as_bytes());
        let res = if parents {
            fs::create_dir_all(dir_s.as_ref())
        } else {
            fs::create_dir(dir_s.as_ref())
        };
        if let Err(err) = res {
            write_builtin_stderr(state, world, "zf_mkdir", &format!("{dir_s}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_rmdir dir...`
pub(crate) fn builtin_zf_rmdir<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for arg in args {
        if check_write_path(state, world, "zf_rmdir", arg.as_bytes()).is_err() {
            status = ExitStatus::FAILURE;
            continue;
        }
        let dir_s = String::from_utf8_lossy(arg.as_bytes());
        if let Err(err) = fs::remove_dir(dir_s.as_ref()) {
            write_builtin_stderr(state, world, "zf_rmdir", &format!("{dir_s}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_ln [-sf] target link_name`
pub(crate) fn builtin_zf_ln<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut symbolic = false;
    let mut force = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b's' => symbolic = true,
            b'f' => force = true,
            _ => {}
        }
    }
    let rest = fp.rest();
    if rest.len() < 2 {
        write_builtin_stderr(state, world, "zf_ln", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let target_s = String::from_utf8_lossy(rest[0].as_bytes());
    let link_s = String::from_utf8_lossy(rest[1].as_bytes());
    if !symbolic && let Err(st) = check_write_path(state, world, "zf_ln", rest[0].as_bytes()) {
        return Ok(st);
    }
    if let Err(st) = check_write_path(state, world, "zf_ln", rest[1].as_bytes()) {
        return Ok(st);
    }
    let link_p = Path::new(link_s.as_ref());
    if force && (link_p.exists() || link_p.is_symlink()) {
        let _ = fs::remove_file(link_p);
    }
    let res = if symbolic {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target_s.as_ref(), link_p)
        }
        #[cfg(not(unix))]
        {
            fs::hard_link(target_s.as_ref(), link_p)
        }
    } else {
        fs::hard_link(target_s.as_ref(), link_p)
    };
    if let Err(err) = res {
        write_builtin_stderr(state, world, "zf_ln", &err.to_string());
        return Ok(ExitStatus::FAILURE);
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zf_chmod mode file...`
pub(crate) fn builtin_zf_chmod<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_builtin_stderr(state, world, "zf_chmod", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let mode_s = String::from_utf8_lossy(args[0].as_bytes());
    let Ok(mode) = u32::from_str_radix(mode_s.trim(), 8) else {
        write_builtin_stderr(
            state,
            world,
            "zf_chmod",
            &format!("invalid octal mode: {mode_s}"),
        );
        return Ok(ExitStatus::FAILURE);
    };
    let mut status = ExitStatus::SUCCESS;
    for arg in &args[1..] {
        if check_write_path(state, world, "zf_chmod", arg.as_bytes()).is_err() {
            status = ExitStatus::FAILURE;
            continue;
        }
        let path_s = String::from_utf8_lossy(arg.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(mode);
            if let Err(err) = fs::set_permissions(path_s.as_ref(), perms) {
                write_builtin_stderr(state, world, "zf_chmod", &format!("{path_s}: {err}"));
                status = ExitStatus::FAILURE;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (mode, path_s);
        }
    }
    Ok(status)
}

#[cfg(unix)]
fn lookup_passwd_user(name: &str) -> Option<(u32, u32)> {
    let text = fs::read_to_string("/etc/passwd").ok()?;
    for line in text.lines() {
        let mut fields = line.split(':');
        let uname = fields.next()?;
        let _pw = fields.next();
        let uid = fields.next()?.parse::<u32>().ok()?;
        let gid = fields.next()?.parse::<u32>().ok()?;
        if uname == name {
            return Some((uid, gid));
        }
    }
    None
}

#[cfg(unix)]
fn lookup_group_gid(name: &str) -> Option<u32> {
    let text = fs::read_to_string("/etc/group").ok()?;
    for line in text.lines() {
        let mut fields = line.split(':');
        let gname = fields.next()?;
        let _pw = fields.next();
        let gid = fields.next()?.parse::<u32>().ok()?;
        if gname == name {
            return Some(gid);
        }
    }
    None
}

#[cfg(unix)]
fn parse_uid_spec(spec: &str) -> Result<(u32, Option<u32>), String> {
    if let Ok(uid) = spec.parse::<u32>() {
        return Ok((uid, None));
    }
    lookup_passwd_user(spec)
        .map(|(uid, gid)| (uid, Some(gid)))
        .ok_or_else(|| format!("invalid user: {spec}"))
}

#[cfg(unix)]
fn parse_gid_spec(spec: &str) -> Result<u32, String> {
    if let Ok(gid) = spec.parse::<u32>() {
        return Ok(gid);
    }
    lookup_group_gid(spec).ok_or_else(|| format!("invalid group: {spec}"))
}

#[cfg(unix)]
fn parse_owner_group(spec: &str) -> Result<(Option<u32>, Option<u32>), String> {
    if let Some((owner, group)) = spec.split_once(':') {
        let (uid, owner_gid) = if owner.is_empty() {
            (None, None)
        } else {
            let (u, g) = parse_uid_spec(owner)?;
            (Some(u), g)
        };
        let gid = if group.is_empty() {
            owner_gid
        } else {
            Some(parse_gid_spec(group)?)
        };
        Ok((uid, gid))
    } else if spec.is_empty() {
        Err("empty owner specification".to_owned())
    } else {
        let (uid, _) = parse_uid_spec(spec)?;
        Ok((Some(uid), None))
    }
}

#[cfg(unix)]
#[derive(Copy, Clone)]
struct ChownOpts {
    uid: Option<u32>,
    gid: Option<u32>,
    no_deref: bool,
    recursive: bool,
}

#[cfg(unix)]
fn apply_chown_recursive<W: OsWorld>(
    cmd_name: &str,
    path: &Path,
    opts: ChownOpts,
    state: &ShellState,
    world: &mut W,
) -> ExitStatus {
    let res = if opts.no_deref {
        std::os::unix::fs::lchown(path, opts.uid, opts.gid)
    } else {
        std::os::unix::fs::chown(path, opts.uid, opts.gid)
    };
    let mut status = ExitStatus::SUCCESS;
    if let Err(err) = res {
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!("{}: {err}", path.display()),
        );
        status = ExitStatus::FAILURE;
    }
    if opts.recursive && fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        match fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(ent) => {
                            let child_st =
                                apply_chown_recursive(cmd_name, &ent.path(), opts, state, world);
                            if child_st != ExitStatus::SUCCESS {
                                status = ExitStatus::FAILURE;
                            }
                        }
                        Err(err) => {
                            write_builtin_stderr(
                                state,
                                world,
                                cmd_name,
                                &format!("{}: {err}", path.display()),
                            );
                            status = ExitStatus::FAILURE;
                        }
                    }
                }
            }
            Err(err) => {
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{}: {err}", path.display()),
                );
                status = ExitStatus::FAILURE;
            }
        }
    }
    status
}

/// `zf_chown [-hRs] owner[:group] file...`
pub(crate) fn builtin_zf_chown<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut no_deref = false;
    let mut recursive = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'h' => no_deref = true,
            b'R' => recursive = true,
            b's' => {}
            _ => return Ok(fp.bad_option(state, world, "zf_chown", c)),
        }
    }
    let rest = fp.rest();
    if rest.len() < 2 {
        write_builtin_stderr(state, world, "zf_chown", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    #[cfg(unix)]
    {
        let spec = String::from_utf8_lossy(rest[0].as_bytes());
        let (uid, gid) = match parse_owner_group(spec.as_ref()) {
            Ok(pair) => pair,
            Err(msg) => {
                write_builtin_stderr(state, world, "zf_chown", &msg);
                return Ok(ExitStatus::FAILURE);
            }
        };
        let opts = ChownOpts {
            uid,
            gid,
            no_deref,
            recursive,
        };
        let mut status = ExitStatus::SUCCESS;
        for arg in &rest[1..] {
            if check_write_path(state, world, "zf_chown", arg.as_bytes()).is_err() {
                status = ExitStatus::FAILURE;
                continue;
            }
            let path_s = String::from_utf8_lossy(arg.as_bytes());
            let st =
                apply_chown_recursive("zf_chown", Path::new(path_s.as_ref()), opts, state, world);
            if st != ExitStatus::SUCCESS {
                status = ExitStatus::FAILURE;
            }
        }
        Ok(status)
    }
    #[cfg(not(unix))]
    {
        let _ = (no_deref, recursive, rest);
        Ok(ExitStatus::SUCCESS)
    }
}

/// `zf_chgrp [-hRs] group file...`
pub(crate) fn builtin_zf_chgrp<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut no_deref = false;
    let mut recursive = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'h' => no_deref = true,
            b'R' => recursive = true,
            b's' => {}
            _ => return Ok(fp.bad_option(state, world, "zf_chgrp", c)),
        }
    }
    let rest = fp.rest();
    if rest.len() < 2 {
        write_builtin_stderr(state, world, "zf_chgrp", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    #[cfg(unix)]
    {
        let spec = String::from_utf8_lossy(rest[0].as_bytes());
        let gid = match parse_gid_spec(spec.as_ref()) {
            Ok(g) => g,
            Err(msg) => {
                write_builtin_stderr(state, world, "zf_chgrp", &msg);
                return Ok(ExitStatus::FAILURE);
            }
        };
        let opts = ChownOpts {
            uid: None,
            gid: Some(gid),
            no_deref,
            recursive,
        };
        let mut status = ExitStatus::SUCCESS;
        for arg in &rest[1..] {
            if check_write_path(state, world, "zf_chgrp", arg.as_bytes()).is_err() {
                status = ExitStatus::FAILURE;
                continue;
            }
            let path_s = String::from_utf8_lossy(arg.as_bytes());
            let st =
                apply_chown_recursive("zf_chgrp", Path::new(path_s.as_ref()), opts, state, world);
            if st != ExitStatus::SUCCESS {
                status = ExitStatus::FAILURE;
            }
        }
        Ok(status)
    }
    #[cfg(not(unix))]
    {
        let _ = (no_deref, recursive, rest);
        Ok(ExitStatus::SUCCESS)
    }
}

/// `zf_sync [file...]`
pub(crate) fn builtin_zf_sync<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut fp = FlagParser::new(args);
    while fp.next_flag().is_some() {}
    let rest = fp.rest();
    if rest.is_empty() {
        if let Ok(file) = fs::File::open(".") {
            let _ = file.sync_all();
        }
    } else {
        for arg in rest {
            let path_s = String::from_utf8_lossy(arg.as_bytes());
            if let Ok(file) = fs::File::open(path_s.as_ref()) {
                let _ = file.sync_all();
            }
        }
    }
    Ok(ExitStatus::SUCCESS)
}
