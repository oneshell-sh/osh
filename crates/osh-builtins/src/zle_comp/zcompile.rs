//! `zcompile` builtin: compiles Zsh scripts, functions, and autoloads to `OSHB` `.zwc` bundles
//! and emits Zsh-compatible `zcompile -t` manifest output for `zrecompile`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{BuiltinServices, EvalHost, VmError};

use crate::exec_policy_fs::check_write_path;
use crate::flags::FlagParser;
use crate::util::{write_all_fd, write_builtin_stderr};

/// `zcompile [-UzkRMcat] file [name ...]` — compiles scripts to `OSHB` `.zwc` bundles or inspects them with `-t`.
pub(crate) fn builtin_zcompile<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut test_only = false;
    let mut unaliased = false;
    let mut compile_funcs = false;
    let mut compile_autoloads = false;
    let mut mapped = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, flag)) = fp.next_flag() {
        match flag {
            b't' => test_only = true,
            b'U' => unaliased = true,
            b'c' => compile_funcs = true,
            b'a' => compile_autoloads = true,
            b'M' => mapped = true,
            b'R' => mapped = false,
            _ => {}
        }
    }
    let rest = fp.rest();
    if test_only {
        return run_zcompile_test(world, host, rest);
    }
    let Some(first) = rest.first() else {
        write_builtin_stderr(state, world, "zcompile", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let zwc_path = ensure_zwc_ext(first.as_bytes());
    if let Err(st) = check_write_path(state, world, "zcompile", zwc_path.as_bytes()) {
        return Ok(st);
    }
    if compile_funcs || compile_autoloads {
        let Some((src, members)) =
            collect_zcompile_funcs(state, world, &rest[1..], compile_funcs, compile_autoloads)
        else {
            return Ok(ExitStatus::FAILURE);
        };
        return compile_bytes_as_zwc(
            state, world, host, &zwc_path, &src, unaliased, mapped, &members,
        );
    }
    if rest.len() == 1 {
        return host.compile_zwc_file(
            state,
            world,
            first,
            &zwc_path,
            unaliased,
            mapped,
            std::slice::from_ref(first),
        );
    }
    if rest.len() == 2 {
        let src = &rest[1];
        match host.compile_zwc_file(
            state,
            world,
            src,
            &zwc_path,
            unaliased,
            mapped,
            std::slice::from_ref(src),
        ) {
            Ok(status) => return Ok(status),
            Err(VmError::Sys(_)) if read_file_bytes_via_world(world, src.as_bytes()).is_none() => {
                let name = String::from_utf8_lossy(src.as_bytes());
                write_builtin_stderr(
                    state,
                    world,
                    "zcompile",
                    &format!("can't read file: {name}"),
                );
                return Ok(ExitStatus::FAILURE);
            }
            Err(err) => return Err(err),
        }
    }
    let mut combined = Vec::new();
    for src_arg in &rest[1..] {
        let Some(bytes) = read_file_bytes_via_world(world, src_arg.as_bytes()) else {
            let name = String::from_utf8_lossy(src_arg.as_bytes());
            write_builtin_stderr(
                state,
                world,
                "zcompile",
                &format!("can't read file: {name}"),
            );
            return Ok(ExitStatus::FAILURE);
        };
        combined.extend_from_slice(&bytes);
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            combined.push(b'\n');
        }
    }
    compile_bytes_as_zwc(
        state,
        world,
        host,
        &zwc_path,
        &combined,
        unaliased,
        mapped,
        &rest[1..],
    )
}

fn run_zcompile_test<W: OsWorld>(
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
    rest: &[SmallBytes],
) -> Result<ExitStatus, VmError> {
    let Some(file) = rest.first() else {
        return Ok(ExitStatus::FAILURE);
    };
    let Some(raw) = read_file_bytes_via_world(world, file.as_bytes()) else {
        return Ok(ExitStatus::FAILURE);
    };
    let Some((mapped, members)) = BuiltinServices::read_zwc_manifest(&raw) else {
        return Ok(ExitStatus::FAILURE);
    };
    if rest.len() == 1 {
        let header: &[u8] = if mapped {
            b"zwc file (mapped) for zsh-5.9.3\n"
        } else {
            b"zwc file (read) for zsh-5.9.3\n"
        };
        let mut out = Vec::with_capacity(
            header.len()
                + members
                    .iter()
                    .map(|m| m.as_bytes().len() + 1)
                    .sum::<usize>(),
        );
        out.extend_from_slice(header);
        for member in &members {
            out.extend_from_slice(member.as_bytes());
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out).map_err(VmError::Sys)?;
        return Ok(ExitStatus::SUCCESS);
    }
    let all_match = rest[1..].iter().all(|wanted| {
        members
            .iter()
            .any(|m| m.as_bytes().rsplit(|&b| b == b'/').next() == Some(wanted.as_bytes()))
    });
    Ok(if all_match {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

fn ensure_zwc_ext(path: &[u8]) -> SmallBytes {
    if path.ends_with(b".zwc") {
        return SmallBytes::from_slice(path);
    }
    SmallBytes::from([path, b".zwc"].concat())
}

fn read_file_bytes_via_world<W: OsWorld>(world: &mut W, path: &[u8]) -> Option<Vec<u8>> {
    let nfb = osh_core::NulFreeBytes::new(path).ok()?;
    let fd = world.open_fd(&nfb, osh_sys::OpenFlags::READ_ONLY, 0).ok()?;
    let (mut raw, mut buf) = (Vec::new(), [0u8; 8192]);
    let ok = loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break true,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break false,
        }
    };
    let _ = world.close_fd(fd);
    ok.then_some(raw)
}

fn find_autoload_on_fpath<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    name: &[u8],
) -> Option<Vec<u8>> {
    let sym = state.core.interner.lookup(b"fpath")?;
    let Value::DenseArray(dirs) = state.core.scopes.get(sym)?.value.as_ref()? else {
        return None;
    };
    for dir in dirs.clone().into_iter().filter(|d| !d.is_empty()) {
        let mut path = dir.as_bytes().to_vec();
        if !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(name);
        if let Some(body) = read_file_bytes_via_world(world, &path) {
            return Some(body);
        }
    }
    None
}

