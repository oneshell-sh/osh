//! The text in front of error messages.

use osh_core::{DialectId, OptId};

use crate::scope::{ScopeKind, StateError};
use crate::shell_state::ShellState;

/// An error whose wording depends on the dialect.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Message<'a> {
    Readonly {
        name: &'a str,
    },
    NotIdentifier {
        text: &'a str,
    },
    /// `option` is written as given, for example `-x`.
    BadOption {
        option: &'a str,
    },
    /// The system refused to do something with `subject`, for the `reason` the C library gives.
    System {
        subject: &'a str,
        reason: &'a str,
    },
    /// `noclobber` keeps a redirection from overwriting `path`.
    FileExists {
        path: &'a str,
    },
    /// No variable or function is called `name`.
    NotFound {
        name: &'a str,
    },
}

impl Message<'_> {
    #[must_use]
    pub fn text(self, dialect: DialectId) -> String {
        let is_zsh = dialect == DialectId::Zsh;
        match self {
            Self::Readonly { name } if is_zsh => format!("read-only variable: {name}"),
            Self::Readonly { name } => format!("{name}: readonly variable"),
            Self::NotIdentifier { text } if is_zsh => format!("not an identifier: {text}"),
            Self::NotIdentifier { text } => format!("`{text}': not a valid identifier"),
            Self::BadOption { option } if is_zsh => format!("bad option: {option}"),
            Self::BadOption { option } => format!("{option}: invalid option"),
            Self::System { subject, reason } if is_zsh => {
                format!("{}: {subject}", lowercase_first(reason))
            }
            Self::System { subject, reason } => format!("{subject}: {reason}"),
            Self::FileExists { path } if is_zsh => format!("file exists: {path}"),
            Self::FileExists { path } => format!("{path}: cannot overwrite existing file"),
            Self::NotFound { name } if is_zsh => format!("no such variable: {name}"),
            Self::NotFound { name } => format!("{name}: not found"),
        }
    }
}

/// Zsh writes the texts of the C library in lower case, except `I/O error`.
fn lowercase_first(reason: &str) -> String {
    let mut chars = reason.chars();
    match chars.next() {
        Some(first) if !reason.starts_with("I/O") => {
            format!("{}{}", first.to_ascii_lowercase(), chars.as_str())
        }
        _ => reason.to_owned(),
    }
}

impl ShellState {
    /// The wording of `message` in the current dialect.
    #[must_use]
    pub fn message(&self, message: Message<'_>) -> String {
        message.text(self.core.options.dialect)
    }

    /// Describes `err` with the names of the variables involved.
    #[must_use]
    pub fn describe_error(&self, err: &StateError) -> String {
        if let StateError::ReadonlyVariable { name } = err
            && let Some(name) = self.core.interner.try_resolve(*name)
        {
            let name = String::from_utf8_lossy(name);
            return self.message(Message::Readonly { name: &name });
        }
        err.format_with_interner(&self.core.interner)
    }

    /// The text in front of an error message, as the current dialect writes it.
    #[must_use]
    pub fn diag_prefix(&self, builtin: Option<&str>) -> Vec<u8> {
        if self.core.options.dialect != DialectId::Zsh {
            return self.sh_diag_prefix(builtin);
        }
        let ctx = self.zsh_diag_context();
        let mut buf = Vec::with_capacity(builtin.map_or(16, |b| b.len() + 20));
        if let Some((label, lineno)) = ctx {
            buf.extend_from_slice(label);
            if let Some(b) = builtin {
                buf.push(b':');
                buf.extend_from_slice(b.as_bytes());
            }
            if lineno > 0 {
                buf.push(b':');
                buf.extend_from_slice(lineno.to_string().as_bytes());
            }
            buf.extend_from_slice(b": ");
        } else {
            buf.extend_from_slice(b"osh: ");
            if let Some(b) = builtin {
                buf.extend_from_slice(b.as_bytes());
                buf.extend_from_slice(b": ");
            }
        }
        buf
    }

    /// The function, `eval` or file that an error message in Zsh names, with the line in it.
    fn zsh_diag_context(&self) -> Option<(&[u8], u32)> {
        for frame in self.core.eval_context.iter().rev() {
            match frame.as_bytes() {
                b"shfunc" => {
                    return self
                        .core
                        .scopes
                        .frames
                        .iter()
                        .rev()
                        .find_map(|f| match f.kind {
                            ScopeKind::Function { name, .. } => self
                                .core
                                .interner
                                .try_resolve(name)
                                .map(|n| (n, self.core.current_lineno)),
                            _ => None,
                        });
                }
                b"eval" if self.core.options.get(OptId::EvalLineno) => {
                    return Some((b"(eval)".as_slice(), self.core.current_lineno.max(1)));
                }
                b"file" => {
                    return self
                        .core
                        .current_source_file
                        .as_ref()
                        .filter(|s| !s.is_empty())
                        .map(|s| (s.as_bytes(), self.core.current_lineno.max(1)));
                }
                b"toplevel" | b"cmdarg" => return None,
                _ => {}
            }
        }
        None
    }

    /// Bash: `script: line 3: builtin: `. An interactive shell leaves out the line.
    fn sh_diag_prefix(&self, builtin: Option<&str>) -> Vec<u8> {
        let mut buf = self.sh_diag_label().to_vec();
        if !self.core.interactive {
            buf.extend_from_slice(format!(": line {}", self.core.current_lineno.max(1)).as_bytes());
        }
        if let Some(builtin) = builtin {
            buf.extend_from_slice(b": ");
            buf.extend_from_slice(builtin.as_bytes());
        }
        buf.extend_from_slice(b": ");
        buf
    }

    /// The file that the running function was defined in, the script, or `$0`.
    #[must_use]
    pub fn sh_diag_label(&self) -> &[u8] {
        let function = self
            .core
            .scopes
            .frames
            .iter()
            .rev()
            .find_map(|f| match f.kind {
                ScopeKind::Function { name, .. } => Some(name),
                _ => None,
            });
        function
            .and_then(|name| self.core.functions.get(name))
            .and_then(|entry| entry.source_file.as_ref())
            .or(self.core.current_source_file.as_ref())
            .filter(|label| !label.is_empty())
            .unwrap_or(&self.core.arg0)
            .as_bytes()
    }
}
