//! Bash 5.x builtins: `shopt`, `mapfile` / `readarray`.

use osh_core::{ArrayBase, ExitStatus, Fd, NulPolicy, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{InPlaceOutcome, ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{BuiltinServices, ControlFlow, EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr};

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
    let mut shopt_changed = false;
    for raw_name in names {
        let Ok(name) = std::str::from_utf8(raw_name.as_bytes()) else {
            write_builtin_stderr(state, world, "shopt", "invalid shell option name");
            status = ExitStatus::FAILURE;
            continue;
        };
        if set_mode || unset_mode {
            let val = set_mode;
            let prev = if use_set_o {
                None
            } else {
                state.get_bash_shopt(name)
            };
            let res = if !use_set_o {
                state.set_bash_shopt(name, val)
            } else if state.set_bash_option(name, val) {
                Ok(())
            } else {
                Err(format!("{name}: invalid option name"))
            };
            match res {
                Ok(()) if !use_set_o => {
                    if prev != Some(val) {
                        shopt_changed = true;
                    }
                    sync_bash_compat_var(state, world, name, val);
                }
                Ok(()) => {}
                Err(msg) => {
                    write_builtin_stderr(state, world, "shopt", &msg);
                    status = ExitStatus::FAILURE;
                }
            }
        } else {
            let cur = if use_set_o {
                state.get_bash_option(name)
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
                    let kind = if use_set_o { "option" } else { "shell option" };
                    let message = format!("{name}: invalid {kind} name");
                    write_builtin_stderr(state, world, "shopt", &message);
                    status = ExitStatus::FAILURE;
                }
            }
        }
    }
    if shopt_changed {
        refresh_bashopts_var(state);
    }
    Ok(status)
}

fn compat_code(name: &str) -> Option<&'static str> {
    match name {
        "compat31" => Some("31"),
        "compat32" => Some("32"),
        "compat40" => Some("40"),
        "compat41" => Some("41"),
        "compat42" => Some("42"),
        "compat43" => Some("43"),
        "compat44" => Some("44"),
        _ => None,
    }
}

fn sync_bash_compat_var<W: OsWorld>(state: &mut ShellState, world: &mut W, name: &str, on: bool) {
    let Some(code) = compat_code(name) else {
        return;
    };
    let next = if on {
        code
    } else if [
        "compat31", "compat32", "compat40", "compat41", "compat42", "compat43", "compat44",
    ]
    .into_iter()
    .any(|opt| state.get_bash_shopt(opt) == Some(true))
    {
        return;
    } else {
        "53"
    };
    let sym = state.intern(b"BASH_COMPAT");
    if state
        .core
        .scopes
        .get(sym)
        .is_some_and(|s| s.flags.contains(VarFlags::READONLY))
    {
        crate::util::write_shell_stderr(state, world, "BASH_COMPAT: readonly variable");
        return;
    }
    let policy = state.core.options;
    let _ = state.core.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(next)),
        AssignScope::Default,
        &policy,
    );
}

