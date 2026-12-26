//! Host-enforced execution policy for agent inspection and sandboxed execution.

use osh_core::SmallBytes;

/// Execution policy attached to [`crate::CoreState`] to restrict external commands,
/// write redirections, and network access at runtime.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecPolicy {
    pub no_external: bool,
    pub no_write_redir: bool,
    pub no_network: bool,
    pub allow_cmds: Vec<SmallBytes>,
    pub deny_cmds: Vec<SmallBytes>,
}

impl ExecPolicy {
    /// Returns `true` when at least one restriction or command filter is configured.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.no_external
            || self.no_write_redir
            || self.no_network
            || !self.allow_cmds.is_empty()
            || !self.deny_cmds.is_empty()
    }

    /// Returns `true` if `path` targets Bash/Zsh virtual TCP or UDP sockets.
    #[must_use]
    pub fn is_network_path(path: &[u8]) -> bool {
        path.starts_with(b"/dev/tcp/") || path.starts_with(b"/dev/udp/")
    }

    /// Returns `true` if `module` is a Zsh networking module.
    #[must_use]
    pub fn is_network_module(module: &[u8]) -> bool {
        matches!(module, b"zsh/net/tcp" | b"zsh/net/socket" | b"zsh/zftp")
            || module.starts_with(b"zsh/net/")
    }

    /// Extracts the final path component of `cmd`.
    #[must_use]
    pub fn basename(cmd: &[u8]) -> &[u8] {
        cmd.rsplit(|&b| b == b'/').next().unwrap_or(cmd)
    }

    fn matches_list(list: &[SmallBytes], cmd: &[u8]) -> bool {
        let base = Self::basename(cmd);
        list.iter().any(|entry| {
            let pat = entry.as_bytes();
            if pat.contains(&b'/') {
                cmd == pat
            } else {
                base == pat || cmd == pat
            }
        })
    }

    /// Checks whether invoking external command `cmd` is permitted.
    ///
    /// # Errors
    ///
    /// Returns a human-readable denial reason when blocked by `deny_cmds`, `no_external`,
    /// or `allow_cmds`.
    pub fn check_external(&self, cmd: &[u8]) -> Result<(), String> {
        let name = String::from_utf8_lossy(cmd);
        if Self::matches_list(&self.deny_cmds, cmd) {
            return Err(format!("command denied: {name}"));
        }
        if self.no_external {
            return Err(format!("external command denied: {name}"));
        }
        if !self.allow_cmds.is_empty() && !Self::matches_list(&self.allow_cmds, cmd) {
            return Err(format!("command not allowed: {name}"));
        }
        Ok(())
    }

    /// Checks a resolved executable path together with the command name as invoked.
    ///
    /// `deny_cmds` matches either name, `no_external` denies unconditionally, and
    /// `allow_cmds` is checked against the resolved `program` path so symlinks cannot
    /// bypass an allowlist.
    ///
    /// # Errors
    ///
    /// Returns a human-readable denial reason when blocked.
    pub fn check_external_resolved(&self, program: &[u8], invoked: &[u8]) -> Result<(), String> {
        if Self::matches_list(&self.deny_cmds, invoked) {
            return Err(format!(
                "command denied: {}",
                String::from_utf8_lossy(invoked)
            ));
        }
        self.check_external(program)
    }

    /// Checks whether a write-capable redirection to `target` is permitted.
    ///
    /// # Errors
    ///
    /// Returns a human-readable denial reason when `no_write_redir` is enabled.
    pub fn check_write_redir(&self, target: &[u8]) -> Result<(), String> {
        if self.no_write_redir {
            return Err(format!(
                "write redirection denied: {}",
                String::from_utf8_lossy(target)
            ));
        }
        Ok(())
    }

    /// Checks whether opening `target` is permitted under `no_network`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable denial reason when `no_network` blocks a virtual socket path.
    pub fn check_network(&self, target: &[u8]) -> Result<(), String> {
        if self.no_network && Self::is_network_path(target) {
            return Err(format!(
                "network access denied: {}",
                String::from_utf8_lossy(target)
            ));
        }
        Ok(())
    }

    /// Checks whether loading Zsh module `module` is permitted under `no_network`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable denial reason when `no_network` blocks a network module.
    pub fn check_network_module(&self, module: &[u8]) -> Result<(), String> {
        if self.no_network && Self::is_network_module(module) {
            return Err(format!(
                "network access denied: module {}",
                String::from_utf8_lossy(module)
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_inactive_and_allows_all() {
        let p = ExecPolicy::default();
        assert!(!p.is_active());
        assert!(p.check_external(b"/bin/echo").is_ok());
        assert!(p.check_write_redir(b"/tmp/out").is_ok());
        assert!(p.check_network(b"/dev/tcp/127.0.0.1/80").is_ok());
        assert!(p.check_network_module(b"zsh/zftp").is_ok());
    }

    #[test]
    fn deny_and_allow_rules_match_basename_and_exact_paths() {
        let deny = ExecPolicy {
            deny_cmds: vec![SmallBytes::from("rm"), SmallBytes::from("/usr/bin/curl")],
            ..ExecPolicy::default()
        };
        assert!(deny.is_active());
        assert!(deny.check_external(b"/bin/rm").is_err());
        assert!(deny.check_external(b"rm").is_err());
        assert!(deny.check_external(b"/usr/bin/curl").is_err());
        assert!(deny.check_external(b"/opt/bin/curl").is_ok());
        assert!(deny.check_external(b"/bin/echo").is_ok());

        let allow = ExecPolicy {
            allow_cmds: vec![
                SmallBytes::from("echo"),
                SmallBytes::from("/usr/bin/printf"),
            ],
            ..ExecPolicy::default()
        };
        assert!(allow.check_external_resolved(b"/bin/echo", b"echo").is_ok());
        assert!(
            allow
                .check_external_resolved(b"/usr/bin/printf", b"printf")
                .is_ok()
        );
        assert!(allow.check_external_resolved(b"/bin/cat", b"echo").is_err());
        assert!(allow.check_external_resolved(b"/bin/cat", b"cat").is_err());

        let no_ext = ExecPolicy {
            no_external: true,
            ..ExecPolicy::default()
        };
        assert!(no_ext.check_external(b"/bin/true").is_err());
    }

    #[test]
    fn write_redir_and_network_checks() {
        let p = ExecPolicy {
            no_write_redir: true,
            no_network: true,
            ..ExecPolicy::default()
        };
        assert!(p.check_write_redir(b"out.txt").is_err());
        assert!(p.check_network(b"/dev/tcp/example.com/80").is_err());
        assert!(p.check_network(b"/dev/udp/example.com/53").is_err());
        assert!(p.check_network(b"/dev/null").is_ok());
        assert!(p.check_network_module(b"zsh/net/tcp").is_err());
        assert!(p.check_network_module(b"zsh/net/socket").is_err());
        assert!(p.check_network_module(b"zsh/zftp").is_err());
        assert!(p.check_network_module(b"zsh/stat").is_ok());
    }
}
