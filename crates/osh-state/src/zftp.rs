//! Per-session state for Zsh's `zsh/zftp` FTP client module.

use std::collections::BTreeMap;

use osh_core::SmallBytes;

/// Connection and protocol metadata for one named `zftp` session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZftpSessionData {
    pub control_fd: Option<i32>,
    pub host: SmallBytes,
    pub ip: SmallBytes,
    pub port: u16,
    pub user: SmallBytes,
    pub account: SmallBytes,
    pub password: SmallBytes,
    pub pwd: SmallBytes,
    pub transfer_type: u8,
    pub mode: u8,
    pub system: SmallBytes,
    pub size: SmallBytes,
    pub last_code: u16,
    pub last_reply: SmallBytes,
    pub count: u64,
    pub params: Vec<SmallBytes>,
}

impl Default for ZftpSessionData {
    fn default() -> Self {
        Self {
            control_fd: None,
            host: SmallBytes::empty(),
            ip: SmallBytes::empty(),
            port: 21,
            user: SmallBytes::empty(),
            account: SmallBytes::empty(),
            password: SmallBytes::empty(),
            pwd: SmallBytes::empty(),
            transfer_type: b'A',
            mode: b'S',
            system: SmallBytes::empty(),
            size: SmallBytes::empty(),
            last_code: 0,
            last_reply: SmallBytes::empty(),
            count: 0,
            params: Vec::new(),
        }
    }
}

/// Multi-session `zsh/zftp` client state stored in [`crate::SessionState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZftpState {
    pub current: SmallBytes,
    pub sessions: BTreeMap<SmallBytes, ZftpSessionData>,
}

impl Default for ZftpState {
    fn default() -> Self {
        let current = SmallBytes::from("default");
        let mut sessions = BTreeMap::new();
        sessions.insert(current.clone(), ZftpSessionData::default());
        Self { current, sessions }
    }
}

impl ZftpState {
    /// Returns a reference to the active session.
    #[must_use]
    pub fn current_session(&self) -> Option<&ZftpSessionData> {
        self.sessions.get(&self.current)
    }

    /// Returns a mutable reference to the active session, creating it if absent.
    pub fn current_session_mut(&mut self) -> &mut ZftpSessionData {
        self.sessions.entry(self.current.clone()).or_default()
    }
}