fn refresh_bashopts_var(state: &mut ShellState) {
    let Some(sym) = state.core.interner.lookup(b"BASHOPTS") else {
        return;
    };
    let loc = (0..state.core.scopes.frames.len()).rev().find_map(|fi| {
        state.core.scopes.frames[fi].find_slot(sym).and_then(|si| {
            matches!(state.core.scopes.frames[fi].slots[si], ScopeCell::Slot(_)).then_some((fi, si))
        })
    });
    let Some((fi, si)) = loc else {
        return;
    };
    let joined: String = state
        .list_bash_shopts()
        .into_iter()
        .filter_map(|(n, on)| on.then_some(n))
        .collect::<Vec<_>>()
        .join(":");
    state.core.scopes.note_export_sym(sym);
    if let ScopeCell::Slot(ref mut slot) = state.core.scopes.frames[fi].slots[si] {
        slot.value = Some(Value::Scalar(SmallBytes::from(joined)));
        if slot.flags.contains(VarFlags::EXPORT) {
            state.core.scopes.mark_export_change(fi);
        }
    }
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
        let mut out = String::new();
        for (name, on) in state.list_bash_options() {
            if (only_on && !on) || (only_off && on) {
                continue;
            }
            out += &if reusable {
                format!("set {}o {name}\n", if on { '-' } else { '+' })
            } else {
                format!("{name:<15}\t{}\n", if on { "on" } else { "off" })
            };
        }
        write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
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
    let line = match (reusable, use_set_o) {
        (true, true) => format!("set {}o {name}\n", if on { '-' } else { '+' }),
        (true, false) => format!("shopt {} {name}\n", if on { "-s" } else { "-u" }),
        (false, _) => format!("{name:<20}\t{}\n", if on { "on" } else { "off" }),
    };
    write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
    Ok(())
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
    if target_name.is_empty() {
        write_builtin_stderr(state, world, "mapfile", "empty array variable name");
        return Ok(ExitStatus::MISUSE);
    }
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
    if let Ok((tsym, sub_opt, is_empty_nr, _)) = state
        .core
        .scopes
        .resolve_nameref_for_declare(sym, false, false)
    {
        if let Some(sub) = sub_opt {
            let base = state.core.interner.try_resolve(tsym).unwrap_or(target_name);
            write_builtin_stderr(
                state,
                world,
                "mapfile",
                &format!(
                    "`{}[{}]': not a valid identifier",
                    String::from_utf8_lossy(base),
                    String::from_utf8_lossy(sub.as_bytes()),
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if is_empty_nr {
            crate::util::write_shell_stderr(
                state,
                world,
                &format!(
                    "warning: {}: removing nameref attribute",
                    String::from_utf8_lossy(target_name)
                ),
            );
        }
    }
    let existing_slot = match state.core.scopes.check_writable(sym, AssignScope::Array) {
        Ok(slot) => slot,
        Err(err) => {
            write_builtin_stderr(state, world, "mapfile", &state.describe_error(&err));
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
            let reason = osh_sys::SysError::new(e.errno(), "").reason();
            write_builtin_stderr(
                state,
                world,
                "mapfile",
                &format!("{}: invalid file descriptor: {reason}", in_fd.as_raw()),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }

    let init_policy = state.core.options;
    let mut cleared = origin.is_some();
    let clear_target = |state: &mut ShellState, cleared: &mut bool| -> Result<(), VmError> {
        if !*cleared {
            state.core.scopes.set_var(
                sym,
                Value::indexed(Vec::new(), state.core.options.sparse_arrays()),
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
    let item = if state.core.options.nul_in_scalar() == NulPolicy::StripSilent
        && item.as_bytes().contains(&0)
    {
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
        let dialect = state.core.options.dialect;
        if let Err(err @ (VmError::Exit(_) | VmError::Control(ControlFlow::Exit(_)))) =
            host.eval_bytes(state, world, dialect, &cmd)
        {
            return Err(err);
        }
    }
    let item = BuiltinServices::element_text(sym, item, state, world, host)?;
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
    let policy = state.core.options;
    let index = i64::try_from(idx).unwrap_or(i64::MAX);
    let mut stored = Ok(());
    let mut item_opt = Some(item);
    let outcome = state.core.scopes.mutate_var_in_place(
        sym,
        AssignScope::Array,
        policy.allexport(),
        |val| {
            let Some(v) = item_opt.take() else {
                return false;
            };
            stored = val.set_indexed(index, ArrayBase::ZeroBased, v);
            true
        },
    )?;
    stored?;
    if outcome == InPlaceOutcome::Fallback {
        let elems = state
            .core
            .scopes
            .get(sym)
            .and_then(|s| s.value.as_ref())
            .map(Value::as_slice_elements)
            .unwrap_or_default();
        let mut arr = Value::indexed(elems, policy.sparse_arrays());
        if let Some(v) = item_opt {
            arr.set_indexed(index, ArrayBase::ZeroBased, v)?;
        }
        state
            .core
            .scopes
            .set_var(sym, arr, AssignScope::Array, &policy)?;
    }
    Ok(())
}
