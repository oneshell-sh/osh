//! Directory navigation and umask builtins (`cd`, `pwd`, `pushd`, `popd`, `dirs`, `umask`)
//! plus re-exports for command lookup, jobs, signals, `autoload`, and `zmodload`.

pub(crate) mod autoload_cmd;
mod jobs;
mod lookup;

pub(crate) use autoload_cmd::builtin_autoload;
#[cfg(test)]
pub(crate) use jobs::KNOWN_ZSH_MODULES;
pub(crate) use jobs::{builtin_jobs, builtin_kill, builtin_wait, builtin_zmodload};
pub(crate) use lookup::{
    builtin_builtin, builtin_command, builtin_exec, builtin_hash, builtin_rehash, builtin_type,
    builtin_unhash, builtin_whence, builtin_which,
};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{get_var_scalar, write_all_fd, write_stderr};

#[derive(Copy, Clone, Default)]
struct CdOpts {
    physical: bool,
    quiet: bool,
    no_symlinks: bool,
    print_dir: bool,
}

/// `cd [-qsLP] [dir | - | old new]` / `chdir`
pub(crate) fn builtin_cd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut opts = CdOpts::default();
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
        let mut all_valid = true;
        for &c in &b[1..] {
            if !matches!(c, b'q' | b's' | b'L' | b'P') {
                all_valid = false;
                break;
            }
        }
        if !all_valid {
            break;
        }
        for &c in &b[1..] {
            match c {
                b'q' => opts.quiet = true,
                b's' => opts.no_symlinks = true,
                b'P' => opts.physical = true,
                b'L' => opts.physical = false,
                _ => unreachable!(),
            }
        }
        idx += 1;
    }

    let rest = &args[idx..];
    let current_pwd = current_logical_pwd(state, world);

    let target = match rest.len() {
        0 => match get_var_scalar(state, b"HOME") {
            Some(home) if !home.is_empty() => home,
            _ => {
                write_stderr(world, "cd", "HOME not set");
                return Ok(ExitStatus::FAILURE);
            }
        },
        1 if rest[0].as_bytes() == b"-" => {
            opts.print_dir = true;
            match get_var_scalar(state, b"OLDPWD") {
                Some(old) if !old.is_empty() => old,
                _ => {
                    write_stderr(world, "cd", "OLDPWD not set");
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        1 => rest[0].clone(),
        2 => {
            let old_s = String::from_utf8_lossy(rest[0].as_bytes());
            let new_s = String::from_utf8_lossy(rest[1].as_bytes());
            let cur_s = String::from_utf8_lossy(current_pwd.as_bytes());
            if !cur_s.contains(old_s.as_ref()) {
                write_stderr(world, "cd", &format!("string not in pwd: {old_s}"));
                return Ok(ExitStatus::FAILURE);
            }
            opts.print_dir = true;
            SmallBytes::from(cur_s.replacen(old_s.as_ref(), new_s.as_ref(), 1))
        }
        _ => {
            write_stderr(world, "cd", "too many arguments");
            return Ok(ExitStatus::FAILURE);
        }
    };

    change_directory(&target, opts, state, world, host)
}

fn change_directory<W: OsWorld>(
    target: &SmallBytes,
    opts: CdOpts,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let old_pwd = current_logical_pwd(state, world);
    let logical_candidate = normalize_logical_path(old_pwd.as_bytes(), target.as_bytes());
    if opts.no_symlinks && path_has_symlink(world, logical_candidate.as_bytes()) {
        write_stderr(
            world,
            "cd",
            &format!(
                "not a directory: {}",
                String::from_utf8_lossy(target.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let chdir_target = if opts.physical {
        target.as_bytes()
    } else {
        logical_candidate.as_bytes()
    };
    let Ok(nfb) = NulFreeBytes::new(chdir_target) else {
        write_stderr(world, "cd", "invalid path");
        return Ok(ExitStatus::FAILURE);
    };
    if let Err(err) = world.chdir(&nfb) {
        write_stderr(
            world,
            "cd",
            &format!("{}: {err}", String::from_utf8_lossy(target.as_bytes())),
        );
        return Ok(ExitStatus::FAILURE);
    }

    let new_pwd = if opts.physical {
        world
            .getcwd()
            .map(|c| SmallBytes::from_slice(c.as_bytes()))
            .unwrap_or(logical_candidate)
    } else {
        logical_candidate
    };

    let policy = state.policy.clone();
    let sym_old = state.intern_str("OLDPWD");
    let sym_pwd = state.intern_str("PWD");
    let _ = state.scopes.set_var(
        sym_old,
        Value::Scalar(old_pwd),
        AssignScope::Default,
        &policy,
    );
    let _ = state.scopes.set_var(
        sym_pwd,
        Value::Scalar(new_pwd.clone()),
        AssignScope::Default,
        &policy,
    );

    if opts.print_dir && !opts.quiet {
        let mut line = new_pwd.as_bytes().to_vec();
        line.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &line)?;
    }

    if !opts.quiet {
        run_chpwd_hooks(state, world, host)?;
    }
    Ok(ExitStatus::SUCCESS)
}

fn path_has_symlink<W: OsWorld>(world: &W, abs_path: &[u8]) -> bool {
    let mut prefix = Vec::with_capacity(abs_path.len());
    for comp in abs_path.split(|&b| b == b'/') {
        if comp.is_empty() {
            continue;
        }
        prefix.push(b'/');
        prefix.extend_from_slice(comp);
        if let Ok(nfb) = NulFreeBytes::new(prefix.as_slice())
            && world.lstat(&nfb).is_ok_and(|meta| meta.is_symlink)
        {
            return true;
        }
    }
    false
}

fn run_chpwd_hooks<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    let dialect = state.policy.dialect;
    if let Some(sym) = state.interner.lookup(b"chpwd")
        && state.functions.contains(sym)
    {
        let _ = host.eval_bytes(state, world, dialect, b"chpwd")?;
    }
    let mut hook_names = state.hooks.chpwd.clone();
    if let Some(arr_sym) = state.interner.lookup(b"chpwd_functions")
        && let Some(slot) = state.scopes.get(arr_sym, state.policy.scope_mode)
        && let Some(val) = slot.value.as_ref()
    {
        for elem in val.as_slice_elements() {
            if !elem.is_empty() && !hook_names.contains(&elem) {
                hook_names.push(elem);
            }
        }
    }
    for hook in hook_names {
        if let Some(sym) = state.interner.lookup(hook.as_bytes())
            && state.functions.contains(sym)
        {
            let _ = host.eval_bytes(state, world, dialect, hook.as_bytes())?;
        }
    }
    Ok(())
}

fn current_logical_pwd<W: OsWorld>(state: &ShellState, world: &W) -> SmallBytes {
    if let Some(pwd) = get_var_scalar(state, b"PWD")
        && pwd.as_bytes().starts_with(b"/")
        && let Ok(pwd_nfb) = NulFreeBytes::new(pwd.as_bytes())
        && let Ok(dot_nfb) = NulFreeBytes::new(b".")
        && let (Ok(pm), Ok(dm)) = (world.stat(&pwd_nfb), world.stat(&dot_nfb))
        && pm.dev == dm.dev
        && pm.ino == dm.ino
    {
        return pwd;
    }
    world
        .getcwd()
        .map(|c| SmallBytes::from_slice(c.as_bytes()))
        .unwrap_or_else(|_| SmallBytes::from("/"))
}

fn normalize_logical_path(base: &[u8], target: &[u8]) -> SmallBytes {
    let mut parts: Vec<&[u8]> = Vec::new();
    let combined: Vec<u8> = if target.starts_with(b"/") {
        target.to_vec()
    } else {
        let mut v = base.to_vec();
        if !v.ends_with(b"/") {
            v.push(b'/');
        }
        v.extend_from_slice(target);
        v
    };
    for comp in combined.split(|&b| b == b'/') {
        match comp {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return SmallBytes::from("/");
    }
    let mut out = Vec::new();
    for p in parts {
        out.push(b'/');
        out.extend_from_slice(p);
    }
    SmallBytes::from(out)
}

/// `pwd [-LP]`
pub(crate) fn builtin_pwd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut physical = false;
    for arg in args {
        match arg.as_bytes() {
            b"-P" => physical = true,
            b"-L" => physical = false,
            b"--" => break,
            other => {
                write_stderr(
                    world,
                    "pwd",
                    &format!("bad option: {}", String::from_utf8_lossy(other)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
    }
    let dir = if physical {
        match world.getcwd() {
            Ok(c) => SmallBytes::from_slice(c.as_bytes()),
            Err(err) => {
                write_stderr(world, "pwd", &err.to_string());
                return Ok(ExitStatus::FAILURE);
            }
        }
    } else {
        current_logical_pwd(state, world)
    };
    let mut out = dir.as_bytes().to_vec();
    out.push(b'\n');
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// `pushd [dir]`
pub(crate) fn builtin_pushd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let cur = current_logical_pwd(state, world);
    if args.is_empty() {
        let Some(top) = state.dir_stack.pop() else {
            write_stderr(world, "pushd", "no other directory");
            return Ok(ExitStatus::FAILURE);
        };
        let status = change_directory(&top, CdOpts::default(), state, world, host)?;
        if status.is_success() {
            state.dir_stack.push(cur);
        }
        return Ok(status);
    }
    let status = change_directory(&args[0], CdOpts::default(), state, world, host)?;
    if status.is_success() {
        state.dir_stack.push(cur);
    }
    Ok(status)
}

/// `popd`
pub(crate) fn builtin_popd<W: OsWorld>(
    _args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(prev) = state.dir_stack.pop() else {
        write_stderr(world, "popd", "directory stack empty");
        return Ok(ExitStatus::FAILURE);
    };
    change_directory(&prev, CdOpts::default(), state, world, host)
}

/// `dirs [-vpl]`
pub(crate) fn builtin_dirs<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut numbered = false;
    let mut per_line = false;
    for arg in args {
        match arg.as_bytes() {
            b"-v" => {
                numbered = true;
                per_line = true;
            }
            b"-p" => per_line = true,
            b"-c" => {
                state.dir_stack.clear();
                return Ok(ExitStatus::SUCCESS);
            }
            _ => {}
        }
    }
    let cur = current_logical_pwd(state, world);
    let mut all: Vec<&[u8]> = vec![cur.as_bytes()];
    for d in state.dir_stack.iter().rev() {
        all.push(d.as_bytes());
    }
    let mut out = Vec::new();
    for (idx, d) in all.iter().enumerate() {
        if numbered {
            out.extend_from_slice(format!("{idx}\t").as_bytes());
        } else if idx > 0 {
            out.push(if per_line { b'\n' } else { b' ' });
        }
        out.extend_from_slice(d);
        if numbered {
            out.push(b'\n');
        }
    }
    if !numbered {
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// `umask [-S] [mask]`
pub(crate) fn builtin_umask<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut symbolic = false;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_bytes() {
            b"-S" => {
                symbolic = true;
                idx += 1;
            }
            b"--" => {
                idx += 1;
                break;
            }
            _ => break,
        }
    }

    if idx >= args.len() {
        let mask = world.umask(None);
        let line = if symbolic {
            format_umask_symbolic(mask)
        } else if state.policy.dialect == DialectId::Zsh {
            format!("{mask:03o}\n")
        } else {
            format!("{mask:04o}\n")
        };
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }

    let raw = String::from_utf8_lossy(args[idx].as_bytes());
    if let Ok(oct) = u32::from_str_radix(raw.trim(), 8)
        && oct <= 0o777
    {
        let _ = world.umask(Some(oct));
        return Ok(ExitStatus::SUCCESS);
    }
    if let Some(new_mask) = apply_symbolic_umask(world.umask(None), &raw) {
        let _ = world.umask(Some(new_mask));
        return Ok(ExitStatus::SUCCESS);
    }
    write_stderr(world, "umask", &format!("invalid mask: {raw}"));
    Ok(ExitStatus::FAILURE)
}

fn format_umask_symbolic(mask: u32) -> String {
    let perms = (!mask) & 0o777;
    let fmt_tri = |shift: u32| -> String {
        let bits = (perms >> shift) & 0o7;
        let mut s = String::with_capacity(3);
        if (bits & 4) != 0 {
            s.push('r');
        }
        if (bits & 2) != 0 {
            s.push('w');
        }
        if (bits & 1) != 0 {
            s.push('x');
        }
        s
    };
    format!("u={},g={},o={}\n", fmt_tri(6), fmt_tri(3), fmt_tri(0))
}

fn apply_symbolic_umask(cur_mask: u32, spec: &str) -> Option<u32> {
    let mut perms = (!cur_mask) & 0o777;
    for clause in spec.split(',') {
        let bytes = clause.as_bytes();
        let mut i = 0;
        let mut who = 0u32;
        while i < bytes.len() {
            match bytes[i] {
                b'u' => who |= 0o700,
                b'g' => who |= 0o070,
                b'o' => who |= 0o007,
                b'a' => who |= 0o777,
                _ => break,
            }
            i += 1;
        }
        if who == 0 {
            who = 0o777;
        }
        if i >= bytes.len() {
            return None;
        }
        let op = bytes[i];
        i += 1;
        let mut bits = 0u32;
        for &ch in &bytes[i..] {
            match ch {
                b'r' => bits |= 0o444,
                b'w' => bits |= 0o222,
                b'x' => bits |= 0o111,
                _ => return None,
            }
        }
        let masked = bits & who;
        match op {
            b'+' => perms |= masked,
            b'-' => perms &= !masked,
            b'=' => perms = (perms & !who) | masked,
            _ => return None,
        }
    }
    Some((!perms) & 0o777)
}
