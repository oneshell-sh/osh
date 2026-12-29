//! Zero-dependency multicall CLI argument parser for `osh`.
//!
//! Parsing runs in two phases:
//! 1. Resolve [`InvocationIdentity`] from `argv[0]`. When invoked as [`EntryKind::MulticallHost`]
//!    (`osh`), handle management commands (`help`, `version`, `shims-dir`, `install-shims`) or
//!    dispatch `[--no-jit] <applet>`.
//! 2. Parse shell flags strictly according to the locked [`EntryKind::Applet`] dialect.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use osh_core::{DialectId, OptId, SmallBytes};
use osh_state::EmulationMode;

use crate::cli_text::{BASH_HELP_TEXT, BASH_INVOCATION_USAGE};
use crate::invocation::{EntryKind, InvocationIdentity, resolve_applet, resolve_invocation};

/// Primary execution mode selected by CLI arguments.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum RunMode {
    /// `-c <command>`
    Command(SmallBytes),
    /// Execute script file at `path`.
    Script(SmallBytes),
    /// Read commands from stdin (`-s` or no command/script).
    Stdin,
    /// Print version string and exit 0.
    Version,
    /// Print usage summary and exit 0.
    Help,
    /// Print the compatibility shims directory and exit 0.
    ShimsDir,
    /// Install compatibility shell symlinks into the explicit or default directory.
    InstallShims(Option<PathBuf>),
    /// Check installation, shims, cache, and terminal UX status.
    Doctor,
    /// Guided idempotent setup wizard, MCP client config, snippets, and undo.
    Setup(crate::setup::SetupAction),
    /// Inspect or clear bytecode cache artifacts.
    Cache(crate::manage::CacheAction),
    /// Inspect, safely set, or revert the user's login shell.
    LoginShell(crate::login_shell::LoginShellAction),
    /// Native built-in MCP stdio JSON-RPC 2.0 server (`osh mcp`).
    Mcp(crate::agent_cli::McpCommand),
}

/// Shell option parsed from CLI flags, preserving encounter order.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum CliOption {
    Short(u8, bool),
    Named(String, bool),
}

/// Parsed CLI configuration for an `osh` invocation.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct CliConfig {
    pub mode: RunMode,
    pub invocation: InvocationIdentity,
    pub dialect: DialectId,
    pub emulate: Option<EmulationMode>,
    pub no_rcs: bool,
    pub no_profile: bool,
    pub no_editing: bool,
    pub restricted: bool,
    pub pretty_print: bool,
    pub init_file: Option<SmallBytes>,
    pub interactive: bool,
    /// Explicit `-i` (`Some(true)`) or `+i` (`Some(false)`) passed on the command line.
    pub interactive_explicit: Option<bool>,
    pub login: bool,
    pub jit_enabled: bool,
    pub host_argv0: SmallBytes,
    pub raw_argv0: SmallBytes,
    pub arg0: SmallBytes,
    pub positional: Vec<SmallBytes>,
    pub sh_letters: bool,
    pub cli_opts: Vec<CliOption>,
    pub bash_shopts: Vec<(String, bool)>,
}

impl CliConfig {
    /// Resolves effective interactive mode following POSIX/Zsh rules:
    /// explicit `-i`/`+i` wins; otherwise stdin mode with both stdin and stderr on a TTY is interactive.
    #[inline]
    #[must_use]
    pub const fn resolve_interactive(&self, stdin_tty: bool, stderr_tty: bool) -> bool {
        match self.interactive_explicit {
            Some(explicit) => explicit,
            None => matches!(self.mode, RunMode::Stdin) && stdin_tty && stderr_tty,
        }
    }
}

/// Error returned when CLI flags are malformed or missing required arguments.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct CliError {
    pub message: String,
    pub exit_code: i32,
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

