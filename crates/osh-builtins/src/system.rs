//! Directory navigation and umask builtins (`cd`, `pwd`, `pushd`, `popd`, `dirs`, `umask`)
//! plus re-exports for command lookup, jobs, signals, `autoload`, and `zmodload`.

pub(crate) mod autoload_cmd;
mod bash_dirstack;
mod hash_cmd;
mod jobs;
mod kill;
mod lookup;
mod wait;

pub(crate) use autoload_cmd::builtin_autoload;
pub(crate) use bash_dirstack::{builtin_dirs, builtin_popd, builtin_pushd, builtin_umask};
pub(crate) use hash_cmd::{builtin_hash, builtin_rehash, builtin_unhash};
pub(crate) use jobs::{builtin_jobs, builtin_wait};
pub(crate) use kill::builtin_kill;
pub(crate) use lookup::{
    builtin_builtin, builtin_command, builtin_exec, builtin_precommand_mod, builtin_type,
    builtin_whence, builtin_where, builtin_which,
};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{Message, ShellState, Value, logical_cwd};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{get_var_scalar, is_valid_ident, write_all_fd, write_builtin_stderr};

#[derive(Copy, Clone, Default)]
pub(super) struct CdOpts {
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
    if state.core.options.get(osh_core::OptId::Restricted)
        || state.core.options.get(osh_core::OptId::Restricted)
    {
        write_builtin_stderr(state, world, "cd", "restricted");
        return Ok(ExitStatus::FAILURE);
    }
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let mut opts = CdOpts {
        physical: state.core.options.get(osh_core::OptId::ChaseLinks),
        ..CdOpts::default()
    };
    let mut fp = FlagParser::new(args);
    while fp.peek_raw().is_none_or(|b| {
        b == b"--"
            || (b.len() >= 2
                && b[0] == b'-'
                && (is_bash
                    || b[1..]
                        .iter()
                        .all(|c| matches!(c, b'q' | b's' | b'L' | b'P'))))
    }) {
        let Some((_, c)) = fp.next_flag() else {
            break;
        };
        match c {
            b'q' if !is_bash => opts.quiet = true,
            b's' if !is_bash => opts.no_symlinks = true,
            b'P' => opts.physical = true,
            b'L' => opts.physical = false,
            b'e' | b'@' if is_bash => {}
            _ if is_bash => return Ok(fp.bad_option(state, world, "cd", c)),
            _ => {}
        }
    }

    let rest = fp.rest();
    let current_pwd = logical_cwd(state, world);

