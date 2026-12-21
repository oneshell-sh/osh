//! Bash programmable completion builtins: `complete` and `compopt`.

use std::cmp::Reverse;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::bash_hash::{effective_buckets, hash_string};
use osh_state::{BashCompletionSpec, BashCompletions, ShellState, is_valid_compopt};

/// Bucket count used by GNU Bash `pcomplete.c::prog_completes`.
const PROGCOMP_HASH_BUCKETS: usize = 512;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::usage::report_usage;
use crate::util::{write_all_fd, write_builtin_stderr};

#[derive(Default)]
struct SpecialTargets {
    default: bool,
    empty: bool,
    initial: bool,
}

impl SpecialTargets {
    const fn any(&self) -> bool {
        self.default || self.empty || self.initial
    }
}

/// `complete [-abcdefgjksuv] [-pr] [-DEI] [-o option] [-A action] [-G globpat]`
/// `         [-W wordlist] [-F function] [-C command] [-X filterpat] [-P prefix] [-S suffix] [name ...]`
pub(crate) fn builtin_complete<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        return print_all_specs(state, world);
    }
    let mut spec = BashCompletionSpec::default();
    let mut has_spec_item = false;
    let mut print_mode = false;
    let mut remove_mode = false;
    let mut targets = SpecialTargets::default();
    let mut fp = FlagParser::new(args);

    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' | b'b' | b'c' | b'd' | b'e' | b'f' | b'g' | b'j' | b'k' | b's' | b'u' | b'v' => {
                spec.flags.insert(c);
                has_spec_item = true;
            }
            b'p' => print_mode = true,
            b'r' => remove_mode = true,
            b'D' => targets.default = true,
            b'E' => targets.empty = true,
            b'I' => targets.initial = true,
            b'o' => {
                let opt = match fp.take_arg_or_err(state, world, "complete", b'o') {
                    Ok(o) => o,
                    Err(st) => return Ok(st),
                };
                if !validate_compopt("complete", opt, state, world) {
                    return Ok(ExitStatus::MISUSE);
                }
                spec.options.insert(SmallBytes::from_slice(opt));
                has_spec_item = true;
            }
            b'A' => {
                let action = match fp.take_arg_or_err(state, world, "complete", b'A') {
                    Ok(a) => a,
                    Err(st) => return Ok(st),
                };
                if !crate::bash_ext::is_valid_compgen_action(action) {
                    let msg = format!("{}: invalid action name", String::from_utf8_lossy(action));
                    write_builtin_stderr(state, world, "complete", &msg);
                    return Ok(ExitStatus::MISUSE);
                }
                spec.actions.push(SmallBytes::from_slice(action));
                has_spec_item = true;
            }
            b'G' => {
                let val = match fp.take_arg_or_err(state, world, "complete", b'G') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                spec.globpat = Some(SmallBytes::from_slice(val));
                has_spec_item = true;
            }
            b'W' => {
                let val = match fp.take_arg_or_err(state, world, "complete", b'W') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                spec.wordlist = Some(SmallBytes::from_slice(val));
                has_spec_item = true;
            }
            b'F' => {
                let val = match fp.take_arg_or_err(state, world, "complete", b'F') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                spec.function = Some(SmallBytes::from_slice(val));
                has_spec_item = true;
            }
            b'C' => {
                let val = match fp.take_arg_or_err(state, world, "complete", b'C') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                spec.command = Some(SmallBytes::from_slice(val));
                has_spec_item = true;
            }
            b'X' => {
                let val = match fp.take_arg_or_err(state, world, "complete", b'X') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                spec.filterpat = Some(SmallBytes::from_slice(val));
                has_spec_item = true;
            }
            b'P' => {
                let val = match fp.take_arg_or_err(state, world, "complete", b'P') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                spec.prefix = Some(SmallBytes::from_slice(val));
                has_spec_item = true;
            }
            b'S' => {
                let val = match fp.take_arg_or_err(state, world, "complete", b'S') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                spec.suffix = Some(SmallBytes::from_slice(val));
                has_spec_item = true;
            }
            _ => return Ok(fp.bad_option(state, world, "complete", c)),
        }
    }

    let names = fp.rest();
    if remove_mode {
        return Ok(remove_specs(state, world, &targets, names));
    }
    if print_mode || (!has_spec_item && (!names.is_empty() || !targets.any())) {
        return print_selected_specs(state, world, &targets, names);
    }
    if !names.is_empty() || targets.any() {
        let table = &mut state.ensure_completion_mut().bash;
        if targets.default {
            table.default_spec = Some(spec.clone());
        }
        if targets.empty {
            table.empty_spec = Some(spec.clone());
        }
        if targets.initial {
            table.initial_spec = Some(spec.clone());
        }
        for name in names {
            table.insert(name.clone(), spec.clone());
        }
        return Ok(ExitStatus::SUCCESS);
    }
    Ok(report_usage("complete", state, world))
}