struct ParserState {
    invocation: InvocationIdentity,
    dialect: DialectId,
    emulate: Option<EmulationMode>,
    sh_letters: bool,
    err_code: i32,
    no_rcs: bool,
    no_profile: bool,
    no_editing: bool,
    restricted: bool,
    pretty_print: bool,
    init_file: Option<SmallBytes>,
    interactive: bool,
    interactive_explicit: Option<bool>,
    login: bool,
    read_stdin: bool,
    jit_enabled: bool,
    cmd_flag: bool,
    cli_opts: Vec<CliOption>,
    bash_shopts: Vec<(String, bool)>,
    host_argv0: SmallBytes,
    raw_arg0: SmallBytes,
}

impl ParserState {
    fn finish(self, mode: RunMode, arg0: SmallBytes, positional: Vec<SmallBytes>) -> CliConfig {
        let is_info = matches!(
            mode,
            RunMode::Version
                | RunMode::Help
                | RunMode::ShimsDir
                | RunMode::InstallShims(_)
                | RunMode::Doctor
                | RunMode::Setup(_)
                | RunMode::Cache(_)
                | RunMode::Mcp(_)
        );
        CliConfig {
            mode,
            invocation: self.invocation,
            dialect: self.dialect,
            emulate: self.emulate,
            no_rcs: self.no_rcs || is_info,
            no_profile: self.no_profile,
            no_editing: self.no_editing,
            restricted: self.restricted,
            pretty_print: self.pretty_print,
            init_file: self.init_file,
            interactive: if is_info { false } else { self.interactive },
            interactive_explicit: if is_info {
                Some(false)
            } else {
                self.interactive_explicit
            },
            login: if is_info { false } else { self.login },
            jit_enabled: self.jit_enabled,
            host_argv0: self.host_argv0,
            raw_argv0: self.raw_arg0,
            arg0,
            positional,
            sh_letters: self.sh_letters,
            cli_opts: self.cli_opts,
            bash_shopts: self.bash_shopts,
        }
    }
}

enum HostDispatch {
    Command(RunMode),
    Applet(usize),
}

enum LongOptOutcome {
    Continue(usize),
    EarlyReturn(RunMode),
}

/// Parses `osh` command-line arguments from `args` (including `argv[0]`) in two phases.
///
/// # Errors
///
/// Returns [`CliError`] on unknown applets/options, removed `--dialect` flags, disallowed
/// `osh`-private flags in applet mode, or missing option arguments.
pub fn parse_args<I>(args: I) -> Result<CliConfig, CliError>
where
    I: IntoIterator<Item = OsString>,
{
    let raw_args: Vec<SmallBytes> = args
        .into_iter()
        .map(|s| SmallBytes::from_slice(s.as_bytes()))
        .collect();

    let host_argv0 = raw_args
        .first()
        .cloned()
        .unwrap_or_else(|| SmallBytes::from("osh"));
    let invocation = resolve_invocation(host_argv0.as_bytes())?;

    let mut st = ParserState {
        invocation,
        dialect: invocation.dialect,
        emulate: None,
        sh_letters: invocation.sh_letters,
        err_code: 1,
        no_rcs: false,
        no_profile: false,
        no_editing: false,
        restricted: invocation.restricted,
        pretty_print: false,
        init_file: None,
        interactive: false,
        interactive_explicit: None,
        login: invocation.login,
        read_stdin: false,
        jit_enabled: true,
        cmd_flag: false,
        cli_opts: Vec::new(),
        bash_shopts: Vec::new(),
        host_argv0: host_argv0.clone(),
        raw_arg0: host_argv0,
    };

    // Phase 1: multicall host commands or applet dispatch; direct symlinks start at idx = 1.
    let mut idx = if st.invocation.entry == EntryKind::MulticallHost {
        match parse_host_dispatch(&mut st, &raw_args)? {
            HostDispatch::Command(mode) => {
                let arg0 = st.raw_arg0.clone();
                return Ok(st.finish(mode, arg0, Vec::new()));
            }
            HostDispatch::Applet(next_idx) => next_idx,
        }
    } else {
        1
    };
    let shell_opt_start = idx;
    st.err_code = if st.dialect == DialectId::Zsh { 1 } else { 2 };

    // Phase 2: parse shell options strictly for the locked applet dialect.
    let mut seen_short_opt = false;
    while idx < raw_args.len() {
        let bytes = raw_args[idx].as_bytes();
        if bytes == b"--" || bytes == b"-" {
            idx += 1;
            break;
        }
        if bytes.starts_with(b"--") {
            let outcome = match st.dialect {
                DialectId::Bash => parse_bash_long_opt(&mut st, &raw_args, idx, seen_short_opt)?,
                DialectId::Posix => parse_posix_long_opt(bytes)?,
                DialectId::Zsh => parse_zsh_long_opt(&mut st, &raw_args, idx, shell_opt_start)?,
            };
            match outcome {
                LongOptOutcome::Continue(next_idx) => {
                    idx = next_idx;
                    continue;
                }
                LongOptOutcome::EarlyReturn(mode) => {
                    let arg0 = st.raw_arg0.clone();
                    return Ok(st.finish(mode, arg0, Vec::new()));
                }
            }
        }
        if bytes.len() >= 2 && (bytes[0] == b'-' || bytes[0] == b'+') {
            seen_short_opt = true;
            let (next_idx, end_options) = parse_short_cluster(&mut st, &raw_args, idx)?;
            idx = next_idx;
            if end_options {
                break;
            }
            continue;
        }
        break;
    }

    if st.cmd_flag {
        let Some(cmd) = raw_args.get(idx).cloned() else {
            return Err(CliError {
                message: if st.dialect == DialectId::Bash {
                    "-c: option requires an argument".to_owned()
                } else {
                    "string expected after -c".to_owned()
                },
                exit_code: st.err_code,
            });
        };
        let rest = &raw_args[idx + 1..];
        let (arg0, positional) = if let Some((first, tail)) = rest.split_first() {
            (first.clone(), tail.to_vec())
        } else {
            (st.raw_arg0.clone(), Vec::new())
        };
        return Ok(st.finish(RunMode::Command(cmd), arg0, positional));
    }

    if !st.read_stdin
        && let Some((script, tail)) = raw_args[idx..].split_first()
    {
        return Ok(st.finish(
            RunMode::Script(script.clone()),
            script.clone(),
            tail.to_vec(),
        ));
    }

    let arg0 = st.raw_arg0.clone();
    Ok(st.finish(RunMode::Stdin, arg0, raw_args[idx..].to_vec()))
}

