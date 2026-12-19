//! Bash 5.x builtins: `shopt`, `mapfile` / `readarray`.

use osh_core::{ArrayBase, ExitStatus, Fd, NulPolicy, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{InPlaceOutcome, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{ControlFlow, EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr};

/// Bash `set -o` option names exposed by `shopt -o`.
const SET_O_NAMES: &[(&str, &str)] = &[
    ("allexport", "allexport"),
    ("braceexpand", "braceexpand"),
    ("errexit", "errexit"),
    ("hashall", "hashall"),
    ("interactive-comments", "interactivecomments"),
    ("monitor", "monitor"),
    ("noclobber", "noclobber"),
    ("noexec", "noexec"),
    ("noglob", "noglob"),
    ("nounset", "nounset"),
    ("pipefail", "pipefail"),
    ("posix", "posixbuiltins"),
    ("verbose", "verbose"),
    ("xtrace", "xtrace"),
];

/// `shopt [-pqsu] [-o] [optname ...]`
pub(crate) fn builtin_shopt<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut set_mode = false;
    let mut unset_mode = false;
    let mut quiet = false;
    let mut print_reusable = false;
    let mut use_set_o = false;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b's' => set_mode = true,
            b'u' => unset_mode = true,
            b'q' => quiet = true,
            b'p' => print_reusable = true,
            b'o' => use_set_o = true,
            _ => return Ok(fp.bad_option(state, world, "shopt", c)),
        }
    }
    if set_mode && unset_mode {
        write_builtin_stderr(
            state,
            world,
            "shopt",
            "cannot set and unset shell options simultaneously",
        );
        return Ok(ExitStatus::FAILURE);
    }

    let names = fp.rest();
    if names.is_empty() {
        return list_shopts(
            state,
            world,
            set_mode,
            unset_mode,
            quiet,
            print_reusable,
            use_set_o,
        );
    }

    let mut status = ExitStatus::SUCCESS;
    for raw_name in names {
        let Ok(name) = std::str::from_utf8(raw_name.as_bytes()) else {
            write_builtin_stderr(state, world, "shopt", "invalid shell option name");
            status = ExitStatus::FAILURE;
            continue;
        };
        if set_mode || unset_mode {
            let val = set_mode;
            let res = if use_set_o {
                set_o_option(state, name, val)
            } else {
                state.set_bash_shopt(name, val)
            };
            if let Err(msg) = res {
                write_builtin_stderr(state, world, "shopt", &msg);
                status = ExitStatus::FAILURE;
            }
        } else {
            let cur = if use_set_o {
                get_o_option(state, name)
            } else {
                state.get_bash_shopt(name)
            };
            match cur {
                Some(on) => {
                    if !quiet {
                        print_one_shopt(world, name, on, print_reusable, use_set_o)?;
                    }
                    if !on {
                        status = ExitStatus::FAILURE;
                    }
                }
                None => {
                    write_builtin_stderr(
                        state,
                        world,
                        "shopt",
                        &format!("{name}: invalid shell option name"),
                    );
                    status = ExitStatus::FAILURE;
                }
            }
        }
    }
    Ok(status)
}

fn list_shopts<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    only_on: bool,
    only_off: bool,
    quiet: bool,
    reusable: bool,
    use_set_o: bool,
) -> Result<ExitStatus, VmError> {
    if quiet {
        return Ok(ExitStatus::SUCCESS);
    }
    if use_set_o {
        for &(display, _) in SET_O_NAMES {
            let on = get_o_option(state, display).unwrap_or(false);
            if (only_on && !on) || (only_off && on) {
                continue;
            }
            print_one_shopt(world, display, on, reusable, true)?;
        }
        return Ok(ExitStatus::SUCCESS);
    }
    for (name, on) in state.list_bash_shopts() {
        if (only_on && !on) || (only_off && on) {
            continue;
        }
        print_one_shopt(world, name, on, reusable, false)?;
    }
    Ok(ExitStatus::SUCCESS)
}

