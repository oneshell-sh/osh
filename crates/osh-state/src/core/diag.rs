//! The text in front of error messages.

use osh_core::{DialectId, Fd, OptId, SmallBytes};
use osh_sys::{OsWorld, write_all_fd};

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
        if self.core.options.dialect.caps().diag_style == osh_core::DiagStyle::PosixBash {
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

    /// Bash: `script: line 3: builtin: ` (or `script:3: ` under `gnu_errfmt` without builtin).
    fn sh_diag_prefix(&self, builtin: Option<&str>) -> Vec<u8> {
        let mut buf = self.sh_diag_label().to_vec();
        if !self.core.interactive {
            let line = self.core.current_lineno.max(1);
            if builtin.is_none()
                && self.core.options.dialect == DialectId::Bash
                && self.get_bash_shopt("gnu_errfmt") == Some(true)
            {
                buf.extend_from_slice(format!(":{line}").as_bytes());
            } else {
                buf.extend_from_slice(format!(": line {line}").as_bytes());
            }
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

/// Formats the Zsh diagnostic prefix, using `$0`/source file + line number for top-level scripts and `-c`.
#[must_use]
pub fn zsh_diag_prefix(state: &ShellState, builtin: Option<&str>) -> Vec<u8> {
    if state.core.options.dialect == DialectId::Zsh
        && (state.core.current_source_file.is_some() || !state.core.arg0.is_empty())
    {
        let mut top_ctx: Option<&[u8]> = None;
        for frame in state.core.eval_context.iter().rev() {
            match frame.as_bytes() {
                b"shfunc" | b"file" => return state.diag_prefix(builtin),
                b"eval" if state.core.options.get(OptId::EvalLineno) => {
                    return state.diag_prefix(builtin);
                }
                b"toplevel" | b"cmdarg" => {
                    top_ctx = Some(frame.as_bytes());
                    break;
                }
                _ => {}
            }
        }
        let label: &[u8] = state
            .core
            .current_source_file
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(SmallBytes::as_bytes)
            .unwrap_or_else(|| {
                let b = state.core.arg0.as_bytes();
                b.rsplit(|&c| c == b'/').next().unwrap_or(b)
            });
        let include_line = state.core.current_lineno > 0
            && (state.core.current_source_file.is_some()
                || (top_ctx != Some(b"toplevel") && label != b"osh"));
        let mut buf = Vec::with_capacity(label.len() + builtin.map_or(0, |b| b.len() + 1) + 16);
        buf.extend_from_slice(label);
        if let Some(b) = builtin {
            buf.push(b':');
            buf.extend_from_slice(b.as_bytes());
        }
        if include_line {
            buf.push(b':');
            buf.extend_from_slice(state.core.current_lineno.to_string().as_bytes());
        }
        buf.extend_from_slice(b": ");
        return buf;
    }
    state.diag_prefix(builtin)
}

/// Writes `<zsh_diag_prefix><msg>\n` to stderr (best-effort).
pub fn write_diag_stderr<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    builtin: Option<&str>,
    msg: &[u8],
) {
    let mut buf = zsh_diag_prefix(state, builtin);
    buf.reserve(msg.len() + 1);
    buf.extend_from_slice(msg);
    buf.push(b'\n');
    let _ = write_all_fd(world, Fd::STDERR, &buf);
}

/// Formats raw bytes using Zsh `nicezputs` / `nicechar` visible escaping for error messages.
#[must_use]
pub fn format_zsh_visible_bytes(state: &ShellState, raw: &[u8]) -> Vec<u8> {
    let utf8_locale = state.core.options.get(OptId::Multibyte) && state.is_utf8_locale();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if utf8_locale && b >= 0x80 {
            match std::str::from_utf8(&raw[i..]) {
                Ok(s) => {
                    if let Some(ch) = s.chars().next() {
                        let len = ch.len_utf8();
                        out.extend_from_slice(&raw[i..i + len]);
                        i += len;
                        continue;
                    }
                }
                Err(e) if e.valid_up_to() > 0 => {
                    let valid = e.valid_up_to();
                    out.extend_from_slice(&raw[i..i + valid]);
                    i += valid;
                    continue;
                }
                Err(_) => {}
            }
        }
        push_nice_byte(b, &mut out);
        i += 1;
    }
    out
}

fn push_nice_byte(b: u8, out: &mut Vec<u8>) {
    if b >= 0x80 {
        out.extend_from_slice(b"\\M-");
        let lo = b & 0x7f;
        if lo < 0x20 {
            out.push(b'^');
            out.push(lo + 0x40);
        } else if lo == 0x7f {
            out.extend_from_slice(b"^?");
        } else {
            out.push(lo);
        }
    } else if b < 0x20 {
        out.push(b'^');
        out.push(b + 0x40);
    } else if b == 0x7f {
        out.extend_from_slice(b"^?");
    } else {
        out.push(b);
    }
}