fn parse_host_dispatch(
    st: &mut ParserState,
    raw_args: &[SmallBytes],
) -> Result<HostDispatch, CliError> {
    let Some(first) = raw_args.get(1) else {
        return Ok(HostDispatch::Command(RunMode::Help));
    };
    let bytes = first.as_bytes();
    let flag_cmd = |mode, msg: &str| {
        if raw_args.len() > 2 {
            Err(CliError {
                message: msg.to_owned(),
                exit_code: 2,
            })
        } else {
            Ok(HostDispatch::Command(mode))
        }
    };
    match bytes {
        b"help" | b"--help" | b"-h" => {
            return flag_cmd(RunMode::Help, "help takes no arguments");
        }
        b"version" | b"--version" | b"-V" => {
            return flag_cmd(RunMode::Version, "version takes no arguments");
        }
        b"shims-dir" | b"--shims-dir" => {
            return flag_cmd(RunMode::ShimsDir, "shims-dir takes no arguments");
        }
        b"doctor" | b"--doctor" => {
            return flag_cmd(RunMode::Doctor, "doctor takes no arguments");
        }
        b"setup" => {
            return Ok(HostDispatch::Command(RunMode::Setup(
                crate::setup::parse_setup_args(raw_args)?,
            )));
        }
        b"cache" => {
            return Ok(HostDispatch::Command(RunMode::Cache(
                crate::manage::parse_cache_args(raw_args)?,
            )));
        }
        b"login-shell" => {
            return Ok(HostDispatch::Command(RunMode::LoginShell(
                crate::login_shell::parse_login_shell_args(raw_args)?,
            )));
        }
        b"mcp" => {
            return Ok(HostDispatch::Command(RunMode::Mcp(
                crate::agent_cli::parse_mcp_args(raw_args)?,
            )));
        }
        b"install-shims" | b"--install-shims" => {
            if raw_args.len() > 3 {
                return Err(CliError {
                    message: "install-shims accepts at most one directory argument".to_owned(),
                    exit_code: 2,
                });
            }
            let target = match raw_args.get(2) {
                Some(arg) if arg.is_empty() => {
                    return Err(CliError {
                        message: "install-shims: directory argument cannot be empty".to_owned(),
                        exit_code: 2,
                    });
                }
                Some(arg) => Some(PathBuf::from(OsStr::from_bytes(arg.as_bytes()))),
                None => None,
            };
            return Ok(HostDispatch::Command(RunMode::InstallShims(target)));
        }
        _ => {}
    }
    if let Some(rest) = bytes.strip_prefix(b"--install-shims=") {
        if raw_args.len() > 2 {
            return Err(CliError {
                message: "--install-shims accepts at most one directory argument".to_owned(),
                exit_code: 2,
            });
        }
        if rest.is_empty() {
            return Err(CliError {
                message: "--install-shims: directory argument cannot be empty".to_owned(),
                exit_code: 2,
            });
        }
        return Ok(HostDispatch::Command(RunMode::InstallShims(Some(
            PathBuf::from(OsStr::from_bytes(rest)),
        ))));
    }

    let mut idx = 1usize;
    if bytes == b"--no-jit" {
        st.jit_enabled = false;
        idx = 2;
        if idx >= raw_args.len() {
            return Err(CliError {
                message: "--no-jit: expected applet name (zsh, bash, rbash, sh, dash, or ksh)"
                    .to_owned(),
                exit_code: 2,
            });
        }
    }
    let applet_bytes = raw_args[idx].as_bytes();
    if applet_bytes == b"--dialect" || applet_bytes.starts_with(b"--dialect=") {
        return Err(CliError {
            message: "--dialect is removed; use 'osh zsh ...', 'osh bash ...', 'osh sh ...', or symlinks in $(osh shims-dir)".to_owned(),
            exit_code: 2,
        });
    }
    let applet_id = resolve_applet(applet_bytes)?;
    st.invocation = applet_id;
    st.dialect = applet_id.dialect;
    st.sh_letters = applet_id.sh_letters;
    st.login = applet_id.login;
    st.restricted = applet_id.restricted;
    st.raw_arg0 = raw_args[idx].clone();
    Ok(HostDispatch::Applet(idx + 1))
}

