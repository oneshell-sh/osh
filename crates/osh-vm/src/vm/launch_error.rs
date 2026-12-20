//! Why an external command could not be started.

use osh_core::{DialectId, ExitStatus, NulFreeBytes};
use osh_state::{Message, ShellState};
use osh_sys::{OsWorld, SysError};

use crate::vm::autoload::read_shebang;
use crate::vm::diag::write_diag_stderr;
use crate::vm::xtrace::format_zsh_visible_bytes;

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
            && dialect != DialectId::Zsh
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
            let _ = osh_sys::write_all_fd(world, osh_core::Fd::STDERR, &line);
        } else {
            write_diag_stderr(state, world, prefix, text.as_bytes());
        }
        self.status(dialect)
    }
}
