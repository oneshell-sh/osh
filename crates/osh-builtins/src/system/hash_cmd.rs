//! Command and named-directory hash table builtins (`hash`, `rehash`, `unhash`).

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{PathEntry, ShellState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{quote_zsh_minimal, resolve_path_exec, write_all_fd, write_builtin_stderr};

/// `hash [-drfLmv] [name[=value] ...]`
pub(crate) fn builtin_hash<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect == DialectId::Bash {
        return builtin_hash_bash(args, state, world);
    }
    let mut dir_mode = false;
    let mut clear_table = false;
    let mut list_cmd = false;
    let mut pattern_mode = false;
    let mut verbose = false;
    let mut fp = FlagParser::new(args).with_single_dash();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'd' => dir_mode = true,
            b'r' | b'f' => clear_table = true,
            b'L' => list_cmd = true,
            b'm' => pattern_mode = true,
            b'v' => verbose = true,
            _ => return Ok(fp.bad_option(state, world, "hash", c)),
        }
    }

    if clear_table {
        if dir_mode {
            state.session.named_dirs.clear();
        } else {
            state.core.path_table.clear();
        }
    }

    let rest = fp.rest();
    if rest.is_empty() {
        if clear_table && !list_cmd {
            return Ok(ExitStatus::SUCCESS);
        }
        return print_hash_entries(state, world, dir_mode, list_cmd, None);
    }

    if pattern_mode {
        let opts = PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase());
        let mut status = ExitStatus::SUCCESS;
        for pat_arg in rest {
            let pat = compile_pattern_bytes(pat_arg.as_bytes(), opts);
            let res = print_hash_entries(state, world, dir_mode, list_cmd, Some(&pat))?;
            if !res.is_success() {
                status = ExitStatus::FAILURE;
            }
        }
        return Ok(status);
    }

    let mut status = ExitStatus::SUCCESS;
    let mut out = Vec::new();
    for arg in rest {
        let b = arg.as_bytes();
        if let Some(eq) = b.iter().position(|&c| c == b'=') {
            let key = &b[..eq];
            let val = &b[eq + 1..];
            if !dir_mode
                && state.core.options.get(osh_core::OptId::Restricted)
                && val.contains(&b'/')
            {
                write_builtin_stderr(
                    state,
                    world,
                    "hash",
                    &format!("restricted: {}", String::from_utf8_lossy(val)),
                );
                status = ExitStatus::FAILURE;
                continue;
            }
            if dir_mode {
                state
                    .session
                    .named_dirs
                    .insert(SmallBytes::from_slice(key), SmallBytes::from_slice(val));
            } else {
                let sym = state.intern(key);
                if let Ok(nfb) = NulFreeBytes::new(val) {
                    state.core.path_table.insert(sym, PathEntry::new(nfb));
                }
            }
            if verbose {
                format_hash_line(key, val, dir_mode, list_cmd, &mut out);
            }
        } else if dir_mode {
            if let Some(val) = state.session.named_dirs.get(b) {
                if verbose || list_cmd {
                    format_hash_line(b, val.as_bytes(), true, list_cmd, &mut out);
                }
            } else {
                status = ExitStatus::FAILURE;
            }
        } else if let Some(path) = resolve_path_exec(state, world, b, None) {
            let sym = state.intern(b);
            if verbose || list_cmd {
                format_hash_line(b, path.as_bytes(), false, list_cmd, &mut out);
            }
            state.core.path_table.insert(sym, PathEntry::new(path));
        } else {
            status = ExitStatus::FAILURE;
        }
    }

    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(status)
}

