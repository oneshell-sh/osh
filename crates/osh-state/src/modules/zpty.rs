//! Typed runtime table entry for the `zsh/zpty` module.

use osh_core::{Pgid, Pid, SmallBytes};

use crate::private_fd::PrivateFdHandle;

/// Typed lifecycle record for an active `zsh/zpty` pseudo-terminal session.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ZptyEntry {
    pub master_fd: PrivateFdHandle,
    pub pid: Pid,
    pub pgid: Pgid,
    pub reaped: bool,
    pub exit_status: Option<i32>,
    pub nonblocking: bool,
    pub echo: bool,
    pub cmdline: SmallBytes,
}

impl ZptyEntry {
    /// Marks the PTY child as reaped and records its wait status if known.
    #[inline]
    pub fn mark_reaped(&mut self, exit_status: Option<i32>) {
        self.reaped = true;
        if exit_status.is_some() {
            self.exit_status = exit_status;
        }
    }
}
