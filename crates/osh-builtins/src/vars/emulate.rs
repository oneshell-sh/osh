//! Zsh `emulate` builtin (`emulate [-LR] [-o opt] [zsh|sh|ksh|csh] [-c 'code']`).

use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, ExitStatus, Fd, SemanticsPolicy, SmallBytes, SyntaxOptions};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{write_all_fd, write_stderr};

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum EmulMode {
    Zsh,
    Sh,
    Ksh,
    Csh,
}

impl EmulMode {
    const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Zsh => b"zsh",
            Self::Sh => b"sh",
            Self::Ksh => b"ksh",
            Self::Csh => b"csh",
        }
    }

    const fn dialect(self) -> DialectId {
        match self {
            Self::Zsh | Self::Csh => DialectId::Zsh,
            Self::Sh | Self::Ksh => DialectId::Posix,
        }
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        match raw {
            b"zsh" => Some(Self::Zsh),
            b"sh" => Some(Self::Sh),
            b"ksh" => Some(Self::Ksh),
            b"csh" => Some(Self::Csh),
            _ => None,
        }
    }
}

fn current_emulation_mode(state: &ShellState) -> EmulMode {
    if state.get_zsh_option("cshjunkiequotes") == Some(true) {
        return EmulMode::Csh;
    }
    if state.policy.dialect == DialectId::Posix {
        if state.syntax.ksh_glob {
            return EmulMode::Ksh;
        }
        return EmulMode::Sh;
    }
    EmulMode::Zsh
}

