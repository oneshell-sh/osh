//! Why an external command could not be started.

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes};
use osh_sys::{OpenFlags, OsWorld, SysError, write_all_fd};

use crate::diag::{Message, format_zsh_visible_bytes, write_diag_stderr};
use crate::shell_state::ShellState;

/// Parses the `#!<interp>[ <arg>]` line of an executable script (max 128 bytes).
pub fn read_shebang<W: OsWorld>(
    world: &mut W,
    program: &NulFreeBytes,
) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let fd = world.open_fd(program, OpenFlags::READ_ONLY, 0).ok()?;
    let mut buf = [0u8; 128];
    let n = world.read_fd(fd, &mut buf).unwrap_or(0);
    let _ = world.close_fd(fd);
    let rest = buf[..n].strip_prefix(b"#!")?;
    let nl_pos = rest.iter().position(|&b| b == b'\n');
    if nl_pos.is_none() && n == buf.len() {
        return None;
    }
    let line = rest[..nl_pos.unwrap_or(rest.len())]
        .strip_suffix(b"\r")
        .unwrap_or(&rest[..nl_pos.unwrap_or(rest.len())]);
    let trimmed = line
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t'))
        .map_or(&[][..], |s| &line[s..]);
    let split = trimmed
        .iter()
        .position(|b| matches!(b, b' ' | b'\t'))
        .unwrap_or(trimmed.len());
    let interp = &trimmed[..split];
    if interp.is_empty() {
        return None;
    }
    let opt_arg = trimmed[split..].trim_ascii();
    Some((
        interp.to_vec(),
        (!opt_arg.is_empty()).then(|| opt_arg.to_vec()),
    ))
}

#[derive(Debug)]
pub enum LaunchError {
    /// No directory of `PATH` has the command.
    CommandNotFound,
    /// A restricted shell does not run commands by path.
    Restricted,
    /// The interpreter that the `#!` line names does not exist.
    BadInterpreter(Vec<u8>),
    System(SysError),
}

impl LaunchError {
    /// For a `command` without a slash that no directory of `PATH` has.
    #[must_use]
    pub fn unresolved(dialect: DialectId, command: &[u8]) -> Self {
        if command.is_empty() && dialect == DialectId::Zsh {
            Self::System(SysError::PERMISSION_DENIED)
        } else {
            Self::CommandNotFound
        }
    }

    /// Explains why `program` could not be started, given the error of the system.
    pub fn new<W: OsWorld>(
        dialect: DialectId,
        world: &mut W,
        program: &NulFreeBytes,
        error: SysError,
    ) -> Self {
        if error.is_permission_denied()
            && dialect.caps().diag_style == osh_core::DiagStyle::PosixBash
            && world.stat(program).is_ok_and(|meta| meta.is_dir)
        {
            return Self::System(SysError::IS_A_DIRECTORY);
        }
        if !error.is_not_found() {
            return Self::System(error);
        }
        read_shebang(world, program).map_or(Self::System(error), |(interpreter, _)| {
            Self::BadInterpreter(interpreter)
        })
    }

    #[must_use]
    pub fn status(&self, dialect: DialectId) -> ExitStatus {
        let is_zsh = dialect == DialectId::Zsh;
        match self {
            Self::CommandNotFound => ExitStatus::NOT_FOUND,
            Self::Restricted => ExitStatus::FAILURE,
            Self::BadInterpreter(_) if is_zsh => ExitStatus::NOT_FOUND,
            Self::BadInterpreter(_) => ExitStatus::NOT_EXECUTABLE,
            Self::System(error) => {
                let is_missing = if is_zsh {
                    !error.is_permission_denied() && !error.is_exec_format()
                } else {
                    error.is_not_found()
                };
                if is_missing {
                    ExitStatus::NOT_FOUND
                } else {
                    ExitStatus::NOT_EXECUTABLE
                }
            }
        }
    }

    /// Writes the error message for `command` and returns the status that the command gets.
    ///
    /// `builtin` is the builtin that ran the command, if Bash is to name it.
    pub fn report<W: OsWorld>(
        self,
        state: &ShellState,
        world: &mut W,
        command: &[u8],
        builtin: Option<&str>,
    ) -> ExitStatus {
        let dialect = state.core.options.dialect;
        let is_zsh = dialect == DialectId::Zsh;
        let command_buf;
        let command = if is_zsh {
            command_buf = format_zsh_visible_bytes(state, command);
            String::from_utf8_lossy(&command_buf)
        } else {
            state.bash_quoter().ansi_c_if_unprintable(command)
        };
        let mut prefix = None;
        let text = match &self {
            Self::CommandNotFound if is_zsh => format!("command not found: {command}"),
            Self::CommandNotFound if builtin.is_some() => {
                prefix = builtin;
                format!("{command}: not found")
            }
            Self::CommandNotFound => format!("{command}: command not found"),
            Self::Restricted if is_zsh => format!("{command}: restricted"),
            Self::Restricted => {
                format!("{command}: restricted: cannot specify `/' in command names")
            }
            Self::BadInterpreter(interpreter) => {
                let interpreter = String::from_utf8_lossy(interpreter);
                if is_zsh {
                    format!("{command}: bad interpreter: {interpreter}: no such file or directory")
                } else {
                    format!("{command}: {interpreter}: bad interpreter: No such file or directory")
                }
            }
            Self::System(error) if error.is_exec_format() && !is_zsh => {
                if builtin == Some("exec") {
                    prefix = builtin;
                }
                format!("{command}: cannot execute binary file: {}", error.reason())
            }
            Self::System(error) if !is_zsh && builtin == Some("exec") => {
                prefix = builtin;
                format!("{command}: cannot execute: {}", error.reason())
            }
            Self::System(error) => state.message(Message::System {
                subject: &command,
                reason: &error.reason(),
            }),
        };
        if !is_zsh && matches!(self, Self::BadInterpreter(_)) {
            let label = state.sh_diag_label();
            let mut line = Vec::with_capacity(label.len() + 2 + text.len() + 1);
            line.extend_from_slice(label);
            line.extend_from_slice(b": ");
            line.extend_from_slice(text.as_bytes());
            line.push(b'\n');
            let _ = write_all_fd(world, Fd::STDERR, &line);
        } else {
            write_diag_stderr(state, world, prefix, text.as_bytes());
        }
        self.status(dialect)
    }
}