/// `compopt [-o|+o option] [-DEI] [name ...]`
pub(crate) fn builtin_compopt<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut updates: Vec<(SmallBytes, bool)> = Vec::new();
    let mut targets = SpecialTargets::default();
    let mut fp = FlagParser::new(args).with_plus();

    while let Some((is_plus, c)) = fp.next_flag() {
        match c {
            b'o' => {
                let opt = match fp.take_arg_or_err(state, world, "compopt", b'o') {
                    Ok(o) => o,
                    Err(st) => return Ok(st),
                };
                if !validate_compopt("compopt", opt, state, world) {
                    return Ok(ExitStatus::MISUSE);
                }
                updates.push((SmallBytes::from_slice(opt), !is_plus));
            }
            b'D' if !is_plus => targets.default = true,
            b'E' if !is_plus => targets.empty = true,
            b'I' if !is_plus => targets.initial = true,
            _ => return Ok(fp.bad_option(state, world, "compopt", c)),
        }
    }

    let names = fp.rest();
    if names.is_empty() && !targets.any() {
        if let Some(active_opts) = state.ensure_completion_mut().bash.active_compopt.as_mut() {
            for (opt, enable) in &updates {
                if *enable {
                    active_opts.insert(opt.clone());
                } else {
                    active_opts.remove(opt);
                }
            }
            return Ok(ExitStatus::SUCCESS);
        }
        write_builtin_stderr(
            state,
            world,
            "compopt",
            "not currently executing completion function",
        );
        return Ok(ExitStatus::FAILURE);
    }

    let mut status = ExitStatus::SUCCESS;
    let mut missing: Vec<String> = Vec::new();
    {
        let table = &mut state.ensure_completion_mut().bash;
        let apply = |spec: &mut BashCompletionSpec| {
            for (opt, enable) in &updates {
                if *enable {
                    spec.options.insert(opt.clone());
                } else {
                    spec.options.remove(opt);
                }
            }
        };
        if targets.default {
            match table.default_spec.as_mut() {
                Some(s) => apply(s),
                None => missing.push("-D: no completion specification".to_owned()),
            }
        }
        if targets.empty {
            match table.empty_spec.as_mut() {
                Some(s) => apply(s),
                None => missing.push("-E: no completion specification".to_owned()),
            }
        }
        if targets.initial {
            match table.initial_spec.as_mut() {
                Some(s) => apply(s),
                None => missing.push("-I: no completion specification".to_owned()),
            }
        }
        for name in names {
            match table.get_mut(name.as_bytes()) {
                Some(s) => apply(s),
                None => missing.push(format!(
                    "{}: no completion specification",
                    String::from_utf8_lossy(name.as_bytes())
                )),
            }
        }
    }
    for msg in missing {
        write_builtin_stderr(state, world, "compopt", &msg);
        status = ExitStatus::FAILURE;
    }
    Ok(status)
}

pub(crate) fn validate_compopt<W: OsWorld>(
    builtin: &str,
    opt: &[u8],
    state: &ShellState,
    world: &mut W,
) -> bool {
    if is_valid_compopt(opt) {
        return true;
    }
    let msg = format!("{}: invalid option name", String::from_utf8_lossy(opt));
    write_builtin_stderr(state, world, builtin, &msg);
    false
}

fn remove_specs<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    targets: &SpecialTargets,
    names: &[SmallBytes],
) -> ExitStatus {
    if names.is_empty() && !targets.any() {
        state.ensure_completion_mut().bash = BashCompletions::default();
        return ExitStatus::SUCCESS;
    }
    let mut status = ExitStatus::SUCCESS;
    let mut missing: Vec<String> = Vec::new();
    {
        let table = &mut state.ensure_completion_mut().bash;
        if targets.default && table.default_spec.take().is_none() {
            missing.push("-D: no completion specification".to_owned());
        }
        if targets.empty && table.empty_spec.take().is_none() {
            missing.push("-E: no completion specification".to_owned());
        }
        if targets.initial && table.initial_spec.take().is_none() {
            missing.push("-I: no completion specification".to_owned());
        }
        for name in names {
            if !table.remove(name.as_bytes()) {
                missing.push(format!(
                    "{}: no completion specification",
                    String::from_utf8_lossy(name.as_bytes())
                ));
            }
        }
    }
    for msg in missing {
        write_builtin_stderr(state, world, "complete", &msg);
        status = ExitStatus::FAILURE;
    }
    status
}