/// `emulate [-LR] [-o opt] [zsh|sh|ksh|csh] [-c 'code']`
pub(crate) fn builtin_emulate<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        let mut line = current_emulation_mode(state).as_bytes().to_vec();
        line.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &line)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut local_mode = false;
    let mut reset_all = false;
    let mut mode: Option<&[u8]> = None;
    let mut eval_code: Option<SmallBytes> = None;
    let mut extra_opts: Vec<(SmallBytes, bool)> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            if mode.is_none() && idx < args.len() {
                mode = Some(args[idx].as_bytes());
            }
            break;
        }
        if b.len() >= 2 && (b[0] == b'-' || b[0] == b'+') {
            let enable = b[0] == b'-';
            let mut ci = 1usize;
            let mut consumed_next = false;
            while ci < b.len() {
                match b[ci] {
                    b'L' => local_mode = true,
                    b'R' => reset_all = true,
                    b'o' => {
                        let opt = if ci + 1 < b.len() {
                            SmallBytes::from_slice(&b[ci + 1..])
                        } else if let Some(next) = args.get(idx + 1) {
                            consumed_next = true;
                            next.clone()
                        } else {
                            write_stderr(world, "emulate", "option requires an argument: -o");
                            return Ok(ExitStatus::FAILURE);
                        };
                        extra_opts.push((opt, enable));
                        break;
                    }
                    b'c' => {
                        let code = if ci + 1 < b.len() {
                            SmallBytes::from_slice(&b[ci + 1..])
                        } else if let Some(next) = args.get(idx + 1) {
                            consumed_next = true;
                            next.clone()
                        } else {
                            write_stderr(world, "emulate", "option requires an argument: -c");
                            return Ok(ExitStatus::FAILURE);
                        };
                        eval_code = Some(code);
                        break;
                    }
                    _ => {}
                }
                ci += 1;
            }
            idx += if consumed_next { 2 } else { 1 };
        } else if mode.is_none() {
            mode = Some(b);
            idx += 1;
        } else {
            break;
        }
    }

    let parsed_mode = match mode {
        Some(raw) => match EmulMode::parse(raw) {
            Some(m) => Some(m),
            None => {
                write_stderr(
                    world,
                    "emulate",
                    &format!("unknown emulation mode: {}", String::from_utf8_lossy(raw)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        },
        None => None,
    };

    for (opt, _) in &extra_opts {
        let name = String::from_utf8_lossy(opt.as_bytes());
        if ShellState::resolve_option(&name).is_none() {
            write_stderr(world, "emulate", &format!("no such option: {name}"));
            return Ok(ExitStatus::FAILURE);
        }
    }

    if let Some(code) = eval_code {
        let target = parsed_mode.unwrap_or_else(|| current_emulation_mode(state));
        let saved_policy = Arc::clone(&state.policy);
        let saved_syntax = state.syntax;
        let saved_extra = state.extra_options.clone();
        let saved_prompt_subst = state.prompt_subst;
        let saved_no_exec = state.no_exec;
        apply_emulation(state, target, false, reset_all, &extra_opts);
        let res = host.eval_bytes(state, world, target.dialect(), code.as_bytes());
        state.policy = saved_policy;
        state.syntax = saved_syntax;
        state.extra_options = saved_extra;
        state.prompt_subst = saved_prompt_subst;
        state.no_exec = saved_no_exec;
        return res;
    }

    match parsed_mode {
        Some(target) => apply_emulation(state, target, local_mode, reset_all, &extra_opts),
        None => {
            if reset_all {
                let target = current_emulation_mode(state);
                apply_emulation(state, target, local_mode, true, &extra_opts);
            } else {
                if local_mode {
                    let policy = state.policy_mut();
                    policy.local_options = true;
                    policy.local_traps = true;
                }
                for (opt, on) in &extra_opts {
                    let name = String::from_utf8_lossy(opt.as_bytes());
                    let _ = state.set_zsh_option(&name, *on);
                }
            }
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn apply_emulation(
    state: &mut ShellState,
    mode: EmulMode,
    local_mode: bool,
    reset_all: bool,
    extra_opts: &[(SmallBytes, bool)],
) {
    let dialect = mode.dialect();
    let mut policy = SemanticsPolicy::for_dialect(dialect);
    if mode == EmulMode::Ksh {
        policy.array_base = ArrayBase::ZeroBased;
    }
    if local_mode {
        policy.local_options = true;
        policy.local_traps = true;
    }
    let mut syntax = SyntaxOptions::for_dialect(dialect, state.interactive);
    if mode == EmulMode::Ksh {
        syntax.ksh_glob = true;
    }
    state.policy = Arc::new(policy);
    state.syntax = syntax;
    if reset_all {
        state.extra_options.clear();
        state.scopes.allexport = false;
        state.prompt_subst = false;
    }
    match mode {
        EmulMode::Sh | EmulMode::Ksh => {
            if mode == EmulMode::Sh {
                let _ = state.set_zsh_option("ksharrays", true);
            }
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
            ] {
                let _ = state.set_zsh_option(opt, true);
            }
            if reset_all {
                let _ = state.set_zsh_option("banghist", false);
            }
            for opt in ["cshjunkiequotes", "cshjunkieloops", "cshnullglob"] {
                let _ = state.set_zsh_option(opt, false);
            }
        }
        EmulMode::Csh => {
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
            ] {
                let _ = state.set_zsh_option(opt, false);
            }
            let _ = state.set_zsh_option("cshjunkiequotes", true);
            let _ = state.set_zsh_option("cshjunkieloops", true);
            let _ = state.set_zsh_option("cshnullglob", true);
        }
        EmulMode::Zsh => {
            for opt in [
                "posixbuiltins",
                "posixaliases",
                "posixcd",
                "posixidentifiers",
                "posixstrings",
                "posixtraps",
                "shglob",
                "shoptionletters",
                "cshjunkiequotes",
                "cshjunkieloops",
                "cshnullglob",
            ] {
                let _ = state.set_zsh_option(opt, false);
            }
        }
    }
    for (opt, on) in extra_opts {
        let name = String::from_utf8_lossy(opt.as_bytes());
        let _ = state.set_zsh_option(&name, *on);
    }
}