fn builtin_hash_bash<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut clear_table = false;
    let mut delete_mode = false;
    let mut list_reusable = false;
    let mut print_targets = false;
    let mut custom_path: Option<SmallBytes> = None;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'r' => clear_table = true,
            b'd' => delete_mode = true,
            b'l' => list_reusable = true,
            b't' => print_targets = true,
            b'p' => match fp.take_arg_or_err(state, world, "hash", b'p') {
                Ok(p) => custom_path = Some(SmallBytes::from_slice(p)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "hash", c)),
        }
    }
    if !state.get_bash_option("hashall").unwrap_or(true) {
        write_builtin_stderr(state, world, "hash", "hashing disabled");
        return Ok(ExitStatus::FAILURE);
    }
    if clear_table {
        state.core.path_table.clear();
    }
    let rest = fp.rest();
    if rest.is_empty() {
        if clear_table && !list_reusable {
            return Ok(ExitStatus::SUCCESS);
        }
        if delete_mode {
            write_builtin_stderr(state, world, "hash", "-d: option requires an argument");
            return Ok(ExitStatus::FAILURE);
        }
        if print_targets {
            write_builtin_stderr(state, world, "hash", "-t: option requires an argument");
            return Ok(ExitStatus::FAILURE);
        }
        let mut items: Vec<(u32, &[u8], &[u8])> = state
            .core
            .path_table
            .iter()
            .filter_map(|(&sym, entry)| {
                let n = state.core.interner.try_resolve(sym)?;
                Some((entry.hits, n, entry.path.as_bytes()))
            })
            .collect();
        if items.is_empty() {
            if !list_reusable {
                write_all_fd(world, Fd::STDERR, b"hash: hash table empty\n")?;
            }
            return Ok(ExitStatus::SUCCESS);
        }
        if list_reusable {
            items.sort_unstable_by_key(|&(_, name, path)| (name, path));
        } else {
            let mask = (osh_state::bash_hash::effective_buckets(
                osh_state::bash_hash::FILENAME_HASH_BUCKETS,
                items.len(),
            ) - 1) as u32;
            items.sort_unstable_by(|&(_, na, _), &(_, nb, _)| {
                let ba = osh_state::bash_hash::hash_string(na) & mask;
                let bb = osh_state::bash_hash::hash_string(nb) & mask;
                ba.cmp(&bb).then_with(|| na.cmp(nb))
            });
        }
        let mut out = Vec::new();
        if !list_reusable {
            out.extend_from_slice(b"hits\tcommand\n");
        }
        for (hits, k, v) in items {
            if list_reusable {
                out.extend_from_slice(b"builtin hash -p ");
                out.extend_from_slice(v);
                out.push(b' ');
                out.extend_from_slice(k);
                out.push(b'\n');
            } else {
                out.extend_from_slice(format!("{hits:4}\t").as_bytes());
                out.extend_from_slice(v);
                out.push(b'\n');
            }
        }
        if !out.is_empty() {
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    let mut out = Vec::new();
    for arg in rest {
        let name = arg.as_bytes();
        if delete_mode {
            if let Some(sym) = state.core.interner.lookup(name)
                && state.core.path_table.remove(&sym).is_some()
            {
                continue;
            }
            write_builtin_stderr(
                state,
                world,
                "hash",
                &format!("{}: not found", String::from_utf8_lossy(name)),
            );
            status = ExitStatus::FAILURE;
        } else if print_targets {
            if let Some(sym) = state.core.interner.lookup(name)
                && let Some(entry) = state.core.path_table.get(&sym)
            {
                let path = &entry.path;
                if list_reusable {
                    out.extend_from_slice(b"builtin hash -p ");
                    out.extend_from_slice(path.as_bytes());
                    out.push(b' ');
                    out.extend_from_slice(name);
                    out.push(b'\n');
                } else {
                    if rest.len() > 1 {
                        out.extend_from_slice(name);
                        out.push(b'\t');
                    }
                    out.extend_from_slice(path.as_bytes());
                    out.push(b'\n');
                }
            } else {
                write_builtin_stderr(
                    state,
                    world,
                    "hash",
                    &format!("{}: not found", String::from_utf8_lossy(name)),
                );
                status = ExitStatus::FAILURE;
            }
        } else if let Some(ref p) = custom_path {
            if state.core.options.get(osh_core::OptId::Restricted) {
                if p.as_bytes().contains(&b'/') {
                    write_builtin_stderr(
                        state,
                        world,
                        "hash",
                        &format!("{}: restricted", String::from_utf8_lossy(p.as_bytes())),
                    );
                    status = ExitStatus::FAILURE;
                    continue;
                }
                if let Some(resolved) = resolve_path_exec(state, world, p.as_bytes(), None) {
                    let sym = state.intern(name);
                    state.core.path_table.insert(sym, PathEntry::new(resolved));
                } else {
                    write_builtin_stderr(
                        state,
                        world,
                        "hash",
                        &format!("{}: not found", String::from_utf8_lossy(p.as_bytes())),
                    );
                    status = ExitStatus::FAILURE;
                }
                continue;
            }
            if let Ok(nfb) = NulFreeBytes::new(p.as_bytes()) {
                if world.stat(&nfb).is_ok_and(|m| m.is_dir) {
                    write_builtin_stderr(
                        state,
                        world,
                        "hash",
                        &format!("{}: Is a directory", String::from_utf8_lossy(p.as_bytes())),
                    );
                    status = ExitStatus::FAILURE;
                    continue;
                }
                let sym = state.intern(name);
                state.core.path_table.insert(sym, PathEntry::new(nfb));
            }
        } else if let Some(path) = resolve_path_exec(state, world, name, None) {
            let sym = state.intern(name);
            state.core.path_table.insert(sym, PathEntry::new(path));
        } else {
            write_builtin_stderr(
                state,
                world,
                "hash",
                &format!("{}: not found", String::from_utf8_lossy(name)),
            );
            status = ExitStatus::FAILURE;
        }
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(status)
}

fn print_hash_entries<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    dir_mode: bool,
    list_cmd: bool,
    pat: Option<&osh_pattern::CompiledPattern>,
) -> Result<ExitStatus, VmError> {
    let mut items: Vec<(&[u8], &[u8])> = if dir_mode {
        state
            .session
            .named_dirs
            .iter()
            .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
            .collect()
    } else {
        state
            .core
            .path_table
            .iter()
            .filter_map(|(&sym, entry)| {
                let n = state.core.interner.try_resolve(sym)?;
                Some((n, entry.path.as_bytes()))
            })
            .collect()
    };
    if let Some(p) = pat {
        items.retain(|(k, _)| p.is_match(k));
    }
    items.sort_unstable_by_key(|(k, _)| *k);
    let mut out = Vec::new();
    for (k, v) in &items {
        format_hash_line(k, v, dir_mode, list_cmd, &mut out);
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(ExitStatus::SUCCESS)
}

fn format_hash_line(k: &[u8], v: &[u8], dir_mode: bool, list_cmd: bool, out: &mut Vec<u8>) {
    if list_cmd {
        out.extend_from_slice(if dir_mode { b"hash -d " } else { b"hash " });
        out.extend_from_slice(&quote_zsh_minimal(k));
        out.push(b'=');
        out.extend_from_slice(&quote_zsh_minimal(v));
    } else {
        out.extend_from_slice(k);
        out.push(b'=');
        out.extend_from_slice(v);
    }
    out.push(b'\n');
}

/// `rehash`
pub(crate) fn builtin_rehash<W: OsWorld>(
    _args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.core.path_table.clear();
    Ok(ExitStatus::SUCCESS)
}

/// `unhash [-dm] name ...`
pub(crate) fn builtin_unhash<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut dir_mode = false;
    let mut pattern_mode = false;
    let mut fp = FlagParser::new(args).with_single_dash();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'd' => dir_mode = true,
            b'm' => pattern_mode = true,
            b'a' | b'f' | b's' => {}
            _ => return Ok(fp.bad_option(state, world, "unhash", c)),
        }
    }

    let opts = PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase());

    for arg in fp.rest() {
        let raw = arg.as_bytes();
        if dir_mode {
            if pattern_mode {
                let pat = compile_pattern_bytes(raw, opts);
                state
                    .session
                    .named_dirs
                    .retain(|k, _| !pat.is_match(k.as_bytes()));
            } else {
                state.session.named_dirs.remove(raw);
            }
        } else if pattern_mode {
            let pat = compile_pattern_bytes(raw, opts);
            let matching: Vec<_> = state
                .core
                .path_table
                .keys()
                .copied()
                .filter(|&sym| {
                    state
                        .core
                        .interner
                        .try_resolve(sym)
                        .is_some_and(|n| pat.is_match(n))
                })
                .collect();
            for sym in matching {
                state.core.path_table.remove(&sym);
            }
        } else if let Some(sym) = state.core.interner.lookup(raw) {
            state.core.path_table.remove(&sym);
        }
    }
    Ok(ExitStatus::SUCCESS)
}