    let target = match rest.len() {
        0 => match get_var_scalar(state, b"HOME") {
            Some(home) if !home.is_empty() => home,
            _ => {
                write_builtin_stderr(state, world, "cd", "HOME not set");
                return Ok(ExitStatus::FAILURE);
            }
        },
        1 if rest[0].as_bytes() == b"-" => {
            opts.print_dir = true;
            match get_var_scalar(state, b"OLDPWD") {
                Some(old) if !old.is_empty() => old,
                _ => {
                    write_builtin_stderr(state, world, "cd", "OLDPWD not set");
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        1 if !is_bash && bash_dirstack::parse_stack_offset(rest[0].as_bytes()).is_some() => {
            let Some((is_plus, n)) = bash_dirstack::parse_stack_offset(rest[0].as_bytes()) else {
                unreachable!("matched parse_stack_offset.is_some()")
            };
            let mut stack = bash_dirstack::build_stack(&current_pwd, state);
            if n >= stack.len() {
                write_builtin_stderr(state, world, "cd", "no such entry in dir stack");
                return Ok(ExitStatus::FAILURE);
            }
            let from_left = is_plus ^ state.core.options.get(osh_core::OptId::PushdMinus);
            let pos = if from_left { n } else { stack.len() - 1 - n };
            let target = stack.remove(pos);
            opts.print_dir = true;
            let status = change_directory(&target, opts, state, world, host)?;
            if status.is_success() {
                if state.core.options.get(osh_core::OptId::AutoPushd) {
                    state.session.dir_stack.clear();
                    for d in stack.into_iter().rev() {
                        push_dir_stack(state, d);
                    }
                } else if pos > 0 {
                    state.session.dir_stack.clear();
                    for d in stack.into_iter().skip(1).rev() {
                        state.session.dir_stack.push(d);
                    }
                }
            }
            return Ok(status);
        }
        1 => {
            let raw = rest[0].as_bytes();
            let eligible = !raw.is_empty()
                && !raw.starts_with(b"/")
                && !raw.starts_with(b"./")
                && !raw.starts_with(b"../")
                && raw != b"."
                && raw != b"..";
            let can_cdpath = eligible
                && (is_bash
                    || !NulFreeBytes::new(raw)
                        .is_ok_and(|p| world.stat(&p).is_ok_and(|m| m.is_dir)));
            if can_cdpath && let Some((found, used_nonempty)) = resolve_cdpath(state, world, raw) {
                if used_nonempty {
                    opts.print_dir = true;
                }
                found
            } else {
                rest[0].clone()
            }
        }
        2 if !is_bash => {
            let old_s = String::from_utf8_lossy(rest[0].as_bytes());
            let new_s = String::from_utf8_lossy(rest[1].as_bytes());
            let cur_s = String::from_utf8_lossy(current_pwd.as_bytes());
            if !cur_s.contains(old_s.as_ref()) {
                write_builtin_stderr(state, world, "cd", &format!("string not in pwd: {old_s}"));
                return Ok(ExitStatus::FAILURE);
            }
            opts.print_dir = true;
            SmallBytes::from(cur_s.replacen(old_s.as_ref(), new_s.as_ref(), 1))
        }
        _ => {
            write_builtin_stderr(state, world, "cd", "too many arguments");
            return Ok(ExitStatus::FAILURE);
        }
    };

    let status = change_directory(&target, opts, state, world, host)?;
    if status.is_success() && state.core.options.get(osh_core::OptId::AutoPushd) {
        push_dir_stack(state, current_pwd);
    }
    Ok(status)
}

fn resolve_cdpath<W: OsWorld>(
    state: &ShellState,
    world: &W,
    target: &[u8],
) -> Option<(SmallBytes, bool)> {
    let cdpath = get_var_scalar(state, b"CDPATH")?;
    if cdpath.is_empty() {
        return None;
    }
    for dir in cdpath.as_bytes().split(|&b| b == b':') {
        let mut cand = Vec::with_capacity(dir.len() + 1 + target.len());
        let nonempty = !dir.is_empty();
        if nonempty {
            cand.extend_from_slice(dir);
            if !cand.ends_with(b"/") {
                cand.push(b'/');
            }
        }
        cand.extend_from_slice(target);
        if let Ok(nfb) = NulFreeBytes::new(cand.as_slice())
            && world.stat(&nfb).is_ok_and(|m| m.is_dir)
        {
            return Some((SmallBytes::from(cand), nonempty));
        }
    }
    None
}

pub(super) fn push_dir_stack(state: &mut ShellState, dir: SmallBytes) {
    if state.core.options.get(osh_core::OptId::PushdIgnoreDups) {
        state.session.dir_stack.retain(|d| d != &dir);
    }
    state.session.dir_stack.push(dir);
}

fn change_directory<W: OsWorld>(
    target: &SmallBytes,
    opts: CdOpts,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    change_directory_as("cd", target, opts, state, world, host)
}

pub(super) fn change_directory_as<W: OsWorld>(
    builtin: &str,
    target: &SmallBytes,
    mut opts: CdOpts,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let old_pwd = logical_cwd(state, world);
    let mut resolved_target = target.clone();
    let chase_dots = state.core.options.get(osh_core::OptId::ChaseDots)
        && target.as_bytes().split(|&b| b == b'/').any(|c| c == b"..");
    let physical = opts.physical || chase_dots;
    let logical_candidate = normalize_logical_path(old_pwd.as_bytes(), resolved_target.as_bytes());
    if opts.no_symlinks && path_has_symlink(world, logical_candidate.as_bytes()) {
        write_builtin_stderr(
            state,
            world,
            builtin,
            &format!(
                "not a directory: {}",
                String::from_utf8_lossy(target.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let chdir_target = if physical {
        resolved_target.as_bytes()
    } else {
        logical_candidate.as_bytes()
    };
    let Ok(nfb) = NulFreeBytes::new(chdir_target) else {
        write_builtin_stderr(state, world, builtin, "invalid path");
        return Ok(ExitStatus::FAILURE);
    };
    let mut cdspell_printed: Option<SmallBytes> = None;
    let mut cdable_label: Option<SmallBytes> = None;
    if let Err(err) = world.chdir(&nfb) {
        let is_bash = state.core.options.dialect == DialectId::Bash;
        let cdable_enabled = (is_bash && state.get_bash_shopt("cdable_vars") == Some(true))
            || (!is_bash && state.core.options.get(osh_core::OptId::CdableVars));
        let mut recovered = false;
        if cdable_enabled
            && !target.as_bytes().starts_with(b"/")
            && !target.as_bytes().starts_with(b".")
            && is_valid_ident(target.as_bytes())
            && let Some(var_path) = get_var_scalar(state, target.as_bytes())
            && !var_path.is_empty()
            && (is_bash || var_path.as_bytes().starts_with(b"/"))
            && let Ok(var_nfb) = NulFreeBytes::new(var_path.as_bytes())
            && world.stat(&var_nfb).is_ok_and(|m| m.is_dir)
            && world.chdir(&var_nfb).is_ok()
        {
            resolved_target = var_path;
            if is_bash {
                opts.print_dir = true;
            } else if state.core.interactive {
                opts.print_dir = true;
                cdable_label = Some(SmallBytes::from(format!(
                    "~{}",
                    String::from_utf8_lossy(target.as_bytes())
                )));
            }
            recovered = true;
        }
        if !recovered
            && is_bash
            && state.core.interactive
            && state.get_bash_shopt("cdspell") == Some(true)
            && let Some(corrected) = spell_correct_dir(world, target.as_bytes())
            && let Ok(corr_nfb) = NulFreeBytes::new(corrected.as_bytes())
            && world.chdir(&corr_nfb).is_ok()
        {
            resolved_target = corrected.clone();
            cdspell_printed = Some(corrected);
            recovered = true;
        }
        if !recovered {
            let subject = if is_bash {
                state.bash_quoter().ansi_c_if_unprintable(target.as_bytes())
            } else {
                String::from_utf8_lossy(target.as_bytes())
            };
            write_builtin_stderr(
                state,
                world,
                builtin,
                &state.message(Message::System {
                    subject: &subject,
                    reason: &err.reason(),
                }),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }

    let final_logical = normalize_logical_path(old_pwd.as_bytes(), resolved_target.as_bytes());
    let new_pwd = if physical {
        world
            .getcwd()
            .map(|c| SmallBytes::from_slice(c.as_bytes()))
            .unwrap_or(final_logical)
    } else {
        final_logical
    };

    let policy = state.core.options;
    let sym_old = state.intern_str("OLDPWD");
    let sym_pwd = state.intern_str("PWD");
    let mut assign_err = false;
    if let Err(err) = state.core.scopes.set_var(
        sym_old,
        Value::Scalar(old_pwd),
        AssignScope::Default,
        &policy,
    ) && state.core.options.dialect == DialectId::Bash
    {
        crate::util::write_shell_stderr(state, world, &state.describe_error(&err));
        assign_err = true;
    }
    if let Err(err) = state.core.scopes.set_var(
        sym_pwd,
        Value::Scalar(new_pwd.clone()),
        AssignScope::Default,
        &policy,
    ) && state.core.options.dialect == DialectId::Bash
    {
        crate::util::write_shell_stderr(state, world, &state.describe_error(&err));
        assign_err = true;
    }
    if assign_err {
        return Ok(ExitStatus::FAILURE);
    }

    let is_bash = state.core.options.dialect == DialectId::Bash;
    let suppress_print =
        opts.quiet || (!is_bash && state.core.options.get(osh_core::OptId::CdSilent));
    if opts.print_dir && !suppress_print {
        let label = cdable_label.as_ref().unwrap_or(&new_pwd);
        let mut line = label.as_bytes().to_vec();
        line.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &line)?;
    } else if let Some(corrected) = cdspell_printed
        && !opts.quiet
    {
        let mut line = corrected.as_bytes().to_vec();
        line.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &line)?;
    }

    if !opts.quiet {
        run_chpwd_hooks(state, world, host)?;
    }
    Ok(ExitStatus::SUCCESS)
}

fn spell_correct_dir<W: OsWorld>(world: &W, target: &[u8]) -> Option<SmallBytes> {
    if target.is_empty() {
        return None;
    }
    let is_abs = target.starts_with(b"/");
    let mut built: Vec<u8> = if is_abs { Vec::from(b"/") } else { Vec::new() };
    let mut changed = false;

    for comp in target.split(|&b| b == b'/') {
        if comp.is_empty() {
            continue;
        }
        let parent_slice: &[u8] = if built.is_empty() {
            b"."
        } else {
            built.as_slice()
        };
        let mut exact = built.clone();
        if !exact.is_empty() && !exact.ends_with(b"/") {
            exact.push(b'/');
        }
        exact.extend_from_slice(comp);
        if comp == b"."
            || comp == b".."
            || NulFreeBytes::new(exact.as_slice())
                .is_ok_and(|p| world.stat(&p).is_ok_and(|m| m.is_dir))
        {
            built = exact;
            continue;
        }
        let parent_nfb = NulFreeBytes::new(parent_slice).ok()?;
        let entries = world.read_dir(&parent_nfb).ok()?;
        let show_dot = comp.starts_with(b".");
        let mut best: Option<(u8, SmallBytes)> = None;
        for entry in entries {
            let name = entry.name.as_bytes();
            if name == b"." || name == b".." || (!show_dot && name.starts_with(b".")) {
                continue;
            }
            let Some(dist) = spdist_one_edit(comp, name) else {
                continue;
            };
            let mut cand = built.clone();
            if !cand.is_empty() && !cand.ends_with(b"/") {
                cand.push(b'/');
            }
            cand.extend_from_slice(name);
            if !NulFreeBytes::new(cand.as_slice())
                .is_ok_and(|p| world.stat(&p).is_ok_and(|m| m.is_dir))
            {
                continue;
            }
            if best.as_ref().is_none_or(|(bd, _)| dist < *bd) {
                best = Some((dist, SmallBytes::from_slice(name)));
                if dist == 1 {
                    break;
                }
            }
        }
        let (_, matched) = best?;
        if !built.is_empty() && !built.ends_with(b"/") {
            built.push(b'/');
        }
        built.extend_from_slice(matched.as_bytes());
        changed = true;
    }

    changed.then(|| SmallBytes::from(built))
}

/// GNU Bash `spdist`-style single-edit distance:
/// `1` = adjacent transposition, `2` = single substitution, `3` = single insertion or deletion.
fn spdist_one_edit(typed: &[u8], entry: &[u8]) -> Option<u8> {
    if typed.len() == entry.len() {
        let mut diffs = [0usize; 2];
        let mut count = 0usize;
        for (i, (&a, &b)) in typed.iter().zip(entry.iter()).enumerate() {
            if a != b {
                if count == 2 {
                    return None;
                }
                diffs[count] = i;
                count += 1;
            }
        }
        return match count {
            1 => Some(2),
            2 if diffs[1] == diffs[0] + 1
                && typed[diffs[0]] == entry[diffs[1]]
                && typed[diffs[1]] == entry[diffs[0]] =>
            {
                Some(1)
            }
            _ => None,
        };
    }
    let (shorter, longer) = if typed.len() + 1 == entry.len() {
        (typed, entry)
    } else if entry.len() + 1 == typed.len() {
        (entry, typed)
    } else {
        return None;
    };
    let mut i = 0;
    while i < shorter.len() && shorter[i] == longer[i] {
        i += 1;
    }
    (shorter[i..] == longer[i + 1..]).then_some(3)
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
    if let Some(sym) = state.core.interner.lookup(b"chpwd")
        && state.core.functions.contains(sym)
    {
        let _ = host.call_function(state, world, b"chpwd", &[])?;
    }
    let mut hook_names = state.session.hooks.chpwd.clone();
    if let Some(arr_sym) = state.core.interner.lookup(b"chpwd_functions")
        && let Some(slot) = state.core.scopes.get(arr_sym)
        && let Some(val) = slot.value.as_ref()
    {
        for elem in val.as_slice_elements() {
            if !elem.is_empty() && !hook_names.contains(&elem) {
                hook_names.push(elem);
            }
        }
    }
    for hook in hook_names {
        if let Some(sym) = state.core.interner.lookup(hook.as_bytes())
            && state.core.functions.contains(sym)
        {
            let _ = host.call_function(state, world, hook.as_bytes(), &[])?;
        }
    }
    Ok(())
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
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'P' => physical = true,
            b'L' => physical = false,
            _ => return Ok(fp.bad_option(state, world, "pwd", c)),
        }
    }
    if let Some(other) = fp.rest().first() {
        write_builtin_stderr(
            state,
            world,
            "pwd",
            &format!("bad option: {}", String::from_utf8_lossy(other.as_bytes())),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let dir = if physical {
        match world.getcwd() {
            Ok(c) => SmallBytes::from_slice(c.as_bytes()),
            Err(err) => {
                write_builtin_stderr(state, world, "pwd", &err.to_string());
                return Ok(ExitStatus::FAILURE);
            }
        }
    } else {
        logical_cwd(state, world)
    };
    let mut out = dir.as_bytes().to_vec();
    out.push(b'\n');
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}
