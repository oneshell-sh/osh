//! Zero-dependency Zsh-compatible CLI argument parser for `osh`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

use osh_core::{DialectId, SmallBytes};
use osh_state::EmulationMode;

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
}

const BASH_INVOCATION_USAGE: &str = "\
bash [GNU long option] [option] ...\n\
bash [GNU long option] [option] script-file ...\n\
GNU long options:\n\
\t--debug\n\
\t--debugger\n\
\t--dump-po-strings\n\
\t--dump-strings\n\
\t--help\n\
\t--init-file\n\
\t--login\n\
\t--noediting\n\
\t--noprofile\n\
\t--norc\n\
\t--posix\n\
\t--pretty-print\n\
\t--rcfile\n\
\t--restricted\n\
\t--verbose\n\
\t--version\n\
Shell options:\n\
\t-ilrsD or -c command or -O shopt_option\t\t(invocation only)\n\
\t-abefhkmnptuvxBCEHPT or -o option";

/// Parsed CLI configuration for an `osh` invocation.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct CliConfig {
    pub mode: RunMode,
    pub dialect: DialectId,
    pub dialect_explicit: bool,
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
    pub raw_argv0: SmallBytes,
    pub arg0: SmallBytes,
    pub positional: Vec<SmallBytes>,
    pub short_opts: Vec<(u8, bool)>,
    pub named_opts: Vec<(String, bool)>,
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

/// Detects default dialect from `argv[0]` basename for BusyBox-style symlink dispatch
/// (`-sh`/`/bin/sh` -> POSIX, `-bash`/`bash` -> Bash, else Zsh).
fn dialect_from_argv0(raw_arg0: &[u8]) -> Result<DialectId, CliError> {
    let base = raw_arg0.rsplit(|&b| b == b'/').next().unwrap_or(raw_arg0);
    let name = base.strip_prefix(b"-").unwrap_or(base);
    match name {
        b"sh" | b"dash" => Ok(DialectId::Posix),
        b"bash" | b"rbash" => Ok(DialectId::Bash),
        b"fish" => Err(no_fish(2)),
        _ => Ok(DialectId::Zsh),
    }
}