fn print_one_shopt<W: OsWorld>(
    world: &mut W,
    name: &str,
    on: bool,
    reusable: bool,
    use_set_o: bool,
) -> Result<(), VmError> {
    let line = if reusable {
        if use_set_o {
            let flag = if on { "-o" } else { "+o" };
            format!("set {flag} {name}\n")
        } else {
            let flag = if on { "-s" } else { "-u" };
            format!("shopt {flag} {name}\n")
        }
    } else {
        let state_str = if on { "on" } else { "off" };
        format!("{name:<16}\t{state_str}\n")
    };
    write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
    Ok(())
}

fn resolve_set_o_name(name: &str) -> Option<&'static str> {
    SET_O_NAMES
        .iter()
        .find(|&&(disp, _)| disp == name)
        .map(|&(_, zsh)| zsh)
}

fn get_o_option(state: &ShellState, name: &str) -> Option<bool> {
    if name == "noglob" {
        return state.get_zsh_option("glob").map(|g| !g);
    }
    if name == "noexec" {
        return Some(state.no_exec);
    }
    if name == "noclobber" {
        return Some(state.policy.noclobber);
    }
    if name == "nounset" {
        return Some(state.policy.nounset);
    }
    let mapped = resolve_set_o_name(name)?;
    state.get_zsh_option(mapped)
}

fn set_o_option(state: &mut ShellState, name: &str, val: bool) -> Result<(), String> {
    if name == "noglob" {
        return state
            .set_zsh_option("glob", !val)
            .map_err(|e| e.to_string());
    }
    if name == "noexec" {
        state.no_exec = val;
        return Ok(());
    }
    if name == "noclobber" {
        state.policy_mut().noclobber = val;
        state.sync_hot_options();
        return Ok(());
    }
    if name == "nounset" {
        state.policy_mut().nounset = val;
        return Ok(());
    }
    let Some(mapped) = resolve_set_o_name(name) else {
        return Err(format!("{name}: invalid option name"));
    };
    state.set_zsh_option(mapped, val).map_err(|e| e.to_string())
}