fn parse_bash_long_opt(
    st: &mut ParserState,
    raw_args: &[SmallBytes],
    idx: usize,
    seen_short_opt: bool,
) -> Result<LongOptOutcome, CliError> {
    let bytes = raw_args[idx].as_bytes();
    if !seen_short_opt {
        match bytes {
            b"--version" => return Ok(LongOptOutcome::EarlyReturn(RunMode::Version)),
            b"--help" => return Ok(LongOptOutcome::EarlyReturn(RunMode::Help)),
            b"--login" => {
                st.login = true;
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--posix" => {
                st.cli_opts.push(CliOption::Named("posix".to_owned(), true));
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--restricted" => {
                st.restricted = true;
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--pretty-print" => {
                st.pretty_print = true;
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--norc" => {
                st.no_rcs = true;
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--noprofile" => {
                st.no_profile = true;
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--noediting" => {
                st.no_editing = true;
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--verbose" => {
                st.cli_opts.push(CliOption::Short(b'v', true));
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--debug" | b"--debugger" => {
                return Ok(LongOptOutcome::Continue(idx + 1));
            }
            b"--dump-po-strings" | b"--dump-strings" => {
                let opt = String::from_utf8_lossy(bytes);
                return Err(CliError {
                    message: format!("{opt}: not supported (refusing to execute script)"),
                    exit_code: 2,
                });
            }
            b"--init-file" | b"--rcfile" => {
                let Some(val) = raw_args.get(idx + 1) else {
                    return Err(CliError {
                        message: format!(
                            "option `{}` requires an argument",
                            String::from_utf8_lossy(bytes)
                        ),
                        exit_code: 2,
                    });
                };
                st.init_file = Some(val.clone());
                return Ok(LongOptOutcome::Continue(idx + 2));
            }
            _ => {}
        }
    }
    let opt = String::from_utf8_lossy(bytes);
    Err(CliError {
        message: format!("{opt}: invalid option\n{BASH_INVOCATION_USAGE}"),
        exit_code: 2,
    })
}