/// Parses Zsh-compatible `osh` command-line arguments from `args` (including `argv[0]`).
///
/// # Errors
///
/// Returns [`CliError`] on unknown options or missing option arguments (`-c`, `-o`, `--dialect`).
pub fn parse_args<I>(args: I) -> Result<CliConfig, CliError>
where
    I: IntoIterator<Item = OsString>,
{
    let raw_args: Vec<SmallBytes> = args
        .into_iter()
        .map(|s| SmallBytes::from_slice(s.as_bytes()))
        .collect();

    let raw_arg0 = raw_args
        .first()
        .cloned()
        .unwrap_or_else(|| SmallBytes::from("osh"));
    let mut login = raw_arg0.as_bytes().starts_with(b"-");
    let mut dialect = dialect_from_argv0(raw_arg0.as_bytes())?;
    let mut dialect_explicit = false;
    let mut emulate: Option<EmulationMode> = None;
    let base_name = raw_arg0
        .as_bytes()
        .rsplit(|&b| b == b'/')
        .next()
        .unwrap_or(raw_arg0.as_bytes());
    let mut sh_letters =
        dialect == DialectId::Posix || base_name.strip_prefix(b"-").unwrap_or(base_name) == b"ksh";
    let err_code = if dialect == DialectId::Zsh { 1 } else { 2 };
    let mut no_rcs = false;
    let mut no_profile = false;
    let mut no_editing = false;
    let mut restricted = base_name.strip_prefix(b"-").unwrap_or(base_name) == b"rbash";
    let mut pretty_print = false;
    let mut init_file: Option<SmallBytes> = None;
    let mut interactive = false;
    let mut interactive_explicit: Option<bool> = None;
    let mut read_stdin = false;
    let mut jit_enabled = true;
    let mut cmd_flag = false;
    let mut short_opts: Vec<(u8, bool)> = Vec::new();
    let mut named_opts: Vec<(String, bool)> = Vec::new();
    let mut bash_shopts: Vec<(String, bool)> = Vec::new();

    let mut idx = 1usize;
    while idx < raw_args.len() {
        let bytes = raw_args[idx].as_bytes();
        if bytes == b"--" || bytes == b"-" {
            idx += 1;
            break;
        }
        if bytes == b"--version" {
            return Ok(CliConfig {
                mode: RunMode::Version,
                dialect,
                dialect_explicit,
                emulate,
                no_rcs: true,
                no_profile,
                no_editing,
                restricted,
                pretty_print,
                init_file,
                interactive: false,
                interactive_explicit: Some(false),
                login: false,
                jit_enabled,
                raw_argv0: raw_arg0.clone(),
                arg0: raw_arg0,
                positional: Vec::new(),
                short_opts,
                named_opts,
                bash_shopts,
            });
        }
        if bytes == b"--help" {
            return Ok(CliConfig {
                mode: RunMode::Help,
                dialect,
                dialect_explicit,
                emulate,
                no_rcs: true,
                no_profile,
                no_editing,
                restricted,
                pretty_print,
                init_file,
                interactive: false,
                interactive_explicit: Some(false),
                login: false,
                jit_enabled,
                raw_argv0: raw_arg0.clone(),
                arg0: raw_arg0,
                positional: Vec::new(),
                short_opts,
                named_opts,
                bash_shopts,
            });
        }
        if bytes == b"--emulate" {
            if idx != 1 {
                return Err(CliError {
                    message: "--emulate: must precede other options".to_owned(),
                    exit_code: 1,
                });
            }
            idx += 1;
            let Some(val) = raw_args.get(idx) else {
                return Err(CliError {
                    message: "--emulate: argument required".to_owned(),
                    exit_code: 1,
                });
            };
            let name = val.as_bytes();
            let mode = EmulationMode::from_shell_name(name.strip_prefix(b"-").unwrap_or(name));
            emulate = Some(mode);
            sh_letters = matches!(mode, EmulationMode::Sh | EmulationMode::Ksh);
            idx += 1;
            continue;
        }
        if bytes == b"--no-rcs" {
            no_rcs = true;
            idx += 1;
            continue;
        }
        if bytes == b"--login" {
            login = true;
            idx += 1;
            continue;
        }
        if bytes == b"--no-jit" {
            jit_enabled = false;
            idx += 1;
            continue;
        }
        if bytes == b"--dialect" {
            idx += 1;
            let Some(val) = raw_args.get(idx) else {
                return Err(CliError {
                    message: "option requires an argument: --dialect".to_owned(),
                    exit_code: err_code,
                });
            };
            dialect = parse_dialect(val.as_bytes(), err_code)?;
            dialect_explicit = true;
            sh_letters = dialect == DialectId::Posix;
            idx += 1;
            continue;
        }
        if let Some(rest) = bytes.strip_prefix(b"--dialect=") {
            dialect = parse_dialect(rest, err_code)?;
            dialect_explicit = true;
            sh_letters = dialect == DialectId::Posix;
            idx += 1;
            continue;
        }
        if dialect == DialectId::Bash {
            match bytes {
                b"--posix" => {
                    named_opts.push(("posix".to_owned(), true));
                    idx += 1;
                    continue;
                }
                b"--restricted" => {
                    restricted = true;
                    idx += 1;
                    continue;
                }
                b"--pretty-print" => {
                    pretty_print = true;
                    idx += 1;
                    continue;
                }
                b"--norc" => {
                    no_rcs = true;
                    idx += 1;
                    continue;
                }
                b"--noprofile" => {
                    no_profile = true;
                    idx += 1;
                    continue;
                }
                b"--noediting" => {
                    no_editing = true;
                    idx += 1;
                    continue;
                }
                b"--verbose" => {
                    short_opts.push((b'v', true));
                    idx += 1;
                    continue;
                }
                b"--debug" | b"--debugger" | b"--dump-po-strings" | b"--dump-strings" => {
                    idx += 1;
                    continue;
                }
                b"--init-file" | b"--rcfile" => {
                    idx += 1;
                    let Some(val) = raw_args.get(idx) else {
                        return Err(CliError {
                            message: format!(
                                "option `{}` requires an argument",
                                String::from_utf8_lossy(bytes)
                            ),
                            exit_code: 2,
                        });
                    };
                    init_file = Some(val.clone());
                    idx += 1;
                    continue;
                }
                _ => {}
            }
        }
        if bytes.starts_with(b"--") {
            let opt = String::from_utf8_lossy(bytes);
            let message = if dialect == DialectId::Bash {
                format!("{opt}: invalid option\n{BASH_INVOCATION_USAGE}")
            } else {
                format!("unknown option: {opt}")
            };
            return Err(CliError {
                message,
                exit_code: if dialect == DialectId::Bash {
                    2
                } else {
                    err_code
                },
            });
        }

        if bytes.len() >= 2 && (bytes[0] == b'-' || bytes[0] == b'+') {
            let enable = bytes[0] == b'-';
            let mut ci = 1usize;
            let mut consumed_next = false;
            let mut end_options = false;
            while ci < bytes.len() {
                match bytes[ci] {
                    b'b' if enable && !sh_letters => {
                        end_options = true;
                        break;
                    }
                    b'c' if enable => cmd_flag = true,
                    b'f' if !sh_letters => {
                        if dialect == DialectId::Bash {
                            short_opts.push((b'f', enable));
                        } else {
                            no_rcs = enable;
                        }
                    }
                    b'i' => {
                        interactive = enable;
                        interactive_explicit = Some(enable);
                    }
                    b'l' => login = enable,
                    b's' => read_stdin = enable,
                    b'o' => {
                        let opt = if ci + 1 < bytes.len() {
                            String::from_utf8_lossy(&bytes[ci + 1..]).into_owned()
                        } else if let Some(next) = raw_args.get(idx + 1) {
                            consumed_next = true;
                            String::from_utf8_lossy(next.as_bytes()).into_owned()
                        } else {
                            return Err(CliError {
                                message: "option requires an argument: -o".to_owned(),
                                exit_code: err_code,
                            });
                        };
                        named_opts.push((opt, enable));
                        break;
                    }
                    b'O' if dialect == DialectId::Bash => {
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
                        bash_shopts.push((opt, enable));
                        break;
                    }
                    b'r' if dialect == DialectId::Bash && enable => {
                        restricted = true;
                    }
                    b'D' if dialect == DialectId::Bash && enable => {}
                    other
                        if dialect == DialectId::Bash
                            && osh_state::ShellState::bash_option_for_letter(other).is_some() =>
                    {
                        short_opts.push((other, enable));
                    }
                    other
                        if dialect != DialectId::Bash
                            && osh_state::zsh_options::resolve_short_option(other, sh_letters)
                                .is_some() =>
                    {
                        short_opts.push((other, enable));
                    }
                    other => {
                        let flag = format!("{}{}", if enable { '-' } else { '+' }, other as char);
                        let (message, code) = if dialect == DialectId::Bash {
                            (
                                format!("{flag}: invalid option\n{BASH_INVOCATION_USAGE}"),
                                2,
                            )
                        } else {
                            (format!("unknown option: {flag}"), err_code)
                        };
                        return Err(CliError {
                            message,
                            exit_code: code,
                        });
                    }
                }
                ci += 1;
            }
            idx += if consumed_next { 2 } else { 1 };
            if end_options {
                break;
            }
            continue;
        }

        break;
    }

    if cmd_flag {
        let Some(cmd) = raw_args.get(idx).cloned() else {
            return Err(CliError {
                message: if dialect == DialectId::Bash {
                    "-c: option requires an argument".to_owned()
                } else {
                    "string expected after -c".to_owned()
                },
                exit_code: if dialect == DialectId::Bash {
                    2
                } else {
                    err_code
                },
            });
        };
        let rest = &raw_args[idx + 1..];
        let (arg0, positional) = if let Some((first, tail)) = rest.split_first() {
            (first.clone(), tail.to_vec())
        } else {
            (raw_arg0.clone(), Vec::new())
        };
        return Ok(CliConfig {
            mode: RunMode::Command(cmd),
            dialect,
            dialect_explicit,
            emulate,
            no_rcs,
            no_profile,
            no_editing,
            restricted,
            pretty_print,
            init_file,
            interactive,
            interactive_explicit,
            login,
            jit_enabled,
            raw_argv0: raw_arg0,
            arg0,
            positional,
            short_opts,
            named_opts,
            bash_shopts,
        });
    }

    if !read_stdin && let Some((script, tail)) = raw_args[idx..].split_first() {
        return Ok(CliConfig {
            mode: RunMode::Script(script.clone()),
            dialect,
            dialect_explicit,
            emulate,
            no_rcs,
            no_profile,
            no_editing,
            restricted,
            pretty_print,
            init_file,
            interactive,
            interactive_explicit,
            login,
            jit_enabled,
            raw_argv0: raw_arg0,
            arg0: script.clone(),
            positional: tail.to_vec(),
            short_opts,
            named_opts,
            bash_shopts,
        });
    }

    Ok(CliConfig {
        mode: RunMode::Stdin,
        dialect,
        dialect_explicit,
        emulate,
        no_rcs,
        no_profile,
        no_editing,
        restricted,
        pretty_print,
        init_file,
        interactive,
        interactive_explicit,
        login,
        jit_enabled,
        raw_argv0: raw_arg0.clone(),
        arg0: raw_arg0,
        positional: raw_args[idx..].to_vec(),
        short_opts,
        named_opts,
        bash_shopts,
    })
}