/// `mapfile` / `readarray` (`[-d delim] [-n count] [-O origin] [-s count] [-t] [-u fd] [-C cb] [-c quantum] [array]`)
pub(crate) fn builtin_mapfile<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut delim: u8 = b'\n';
    let mut max_lines: Option<usize> = None;
    let mut origin: Option<usize> = None;
    let mut skip_lines: usize = 0;
    let mut strip_delim = false;
    let mut in_fd = Fd::STDIN;
    let mut callback: Option<SmallBytes> = None;
    let mut quantum: usize = 5000;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b't' => strip_delim = true,
            b'd' => match fp.take_arg_or_err(state, world, "mapfile", b'd') {
                Ok(raw) => delim = raw.first().copied().unwrap_or(0),
                Err(st) => return Ok(st),
            },
            b'n' => match fp.take_arg_or_err(state, world, "mapfile", b'n') {
                Ok(raw) => match parse_int_arg(raw) {
                    Some(v) if v >= 0 => {
                        max_lines = (v > 0).then_some(v as usize);
                    }
                    _ => {
                        write_builtin_stderr(state, world, "mapfile", "invalid line count");
                        return Ok(ExitStatus::FAILURE);
                    }
                },
                Err(st) => return Ok(st),
            },
            b's' => match fp.take_arg_or_err(state, world, "mapfile", b's') {
                Ok(raw) => match parse_int_arg(raw) {
                    Some(v) if v >= 0 => skip_lines = v as usize,
                    _ => {
                        write_builtin_stderr(state, world, "mapfile", "invalid skip count");
                        return Ok(ExitStatus::FAILURE);
                    }
                },
                Err(st) => return Ok(st),
            },
            b'O' => match fp.take_arg_or_err(state, world, "mapfile", b'O') {
                Ok(raw) => match parse_int_arg(raw) {
                    Some(v) if v >= 0 => origin = Some(v as usize),
                    _ => {
                        write_builtin_stderr(state, world, "mapfile", "invalid array origin");
                        return Ok(ExitStatus::FAILURE);
                    }
                },
                Err(st) => return Ok(st),
            },
            b'u' => match fp.take_fd(state, world, "mapfile", b'u') {
                Ok(fd) => in_fd = fd,
                Err(st) => return Ok(st),
            },
            b'c' => match fp.take_arg_or_err(state, world, "mapfile", b'c') {
                Ok(raw) => match parse_int_arg(raw) {
                    Some(v) if v > 0 => quantum = v as usize,
                    _ => {
                        write_builtin_stderr(state, world, "mapfile", "invalid callback quantum");
                        return Ok(ExitStatus::FAILURE);
                    }
                },
                Err(st) => return Ok(st),
            },
            b'C' => match fp.take_arg_or_err(state, world, "mapfile", b'C') {
                Ok(raw) => callback = Some(SmallBytes::from_slice(raw)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "mapfile", c)),
        }
    }

    let target_name = fp
        .rest()
        .first()
        .map_or(b"MAPFILE".as_slice(), SmallBytes::as_bytes);
    if !is_valid_ident(target_name) {
        write_builtin_stderr(
            state,
            world,
            "mapfile",
            &format!(
                "`{}': not a valid identifier",
                String::from_utf8_lossy(target_name)
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }

    // Phase 1 (zero-side-effect preflight): validate target writability (including readonly
    // variables, nameref chains, and associative-array targets) and input FD openness BEFORE
    // consuming any stream bytes or mutating the destination array.
    let sym = state.intern(target_name);
    let existing_slot =
        match state
            .scopes
            .check_writable(sym, AssignScope::Array, state.policy.scope_mode)
        {
            Ok(slot) => slot,
            Err(err) => {
                write_builtin_stderr(
                    state,
                    world,
                    "mapfile",
                    &err.format_with_interner(&state.interner),
                );
                return Ok(ExitStatus::FAILURE);
            }
        };
    if existing_slot.is_some_and(|slot| {
        slot.flags.contains(VarFlags::ASSOC) || matches!(slot.value, Some(Value::AssocArray(_)))
    }) {
        write_builtin_stderr(
            state,
            world,
            "mapfile",
            &format!(
                "{}: cannot assign to associative array",
                String::from_utf8_lossy(target_name)
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    match world.dup_high_cloexec(in_fd, Fd::new(10).unwrap_or(Fd::STDERR)) {
        Ok(probe) => {
            let _ = world.close_fd(probe);
        }
        Err(e) => {
            write_builtin_stderr(
                state,
                world,
                "mapfile",
                &format!("{}: invalid file descriptor: {e}", in_fd.as_raw()),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }

    let init_policy = state.policy.clone();
    let mut cleared = origin.is_some();
    let clear_target = |state: &mut ShellState, cleared: &mut bool| -> Result<(), VmError> {
        if !*cleared {
            state.scopes.set_var(
                sym,
                Value::indexed(Vec::new(), state.policy.sparse_arrays),
                AssignScope::Array,
                &init_policy,
            )?;
            *cleared = true;
        }
        Ok(())
    };

    if max_lines == Some(0) {
        clear_target(state, &mut cleared)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let start_idx = origin.unwrap_or(0);
    let mut skipped = 0usize;
    let mut lines_stored = 0usize;
    let mut buf = [0u8; 1];
    let mut line = Vec::new();
    loop {
        if let Some(limit) = max_lines
            && lines_stored >= limit
        {
            break;
        }
        match world.read_fd(in_fd, &mut buf) {
            Ok(0) => {
                clear_target(state, &mut cleared)?;
                if !line.is_empty() && skipped >= skip_lines {
                    deliver_mapfile_line(
                        state,
                        world,
                        host,
                        sym,
                        start_idx,
                        &mut lines_stored,
                        callback.as_ref(),
                        quantum,
                        SmallBytes::from(std::mem::take(&mut line)),
                    )?;
                }
                break;
            }
            Ok(_) => {
                clear_target(state, &mut cleared)?;
                let b = buf[0];
                if b == delim {
                    if !strip_delim {
                        line.push(b);
                    }
                    if skipped < skip_lines {
                        skipped += 1;
                        line.clear();
                    } else {
                        deliver_mapfile_line(
                            state,
                            world,
                            host,
                            sym,
                            start_idx,
                            &mut lines_stored,
                            callback.as_ref(),
                            quantum,
                            SmallBytes::from(std::mem::take(&mut line)),
                        )?;
                    }
                } else {
                    line.push(b);
                }
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => {
                write_builtin_stderr(state, world, "mapfile", &format!("read error: {e}"));
                return Ok(ExitStatus::FAILURE);
            }
        }
    }

    Ok(ExitStatus::SUCCESS)
}

#[allow(
    clippy::too_many_arguments,
    reason = "incremental mapfile line delivery invokes optional callback before assigning element"
)]
fn deliver_mapfile_line<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    sym: Symbol,
    start_idx: usize,
    lines_stored: &mut usize,
    callback: Option<&SmallBytes>,
    quantum: usize,
    item: SmallBytes,
) -> Result<(), VmError> {
    let idx = start_idx + *lines_stored;
    let next_count = *lines_stored + 1;
    if let Some(cb) = callback
        && quantum > 0
        && next_count.is_multiple_of(quantum)
    {
        let mut cmd = cb.as_bytes().to_vec();
        cmd.push(b' ');
        cmd.extend_from_slice(idx.to_string().as_bytes());
        cmd.push(b' ');
        cmd.push(b'\'');
        for &b in item.as_bytes() {
            if b == b'\'' {
                cmd.extend_from_slice(b"'\\''");
            } else {
                cmd.push(b);
            }
        }
        cmd.push(b'\'');
        let dialect = state.policy.dialect;
        if let Err(err @ (VmError::Exit(_) | VmError::Control(ControlFlow::Exit(_)))) =
            host.eval_bytes(state, world, dialect, &cmd)
        {
            return Err(err);
        }
    }
    store_mapfile_elem(state, sym, idx, item)?;
    *lines_stored = next_count;
    Ok(())
}

fn store_mapfile_elem(
    state: &mut ShellState,
    sym: Symbol,
    idx: usize,
    item: SmallBytes,
) -> Result<(), VmError> {
    let policy = state.policy.clone();
    let item = if policy.nul_in_scalar == NulPolicy::StripSilent && item.as_bytes().contains(&0) {
        let stripped: Vec<u8> = item
            .as_bytes()
            .iter()
            .copied()
            .filter(|&b| b != 0)
            .collect();
        SmallBytes::from(stripped)
    } else {
        item
    };
    let index = i64::try_from(idx).unwrap_or(i64::MAX);
    let mut stored = Ok(());
    let mut item_opt = Some(item);
    let outcome = state
        .scopes
        .mutate_var_in_place(sym, AssignScope::Array, &policy, |val| {
            let Some(v) = item_opt.take() else {
                return false;
            };
            stored = val.set_indexed(index, ArrayBase::ZeroBased, v);
            true
        })?;
    stored?;
    if outcome == InPlaceOutcome::Fallback {
        let elems = state
            .scopes
            .get(sym, policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .map(Value::as_slice_elements)
            .unwrap_or_default();
        let mut arr = Value::indexed(elems, policy.sparse_arrays);
        if let Some(v) = item_opt {
            arr.set_indexed(index, ArrayBase::ZeroBased, v)?;
        }
        state
            .scopes
            .set_var(sym, arr, AssignScope::Array, &policy)?;
    }
    Ok(())
}
