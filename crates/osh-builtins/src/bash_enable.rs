//! Bash `enable [-adnps] [-f filename] [name ...]` builtin and dynamic loadable dispatch.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::registry::{BuiltinRegistry, is_builtin_for_dialect};
use crate::util::{write_all_fd, write_builtin_stderr};

/// Bash `enable [-adnps] [-f filename] [name ...]`.
pub(crate) fn builtin_bash_enable<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut disable = false;
    let mut show_all = false;
    let mut special_only = false;
    let mut delete_dynamic = false;
    let mut load_file: Option<&[u8]> = None;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' => show_all = true,
            b'd' => delete_dynamic = true,
            b'n' => disable = true,
            b'p' => {}
            b's' => special_only = true,
            b'f' => match fp.take_arg_or_err(state, world, "enable", b'f') {
                Ok(path) => load_file = Some(path),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "enable", c)),
        }
    }

    let rest = fp.rest();
    if let Some(filename) = load_file {
        if state.extra_option("restricted", false) {
            write_builtin_stderr(state, world, "enable", "restricted");
            return Ok(ExitStatus::FAILURE);
        }
        let mut status = ExitStatus::SUCCESS;
        for name in rest {
            match osh_sys::load_dynamic_builtin(filename, name.as_bytes()) {
                Ok(()) => {
                    state.disabled_builtins.remove(name.as_bytes());
                }
                Err(msg) => {
                    write_builtin_stderr(state, world, "enable", &msg);
                    status = ExitStatus::FAILURE;
                }
            }
        }
        return Ok(status);
    }

    if delete_dynamic {
        let mut status = ExitStatus::SUCCESS;
        for name in rest {
            let bytes = name.as_bytes();
            if osh_sys::unload_dynamic_builtin(bytes) {
                state.disabled_builtins.remove(bytes);
            } else if is_builtin_for_dialect(bytes, DialectId::Bash) {
                write_builtin_stderr(
                    state,
                    world,
                    "enable",
                    &format!("{}: not dynamically loaded", String::from_utf8_lossy(bytes)),
                );
                status = ExitStatus::FAILURE;
            } else {
                write_builtin_stderr(
                    state,
                    world,
                    "enable",
                    &format!("{}: not a shell builtin", String::from_utf8_lossy(bytes)),
                );
                status = ExitStatus::FAILURE;
            }
        }
        return Ok(status);
    }

    if rest.is_empty() {
        let mut names: Vec<Vec<u8>> = BuiltinRegistry::builtin_names_for_dialect(DialectId::Bash)
            .filter(|name| !special_only || BuiltinRegistry::is_special(name))
            .map(|name| name.to_vec())
            .collect();
        if !special_only {
            for dyn_name in osh_sys::loaded_builtin_names() {
                if !names.iter().any(|n| n == &dyn_name) {
                    names.push(dyn_name);
                }
            }
            names.sort();
        }
        let mut out = Vec::new();
        for name in names {
            let is_dis = state.disabled_builtins.contains(name.as_slice());
            if show_all || is_dis == disable {
                out.extend_from_slice(if is_dis { b"enable -n " } else { b"enable " });
                out.extend_from_slice(&name);
                out.push(b'\n');
            }
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    for name in rest {
        let bytes = name.as_bytes();
        if !is_builtin_for_dialect(bytes, DialectId::Bash) {
            write_builtin_stderr(
                state,
                world,
                "enable",
                &format!("{}: not a shell builtin", String::from_utf8_lossy(bytes)),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
        if disable {
            state.disabled_builtins.insert(name.clone());
        } else {
            state.disabled_builtins.remove(bytes);
        }
    }
    Ok(status)
}

/// Invokes a dynamically loaded Bash builtin by `name`.
pub(crate) fn run_loaded_builtin<W: OsWorld>(
    name: &[u8],
    args: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let raw_args: Vec<&[u8]> = args.iter().map(SmallBytes::as_bytes).collect();
    match osh_sys::call_loaded_builtin(name, &raw_args) {
        Ok(rc) => Ok(ExitStatus(rc)),
        Err(msg) => {
            write_builtin_stderr(state, world, &String::from_utf8_lossy(name), &msg);
            Ok(ExitStatus::FAILURE)
        }
    }
}

/// Callback registered with `osh-sys` for Bash's exported `strmatch` C symbol.
#[must_use]
pub fn bash_strmatch(pattern: &[u8], string: &[u8], flags: i32) -> i32 {
    const FNM_PATHNAME: i32 = 1 << 0;
    const FNM_NOESCAPE: i32 = 1 << 1;
    const FNM_PERIOD: i32 = 1 << 2;
    const FNM_CASEFOLD: i32 = 1 << 4;
    const FNM_EXTMATCH: i32 = 1 << 5;

    let opts = osh_pattern::PatternOpts {
        ksh_glob: (flags & FNM_EXTMATCH) != 0,
        sh_glob: true,
        nocase: (flags & FNM_CASEFOLD) != 0,
        ..osh_pattern::PatternOpts::default()
    };
    let no_escape = (flags & FNM_NOESCAPE) != 0;
    let pathname = (flags & FNM_PATHNAME) != 0;
    let period = (flags & FNM_PERIOD) != 0;

    let escaped_buf;
    let pat = if no_escape && pattern.contains(&b'\\') {
        let mut buf = Vec::with_capacity(pattern.len() * 2);
        for &b in pattern {
            if b == b'\\' {
                buf.push(b'\\');
            }
            buf.push(b);
        }
        escaped_buf = buf;
        escaped_buf.as_slice()
    } else {
        pattern
    };

    let seg_matches = |p_seg: &[u8], s_seg: &[u8]| -> bool {
        if period && s_seg.starts_with(b".") && !p_seg.starts_with(b".") {
            return false;
        }
        osh_pattern::compile_pattern_bytes(p_seg, opts)
            .with_multibyte(true)
            .is_match(s_seg)
    };

    let matched = if pathname {
        let mut p_segs = pat.split(|&b| b == b'/');
        let mut s_segs = string.split(|&b| b == b'/');
        loop {
            match (p_segs.next(), s_segs.next()) {
                (Some(ps), Some(ss)) => {
                    if !seg_matches(ps, ss) {
                        break false;
                    }
                }
                (None, None) => break true,
                _ => break false,
            }
        }
    } else {
        seg_matches(pat, string)
    };
    i32::from(!matched)
}