fn parse_posix_long_opt(bytes: &[u8]) -> Result<LongOptOutcome, CliError> {
    Err(CliError {
        message: format!("unknown option: {}", String::from_utf8_lossy(bytes)),
        exit_code: 2,
    })
}

fn parse_zsh_long_opt(
    st: &mut ParserState,
    raw_args: &[SmallBytes],
    idx: usize,
    shell_opt_start: usize,
) -> Result<LongOptOutcome, CliError> {
    let bytes = raw_args[idx].as_bytes();
    match bytes {
        b"--version" => return Ok(LongOptOutcome::EarlyReturn(RunMode::Version)),
        b"--help" => return Ok(LongOptOutcome::EarlyReturn(RunMode::Help)),
        b"--login" => {
            st.login = true;
            return Ok(LongOptOutcome::Continue(idx + 1));
        }
        b"--no-rcs" => {
            st.no_rcs = true;
            return Ok(LongOptOutcome::Continue(idx + 1));
        }
        b"--emulate" => {
            if idx != shell_opt_start {
                return Err(CliError {
                    message: "--emulate: must precede other options".to_owned(),
                    exit_code: 1,
                });
            }
            let Some(val) = raw_args.get(idx + 1) else {
                return Err(CliError {
                    message: "--emulate: argument required".to_owned(),
                    exit_code: 1,
                });
            };
            let name = val.as_bytes();
            let mode = EmulationMode::from_shell_name(name.strip_prefix(b"-").unwrap_or(name));
            st.emulate = Some(mode);
            st.sh_letters = matches!(mode, EmulationMode::Sh | EmulationMode::Ksh);
            return Ok(LongOptOutcome::Continue(idx + 2));
        }
        _ => {}
    }

    let rest = bytes.strip_prefix(b"--").unwrap_or(bytes);
    if !rest.is_empty()
        && rest
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
    {
        let normalized: String = rest
            .iter()
            .filter(|&&b| b != b'-' && b != b'_')
            .map(|&b| b.to_ascii_lowercase() as char)
            .collect();
        if let Some(resolved) = osh_state::zsh_options::resolve_option(&normalized) {
            if resolved.option == OptId::Rcs {
                st.no_rcs = resolved.negated;
            }
            st.cli_opts.push(CliOption::Named(normalized, true));
            return Ok(LongOptOutcome::Continue(idx + 1));
        }
    }

    Err(CliError {
        message: format!("unknown option: {}", String::from_utf8_lossy(bytes)),
        exit_code: 1,
    })
}