/// `osh` has no Fish parser, and reading Fish code as Zsh would give wrong results.
fn no_fish(exit_code: i32) -> CliError {
    CliError {
        message: "the fish dialect is not supported yet".to_owned(),
        exit_code,
    }
}

fn parse_dialect(raw: &[u8], exit_code: i32) -> Result<DialectId, CliError> {
    match raw {
        b"zsh" => Ok(DialectId::Zsh),
        b"posix" | b"sh" => Ok(DialectId::Posix),
        b"bash" => Ok(DialectId::Bash),
        b"fish" => Err(no_fish(exit_code)),
        _ => Err(CliError {
            message: format!("unknown dialect: {}", String::from_utf8_lossy(raw)),
            exit_code,
        }),
    }
}

/// Returns the formatted `osh --version` banner.
#[must_use]
pub const fn version_banner() -> &'static str {
    "osh 0.1.0 (zsh 5.9.2 compatible)\n"
}

/// Returns a concise `osh --help` usage summary.
#[must_use]
pub const fn help_text() -> &'static str {
    "Usage: osh [options] [script [args...]]\n\
     Options:\n\
       -c <cmd>           Execute command string\n\
       -f, --no-rcs       Skip startup RC files\n\
       -i                 Interactive shell\n\
       -l, --login        Login shell\n\
       -s                 Read commands from stdin\n\
       -e / +e            Enable/disable errexit\n\
       -u / +u            Enable/disable nounset\n\
       -o <opt> / +o <opt> Enable/disable named Zsh option\n\
       --dialect <name>   Select dialect (zsh|posix|bash|fish)\n\
       --no-jit           Disable Tier-2 JIT\n\
       --version          Show version\n"
}
