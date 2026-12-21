//! Bash/Zsh `enable` / `disable` builtins and dynamic loadable dispatch.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::registry::{BuiltinRegistry, is_builtin_for_dialect, is_builtin_for_world};
use crate::util::{single_quote_bytes, write_all_fd, write_builtin_stderr};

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
        if state.core.options.get(osh_core::OptId::Restricted) {
            write_builtin_stderr(state, world, "enable", "restricted");
            return Ok(ExitStatus::FAILURE);
        }
        let mut status = ExitStatus::SUCCESS;
        for name in rest {
            match world.load_dynamic_builtin(filename, name.as_bytes()) {
                Ok(()) => {
                    state.core.disabled_builtins.remove(name.as_bytes());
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
        if state.core.options.get(osh_core::OptId::Restricted) {
            write_builtin_stderr(state, world, "enable", "restricted");
            return Ok(ExitStatus::FAILURE);
        }
        let mut status = ExitStatus::SUCCESS;
        for name in rest {
            let bytes = name.as_bytes();
            if world.unload_dynamic_builtin(bytes) {
                state.core.disabled_builtins.remove(bytes);
            } else if is_builtin_for_world(bytes, DialectId::Bash, world) {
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
            .filter(|name| !special_only || BuiltinRegistry::is_special(name) || *name == b"times")
            .map(|name| name.to_vec())
            .collect();
        if !special_only {
            for dyn_name in world.loaded_builtin_names() {
                if !names.iter().any(|n| n == &dyn_name) {
                    names.push(dyn_name);
                }
            }
            names.sort();
        }
        let mut out = Vec::new();
        for name in names {
            let is_dis = state.core.disabled_builtins.contains(name.as_slice());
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
        if !is_builtin_for_world(bytes, DialectId::Bash, world) {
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
            state.core.disabled_builtins.insert(name.clone());
        } else {
            state.core.disabled_builtins.remove(bytes);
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
    match world.call_loaded_builtin(name, &raw_args) {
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

    let compile_flags = osh_pattern::PatternCompileFlags {
        pathname,
        ..osh_pattern::PatternCompileFlags::default()
    };
    let matched = osh_pattern::compile_pattern_bytes_full(
        pat,
        opts,
        osh_pattern::PatternEnv::default(),
        compile_flags,
    )
    .with_multibyte(true)
    .with_pathname(pathname)
    .with_period(period)
    .is_match(string);
    i32::from(!matched)
}

#[rustfmt::skip]
const ZSH_RESERVED_WORDS: &[&[u8]] = &[
    b"!", b"[[", b"case", b"coproc", b"declare", b"do", b"done", b"elif", b"else", b"end",
    b"esac", b"export", b"fi", b"float", b"for", b"foreach", b"function", b"if", b"integer",
    b"local", b"nocorrect", b"readonly", b"repeat", b"select", b"then", b"time", b"typeset",
    b"until", b"while", b"{", b"}",
];

#[rustfmt::skip]
const ZSH_PATTERN_TOKENS: &[&[u8]] = &[
    b"!(", b"#", b"(", b"*", b"*(", b"+(", b"<", b"?", b"?(", b"@(", b"[", b"\\!(", b"^", b"|",
    b"~",
];

/// Zsh/POSIX `disable` and `enable` builtin implementation (`[-afmrps] [name ...]`).
pub(crate) fn zsh_toggle_disabled<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    disable: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut reswords = false;
    let mut patterns = false;
    let mut functions = false;
    let mut aliases = false;
    let mut suffix_aliases = false;
    let mut match_pats = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'r' => reswords = true,
            b'p' => patterns = true,
            b'f' => functions = true,
            b'a' => aliases = true,
            b's' => suffix_aliases = true,
            b'm' => match_pats = true,
            _ => return Ok(fp.bad_option(state, world, cmd_name, c)),
        }
    }
    let rest = fp.rest();
    if rest.is_empty() {
        if patterns {
            if !state.core.disabled_patterns.is_empty() {
                let mut pats: Vec<&[u8]> = state
                    .core
                    .disabled_patterns
                    .iter()
                    .map(SmallBytes::as_bytes)
                    .collect();
                pats.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
                let mut out = Vec::new();
                for (i, p) in pats.iter().enumerate() {
                    if i > 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(&single_quote_bytes(p));
                }
                out.push(b'\n');
                write_all_fd(world, Fd::STDOUT, &out)?;
            }
            return Ok(ExitStatus::SUCCESS);
        }
        let mut names: Vec<&[u8]> = if reswords {
            state
                .core
                .disabled_reswords
                .iter()
                .map(SmallBytes::as_bytes)
                .collect()
        } else {
            state
                .core
                .disabled_builtins
                .iter()
                .map(SmallBytes::as_bytes)
                .collect()
        };
        names.sort_unstable();
        let mut out = Vec::new();
        for n in names {
            out.extend_from_slice(n);
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let popts = PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase());
    let mut status = ExitStatus::SUCCESS;
    let err_prefix = if patterns {
        "invalid pattern"
    } else {
        "no such hash table element"
    };

    if functions || aliases || suffix_aliases {
        for name in rest {
            let bytes = name.as_bytes();
            let exists = if match_pats {
                let pat = compile_pattern_bytes(bytes, popts);
                let sym_matches =
                    |sym: &osh_core::Symbol| pat.is_match(state.core.interner.resolve(*sym));
                (functions && state.core.functions.iter().any(|(s, _)| sym_matches(s)))
                    || (aliases
                        && state
                            .core
                            .aliases
                            .normal
                            .keys()
                            .chain(state.core.aliases.global.keys())
                            .any(sym_matches))
                    || (suffix_aliases && state.core.aliases.suffix.keys().any(sym_matches))
            } else {
                state.core.interner.lookup(bytes).is_some_and(|sym| {
                    (functions
                        && (state.core.functions.contains(sym)
                            || state.session.autoloads.get(sym).is_some()))
                        || (aliases
                            && (state.core.aliases.normal.contains_key(&sym)
                                || state.core.aliases.global.contains_key(&sym)))
                        || (suffix_aliases && state.core.aliases.suffix.contains_key(&sym))
                })
            };
            if !exists {
                if !match_pats {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        &format!("{err_prefix}: {}", String::from_utf8_lossy(bytes)),
                    );
                }
                status = ExitStatus::FAILURE;
            }
        }
        return Ok(status);
    }

    let apply_name = |state: &mut ShellState, item: &[u8]| {
        if patterns {
            if disable {
                state.core.disabled_patterns.insert(SmallBytes::from(item));
            } else {
                state.core.disabled_patterns.remove(item);
            }
        } else if reswords {
            if disable {
                state.core.disabled_reswords.insert(SmallBytes::from(item));
            } else {
                state.core.disabled_reswords.remove(item);
            }
        } else if disable {
            state.core.disabled_builtins.insert(SmallBytes::from(item));
        } else {
            state.core.disabled_builtins.remove(item);
        }
    };

    for name in rest {
        let bytes = name.as_bytes();
        if match_pats {
            let pat = compile_pattern_bytes(bytes, popts);
            let matched_items: Vec<&[u8]> = if patterns {
                ZSH_PATTERN_TOKENS
                    .iter()
                    .copied()
                    .filter(|tok| pat.is_match(tok))
                    .collect()
            } else if reswords {
                ZSH_RESERVED_WORDS
                    .iter()
                    .copied()
                    .filter(|rw| pat.is_match(rw))
                    .collect()
            } else {
                BuiltinRegistry::builtin_names_for_dialect(state.core.options.dialect)
                    .filter(|b| pat.is_match(b))
                    .collect()
            };
            if matched_items.is_empty() {
                status = ExitStatus::FAILURE;
            } else {
                for item in matched_items {
                    apply_name(state, item);
                }
            }
        } else {
            let valid = if patterns {
                ZSH_PATTERN_TOKENS.binary_search(&bytes).is_ok()
            } else if reswords {
                ZSH_RESERVED_WORDS.binary_search(&bytes).is_ok()
            } else {
                is_builtin_for_dialect(bytes, state.core.options.dialect)
            };
            if valid {
                apply_name(state, bytes);
            } else {
                write_builtin_stderr(
                    state,
                    world,
                    cmd_name,
                    &format!("{err_prefix}: {}", String::from_utf8_lossy(bytes)),
                );
                status = ExitStatus::FAILURE;
            }
        }
    }
    Ok(status)
}