fn parse_short_cluster(
    st: &mut ParserState,
    raw_args: &[SmallBytes],
    idx: usize,
) -> Result<(usize, bool), CliError> {
    let bytes = raw_args[idx].as_bytes();
    let enable = bytes[0] == b'-';
    let mut ci = 1usize;
    let mut consumed_next = false;
    let mut end_options = false;
    while ci < bytes.len() {
        match bytes[ci] {
            b'b' if enable && st.dialect == DialectId::Zsh && !st.sh_letters => {
                end_options = true;
                break;
            }
            b'c' if enable => st.cmd_flag = true,
            b'f' if st.dialect == DialectId::Zsh && !st.sh_letters => {
                st.no_rcs = enable;
            }
            b'i' => {
                st.interactive = enable;
                st.interactive_explicit = Some(enable);
            }
            b'l' => st.login = enable,
            b's' => st.read_stdin = enable,
            b'o' => {
                let opt = if ci + 1 < bytes.len() {
                    String::from_utf8_lossy(&bytes[ci + 1..]).into_owned()
                } else if let Some(next) = raw_args.get(idx + 1) {
                    consumed_next = true;
                    String::from_utf8_lossy(next.as_bytes()).into_owned()
                } else {
                    return Err(CliError {
                        message: "option requires an argument: -o".to_owned(),
                        exit_code: st.err_code,
                    });
                };
                st.cli_opts.push(CliOption::Named(opt, enable));
                break;
            }
            b'O' if st.dialect == DialectId::Bash => {
                let opt = if ci + 1 < bytes.len() {
                    String::from_utf8_lossy(&bytes[ci + 1..]).into_owned()
                } else if let Some(next) = raw_args.get(idx + 1) {
                    consumed_next = true;
                    String::from_utf8_lossy(next.as_bytes()).into_owned()
                } else {
                    return Err(CliError {
                        message: "option requires an argument: -O".to_owned(),
                        exit_code: 2,
                    });
                };
                st.bash_shopts.push((opt, enable));
                break;
            }
            b'r' if st.dialect == DialectId::Bash && enable => {
                st.restricted = true;
            }
            b'D' if st.dialect == DialectId::Bash && enable => {
                return Err(CliError {
                    message: "-D: not supported (refusing to execute script)".to_owned(),
                    exit_code: 2,
                });
            }
            other
                if st.dialect == DialectId::Bash
                    && osh_state::ShellState::bash_option_for_letter(other).is_some() =>
            {
                st.cli_opts.push(CliOption::Short(other, enable));
            }
            other
                if !st.dialect.caps().bash_ext
                    && osh_state::zsh_options::resolve_short_option(other, st.sh_letters)
                        .is_some() =>
            {
                st.cli_opts.push(CliOption::Short(other, enable));
            }
            other => {
                let flag = format!("{}{}", if enable { '-' } else { '+' }, other as char);
                let message = if st.dialect == DialectId::Bash {
                    format!("{flag}: invalid option\n{BASH_INVOCATION_USAGE}")
                } else {
                    format!("unknown option: {flag}")
                };
                return Err(CliError {
                    message,
                    exit_code: st.err_code,
                });
            }
        }
        ci += 1;
    }
    Ok((idx + if consumed_next { 2 } else { 1 }, end_options))
}

/// Returns the formatted `osh version` banner.
#[must_use]
pub const fn version_banner() -> &'static str {
    concat!(
        "osh ",
        env!("CARGO_PKG_VERSION"),
        " (multicall: zsh 5.9.3, bash 5.3, posix sh)\n"
    )
}

/// Returns the `--version` banner matching the invocation's entry kind and dialect.
#[must_use]
pub const fn version_banner_for(config: &CliConfig) -> &'static str {
    match (config.invocation.entry, config.dialect) {
        (EntryKind::Applet, DialectId::Bash) => "GNU bash, version 5.3.0(1)-osh\n",
        (EntryKind::Applet, DialectId::Zsh) => {
            concat!("zsh 5.9.3 (osh ", env!("CARGO_PKG_VERSION"), ")\n")
        }
        _ => version_banner(),
    }
}

/// Returns a concise BusyBox-style `osh help` usage summary.
#[must_use]
pub const fn help_text() -> &'static str {
    "Usage: osh [--no-jit] <applet> [args...]\n\
     \x20      osh <command> [args...]\n\
     \n\
     Applets:\n\
       zsh, bash, rbash, sh, dash, ksh\n\
       --no-jit <applet>      Disable Tier-2 JIT (or set OSH_NO_JIT=1)\n\
     \n\
     Commands:\n\
       setup [cmd]            Guided setup (shims, PATH block, MCP, undo)\n\
       shims-dir              Print compatibility shims directory (OSH_SHIMS_DIR override)\n\
       install-shims [dir]    Install shell symlinks into [dir]\n\
       doctor                 Check install, shims, cache, and terminal setup\n\
       login-shell [cmd]      Safely inspect, set, or revert login shell\n\
       cache [status|clear]   Inspect or clear bytecode cache\n\
       mcp [shell] [opts]     Run persistent MCP stdio JSON-RPC 2.0 server\n\
       version                Show version\n\
       help                   Show this help\n"
}

/// Returns the `--help` output matching the invocation's entry kind and dialect.
#[must_use]
pub const fn help_text_for(config: &CliConfig) -> &'static str {
    match (config.invocation.entry, config.dialect) {
        (EntryKind::Applet, DialectId::Bash) => BASH_HELP_TEXT,
        _ => help_text(),
    }
}