fn collect_zcompile_funcs<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    names: &[SmallBytes],
    compile_funcs: bool,
    compile_autoloads: bool,
) -> Option<(Vec<u8>, Vec<SmallBytes>)> {
    let mut targets: Vec<SmallBytes> = names.to_vec();
    if targets.is_empty() {
        let mut push_sym = |s| {
            if let Some(n) = state.core.interner.try_resolve(s) {
                let sb = SmallBytes::from_slice(n);
                if !targets.contains(&sb) {
                    targets.push(sb);
                }
            }
        };
        if compile_funcs {
            state.core.functions.iter().for_each(|(&s, _)| push_sym(s));
        }
        if compile_autoloads {
            state
                .session
                .autoloads
                .iter()
                .for_each(|(&s, _)| push_sym(s));
        }
        targets.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    }
    let mut out = Vec::new();
    for name in &targets {
        let raw = name.as_bytes();
        let sym = state.core.interner.lookup(raw);
        if compile_funcs && let Some(entry) = sym.and_then(|s| state.core.functions.get(s).cloned())
        {
            if let Err(err) =
                crate::vars::format::format_function_entry(raw, &entry, None, state, &mut out)
            {
                write_builtin_stderr(
                    state,
                    world,
                    "zcompile",
                    &format!("{}: {err}", String::from_utf8_lossy(raw)),
                );
                return None;
            }
        } else if compile_autoloads && let Some(body) = find_autoload_on_fpath(state, world, raw) {
            out.extend_from_slice(raw);
            out.extend_from_slice(b" () {\n");
            out.extend_from_slice(&body);
            if !body.is_empty() && !body.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(b"}\n");
        } else if compile_autoloads
            && let Some(spec) = sym.and_then(|s| state.session.autoloads.get(s))
        {
            crate::vars::format::format_autoload_entry(raw, spec, None, state, &mut out);
        } else if compile_autoloads
            && let Some(entry) = sym.and_then(|s| state.core.functions.get(s).cloned())
        {
            if let Err(err) =
                crate::vars::format::format_function_entry(raw, &entry, None, state, &mut out)
            {
                write_builtin_stderr(
                    state,
                    world,
                    "zcompile",
                    &format!("{}: {err}", String::from_utf8_lossy(raw)),
                );
                return None;
            }
        } else {
            let msg = format!("can't find function: {}", String::from_utf8_lossy(raw));
            write_builtin_stderr(state, world, "zcompile", &msg);
            return None;
        }
    }
    Some((out, targets))
}

#[allow(
    clippy::too_many_arguments,
    reason = "mirrors zcompile destination, payload, flags, and manifest metadata"
)]
fn compile_bytes_as_zwc<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    zwc_path: &SmallBytes,
    bytes: &[u8],
    unaliased: bool,
    mapped: bool,
    members: &[SmallBytes],
) -> Result<ExitStatus, VmError> {
    let raw = zwc_path.as_bytes();
    let (dir, base) = match raw.iter().rposition(|&b| b == b'/') {
        Some(0) => (b"/".as_slice(), &raw[1..]),
        Some(pos) => (&raw[..pos], &raw[pos + 1..]),
        None => (b".".as_slice(), raw),
    };
    let tmp_name = format!(
        ".{}.osh-zwc-tmp-{}",
        String::from_utf8_lossy(base),
        world.pid().0
    );
    let tmp_path = match dir {
        b"/" => format!("/{tmp_name}"),
        b"." => tmp_name.clone(),
        _ => format!("{}/{tmp_name}", String::from_utf8_lossy(dir)),
    };
    let (Ok(dir_nfb), Ok(name_nfb), Ok(tmp_nfb)) = (
        osh_core::NulFreeBytes::new(dir),
        osh_core::NulFreeBytes::new(tmp_name.as_bytes()),
        osh_core::NulFreeBytes::new(tmp_path.as_bytes()),
    ) else {
        write_builtin_stderr(state, world, "zcompile", "invalid output path");
        return Ok(ExitStatus::FAILURE);
    };
    let flags = osh_sys::OpenFlags {
        write: true,
        create: true,
        trunc: true,
        excl: true,
        cloexec: true,
        ..osh_sys::OpenFlags::default()
    };
    let dirfd = match world.open_dir_fd(&dir_nfb) {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "zcompile", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    };
    let fd = match world.open_fd_at(dirfd, &name_nfb, flags, 0o600) {
        Ok(fd) => fd,
        Err(err) => {
            let _ = world.close_fd(dirfd);
            write_builtin_stderr(state, world, "zcompile", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    };
    let write_res = write_all_fd(world, fd, bytes);
    let _ = world.close_fd(fd);
    let tmp_sb = SmallBytes::from_slice(tmp_nfb.as_bytes());
    let res = write_res.map_err(VmError::Sys).and_then(|()| {
        host.compile_zwc_file(state, world, &tmp_sb, zwc_path, unaliased, mapped, members)
    });
    let _ = world.unlink_at(dirfd, &name_nfb);
    let _ = world.close_fd(dirfd);
    res
}
