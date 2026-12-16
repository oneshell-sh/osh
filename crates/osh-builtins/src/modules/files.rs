//! `zsh/files` safe `std::fs` builtin wrappers:
//! `zf_rm`, `zf_mv`, `zf_mkdir`, `zf_rmdir`, `zf_ln`, and `zf_chmod`.

use std::fs;
use std::path::Path;

use osh_core::{ExitStatus, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::write_stderr;

/// `zf_rm [-frRd] file...`
pub(crate) fn builtin_zf_rm<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut force = false;
    let mut recursive = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            match c {
                b'f' => force = true,
                b'r' | b'R' => recursive = true,
                b'd' | b'i' | b's' => {}
                _ => {}
            }
        }
        idx += 1;
    }
    let mut status = ExitStatus::SUCCESS;
    for arg in &args[idx..] {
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
            write_stderr(world, "zf_rm", &format!("{path_str}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_mv [-fi] src... dst`
pub(crate) fn builtin_zf_mv<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut idx = 0usize;
    while idx < args.len() && args[idx].as_bytes().starts_with(b"-") {
        if args[idx].as_bytes() == b"--" {
            idx += 1;
            break;
        }
        idx += 1;
    }
    let rest = &args[idx..];
    if rest.len() < 2 {
        write_stderr(world, "zf_mv", "not enough arguments");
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
        if let Err(err) = fs::rename(src_p, &target) {
            write_stderr(world, "zf_mv", &format!("{src_s}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_mkdir [-p] [-m mode] dir...`
pub(crate) fn builtin_zf_mkdir<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut parents = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"-m" {
            idx += 2;
            continue;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        if b.contains(&b'p') {
            parents = true;
        }
        idx += 1;
    }
    let mut status = ExitStatus::SUCCESS;
    for arg in &args[idx..] {
        let dir_s = String::from_utf8_lossy(arg.as_bytes());
        let res = if parents {
            fs::create_dir_all(dir_s.as_ref())
        } else {
            fs::create_dir(dir_s.as_ref())
        };
        if let Err(err) = res {
            write_stderr(world, "zf_mkdir", &format!("{dir_s}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_rmdir dir...`
pub(crate) fn builtin_zf_rmdir<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for arg in args {
        let dir_s = String::from_utf8_lossy(arg.as_bytes());
        if let Err(err) = fs::remove_dir(dir_s.as_ref()) {
            write_stderr(world, "zf_rmdir", &format!("{dir_s}: {err}"));
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `zf_ln [-sf] target link_name`
pub(crate) fn builtin_zf_ln<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut symbolic = false;
    let mut force = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            match c {
                b's' => symbolic = true,
                b'f' => force = true,
                _ => {}
            }
        }
        idx += 1;
    }
    let rest = &args[idx..];
    if rest.len() < 2 {
        write_stderr(world, "zf_ln", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let target_s = String::from_utf8_lossy(rest[0].as_bytes());
    let link_s = String::from_utf8_lossy(rest[1].as_bytes());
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
        write_stderr(world, "zf_ln", &err.to_string());
        return Ok(ExitStatus::FAILURE);
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zf_chmod mode file...`
pub(crate) fn builtin_zf_chmod<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_stderr(world, "zf_chmod", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let mode_s = String::from_utf8_lossy(args[0].as_bytes());
    let Ok(mode) = u32::from_str_radix(mode_s.trim(), 8) else {
        write_stderr(world, "zf_chmod", &format!("invalid octal mode: {mode_s}"));
        return Ok(ExitStatus::FAILURE);
    };
    let mut status = ExitStatus::SUCCESS;
    for arg in &args[1..] {
        let path_s = String::from_utf8_lossy(arg.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(mode);
            if let Err(err) = fs::set_permissions(path_s.as_ref(), perms) {
                write_stderr(world, "zf_chmod", &format!("{path_s}: {err}"));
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
