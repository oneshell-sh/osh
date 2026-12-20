//! Zsh `emulate` builtin (`emulate [-lLR] [zsh|sh|ksh|csh [-c 'code'] [-o opt] [-x ...]]`).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::zsh_options::resolve_short_option;
use osh_state::{EmulationMode, OptId, ShellState, StateError, StickyEmulation};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{write_all_fd, write_builtin_stderr};

/// An option after the mode, such as `-x` or `-o extendedglob`.
struct OptionArg {
    /// How error messages name it.
    shown: String,
    option: OptId,
    on: bool,
}

struct Request<'a> {
    mode: EmulationMode,
    list: bool,
    local: bool,
    reset_all: bool,
    options: Vec<OptionArg>,
    code: Option<&'a [u8]>,
}

/// Reads the arguments, of which there is at least one, or returns an error message. `None` if
/// they only ask for the current mode.
fn parse<'a>(args: &'a [SmallBytes], state: &ShellState) -> Result<Option<Request<'a>>, String> {
    let (mut list, mut local, mut reset_all) = (false, false, false);
    let mut args = args.iter().map(SmallBytes::as_bytes).peekable();
    while let Some(flags) = args.next_if(|arg| arg.starts_with(b"-")) {
        if matches!(flags, b"-" | b"--") {
            break;
        }
        for &flag in &flags[1..] {
            match flag {
                b'l' => list = true,
                b'L' => local = true,
                b'R' => reset_all = true,
                _ => return Err(format!("bad option: -{}", flag as char)),
            }
        }
    }
    let Some(name) = args.next() else {
        if local || reset_all {
            return Err("not enough arguments".to_owned());
        }
        return Ok(None);
    };
    if list && args.peek().is_some() {
        return Err("too many arguments for -l".to_owned());
    }

    let sh_letters = state.get_zsh_option("shoptionletters") == Some(true);
    let mut options = Vec::new();
    let mut has_code = false;
    while let Some(flags) = args.next_if(|arg| arg.starts_with(b"-") || arg.starts_with(b"+")) {
        if matches!(flags, b"-" | b"--") {
            break;
        }
        let sign = flags[0] as char;
        let on = sign == '-';
        for (idx, &flag) in flags.iter().enumerate().skip(1) {
            if flag == b'c' && on {
                has_code = true;
                continue;
            }
            if flag != b'o' {
                let resolved = resolve_short_option(flag, sh_letters)
                    .and_then(ShellState::resolve_option)
                    .ok_or_else(|| format!("bad option: {sign}{}", flag as char))?;
                options.push(OptionArg {
                    shown: format!("{sign}{}", flag as char),
                    option: resolved.option,
                    on: on != resolved.negated,
                });
                continue;
            }
            let attached = &flags[idx + 1..];
            let name = if attached.is_empty() {
                args.next()
                    .ok_or_else(|| format!("string expected after {sign}o"))?
            } else {
                attached
            };
            let shown = String::from_utf8_lossy(name).into_owned();
            let resolved = ShellState::resolve_option(&shown)
                .ok_or_else(|| format!("no such option: {shown}"))?;
            options.push(OptionArg {
                shown,
                option: resolved.option,
                on: on != resolved.negated,
            });
            break;
        }
    }
    let code = match has_code.then(|| args.next()) {
        Some(None) => return Err("string expected after -c".to_owned()),
        Some(code) => code,
        None => None,
    };
    if let Some(extra) = args.next() {
        let extra = String::from_utf8_lossy(extra);
        return Err(format!("unknown argument {extra}"));
    }
    if local && code.is_some() {
        return Err("option -L incompatible with -c".to_owned());
    }
    Ok(Some(Request {
        mode: EmulationMode::from_shell_name(name),
        list,
        local,
        reset_all,
        options,
        code,
    }))
}

/// `emulate [-lLR] [mode [-c code] [options...]]`
pub(crate) fn builtin_emulate<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let request = match parse(args, state) {
        Ok(Some(request)) => request,
        Ok(None) => {
            let line = format!("{}\n", state.core.options.emulation.name());
            write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
            return Ok(ExitStatus::SUCCESS);
        }
        Err(message) => {
            write_builtin_stderr(state, world, "emulate", &message);
            return Ok(ExitStatus::FAILURE);
        }
    };
    if request.list {
        let mut out = String::new();
        for (name, on) in ShellState::emulation_options(request.mode, request.reset_all) {
            out.push_str(if on { "" } else { "no" });
            out.push_str(name);
            out.push('\n');
        }
        write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }
    let Some(code) = request.code else {
        switch(&request, state, world);
        return Ok(ExitStatus::SUCCESS);
    };

    let saved_options = state.save_options();
    let saved_patterns = state.core.disabled_patterns.clone_inner();
    switch(&request, state, world);
    let options: Vec<_> = request.options.iter().map(|o| (o.option, o.on)).collect();
    let sticky = StickyEmulation::new(request.mode, request.reset_all, &options);
    let saved_sticky = state.core.active_sticky.replace(Box::new(sticky));
    let res = host.eval_bytes(state, world, state.core.options.dialect, code);
    state.core.active_sticky = saved_sticky;
    state.restore_options(saved_options);
    state.core.disabled_patterns.replace_from(&saved_patterns);
    res
}

fn switch<W: OsWorld>(request: &Request<'_>, state: &mut ShellState, world: &mut W) {
    state.emulate(request.mode, request.reset_all);
    if request.local {
        for name in ["localoptions", "localtraps", "localpatterns"] {
            let _ = state.set_zsh_option(name, true);
        }
    }
    for option in &request.options {
        if let Err(StateError::FixedOption { .. }) = state.set_option(option.option, option.on) {
            let message = format!("can't change option: {}", option.shown);
            write_builtin_stderr(state, world, "emulate", &message);
        }
    }
}