fn print_all_specs<W: OsWorld>(state: &ShellState, world: &mut W) -> Result<ExitStatus, VmError> {
    let Some(comp) = state.completion_ref() else {
        return Ok(ExitStatus::SUCCESS);
    };
    let table = &comp.bash;
    let mut out = Vec::new();
    let mut ordered: Vec<(&SmallBytes, &BashCompletionSpec)> = table.commands.iter().collect();
    if ordered.len() > 1 {
        let mask = (effective_buckets(PROGCOMP_HASH_BUCKETS, ordered.len()) - 1) as u32;
        ordered.sort_unstable_by_key(|(name, _)| {
            let bucket = hash_string(name.as_bytes()) & mask;
            let seq = table.insert_order.get(*name).copied().unwrap_or(0);
            (bucket, Reverse(seq))
        });
    }
    for (name, spec) in ordered {
        format_spec(&mut out, spec, Some(name.as_bytes()), None);
    }
    if let Some(ref spec) = table.default_spec {
        format_spec(&mut out, spec, None, Some(b"-D"));
    }
    if let Some(ref spec) = table.empty_spec {
        format_spec(&mut out, spec, None, Some(b"-E"));
    }
    if let Some(ref spec) = table.initial_spec {
        format_spec(&mut out, spec, None, Some(b"-I"));
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(ExitStatus::SUCCESS)
}

fn print_selected_specs<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    targets: &SpecialTargets,
    names: &[SmallBytes],
) -> Result<ExitStatus, VmError> {
    if names.is_empty() && !targets.any() {
        return print_all_specs(state, world);
    }
    let mut out = Vec::new();
    let mut status = ExitStatus::SUCCESS;
    let empty_table = BashCompletions::default();
    let table = state.completion_ref().map_or(&empty_table, |c| &c.bash);
    if targets.default {
        match table.default_spec.as_ref() {
            Some(spec) => format_spec(&mut out, spec, None, Some(b"-D")),
            None => {
                write_builtin_stderr(state, world, "complete", "-D: no completion specification");
                status = ExitStatus::FAILURE;
            }
        }
    }
    if targets.empty {
        match table.empty_spec.as_ref() {
            Some(spec) => format_spec(&mut out, spec, None, Some(b"-E")),
            None => {
                write_builtin_stderr(state, world, "complete", "-E: no completion specification");
                status = ExitStatus::FAILURE;
            }
        }
    }
    if targets.initial {
        match table.initial_spec.as_ref() {
            Some(spec) => format_spec(&mut out, spec, None, Some(b"-I")),
            None => {
                write_builtin_stderr(state, world, "complete", "-I: no completion specification");
                status = ExitStatus::FAILURE;
            }
        }
    }
    for name in names {
        match table.get(name.as_bytes()) {
            Some(spec) => format_spec(&mut out, spec, Some(name.as_bytes()), None),
            None => {
                let msg = format!(
                    "{}: no completion specification",
                    String::from_utf8_lossy(name.as_bytes())
                );
                write_builtin_stderr(state, world, "complete", &msg);
                status = ExitStatus::FAILURE;
            }
        }
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(status)
}

fn format_spec(
    out: &mut Vec<u8>,
    spec: &BashCompletionSpec,
    name: Option<&[u8]>,
    special_flag: Option<&[u8]>,
) {
    out.extend_from_slice(b"complete");
    for opt in &spec.options {
        out.extend_from_slice(b" -o ");
        out.extend_from_slice(opt.as_bytes());
    }
    for &f in &spec.flags {
        out.extend_from_slice(b" -");
        out.push(f);
    }
    for action in &spec.actions {
        out.extend_from_slice(b" -A ");
        push_bash_quoted(out, action.as_bytes());
    }
    for (flag, val) in [
        (b"-G".as_slice(), spec.globpat.as_ref()),
        (b"-W".as_slice(), spec.wordlist.as_ref()),
        (b"-F".as_slice(), spec.function.as_ref()),
        (b"-C".as_slice(), spec.command.as_ref()),
        (b"-X".as_slice(), spec.filterpat.as_ref()),
        (b"-P".as_slice(), spec.prefix.as_ref()),
        (b"-S".as_slice(), spec.suffix.as_ref()),
    ] {
        if let Some(v) = val {
            out.push(b' ');
            out.extend_from_slice(flag);
            out.push(b' ');
            push_bash_quoted(out, v.as_bytes());
        }
    }
    if let Some(sf) = special_flag {
        out.push(b' ');
        out.extend_from_slice(sf);
    }
    if let Some(n) = name {
        out.push(b' ');
        push_bash_quoted(out, n);
    }
    out.push(b'\n');
}

fn push_bash_quoted(out: &mut Vec<u8>, raw: &[u8]) {
    let safe = !raw.is_empty()
        && raw.iter().all(|&b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b',')
        });
    if safe {
        out.extend_from_slice(raw);
        return;
    }
    out.push(b'\'');
    for &b in raw {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
}
