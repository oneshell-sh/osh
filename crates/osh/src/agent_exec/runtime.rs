//! Shared shell-slot types and MCP error/startup formatting helpers.

use std::borrow::Cow;

use osh_core::{DialectId, Fd};
use osh_sys::UnixWorld;

use super::write_all_raw;
use crate::agent_cli::resolve_agent_shell;
use crate::agent_json::JsonWriter;

pub(crate) const MAX_SNAPSHOTS: usize = 16;
pub(crate) const SLOT_COUNT: usize = 4;
pub(crate) const WRITER_INIT_CAP: usize = 4096;
pub(crate) const WRITER_MAX_CAP: usize = 256 * 1024;

/// Borrowed temporary environment override pair for one `exec` turn.
pub(crate) type EnvOverride<'a> = (Cow<'a, str>, Cow<'a, str>);

/// Fixed slot index for each shell dialect supported by `osh mcp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ShellSlot {
    Bash = 0,
    Zsh = 1,
    Sh = 2,
    Dash = 3,
}

impl ShellSlot {
    pub(crate) const ALL: [Self; SLOT_COUNT] = [Self::Bash, Self::Zsh, Self::Sh, Self::Dash];

    #[inline]
    pub(crate) const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Sh => "sh",
            Self::Dash => "dash",
        }
    }

    pub(crate) fn dialect(self) -> DialectId {
        crate::invocation::resolve_applet(self.as_str().as_bytes())
            .map(|id| id.dialect)
            .unwrap_or(DialectId::Bash)
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let (_, name) = resolve_agent_shell(raw)?;
        match name.as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "sh" => Ok(Self::Sh),
            "dash" => Ok(Self::Dash),
            _ => Err(format!(
                "invalid shell '{raw}': expected zsh, bash, sh, or dash"
            )),
        }
    }
}

/// Writes an MCP-native runtime tool error JSON object into `writer`.
pub(crate) fn write_tool_error(writer: &mut JsonWriter, shell: &str, msg: &str) {
    writer.clear();
    writer.raw("{\"ok\":false,\"shell\":");
    writer.write_str(shell);
    writer.raw(",\"error\":");
    writer.write_str(msg);
    writer.raw("}");
}

/// Emits a startup error message on stderr and returns CLI exit code `2`.
pub(crate) fn startup_err(msg: &str) -> i32 {
    let mut world = UnixWorld::new();
    let line = format!("osh: {msg}\n");
    let _ = write_all_raw(&mut world, Fd::STDERR, line.as_bytes());
    2
}
