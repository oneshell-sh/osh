//! Host-enforced execution policy for agent inspection and sandboxed execution.

use std::path::{Component, Path, PathBuf};

use osh_core::SmallBytes;

const MAX_SYMLINK_RESOLVE_DEPTH: usize = 40;

/// Execution policy attached to [`crate::CoreState`] to restrict external commands,
/// write redirections, and network access at runtime.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecPolicy {
    pub no_external: bool,
    pub no_write_redir: bool,
    pub no_network: bool,
    pub allow_cmds: Vec<SmallBytes>,
    pub deny_cmds: Vec<SmallBytes>,
    pub allow_write_dirs: Vec<SmallBytes>,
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
            || !self.allow_write_dirs.is_empty()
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
            return Err(format!("external commands disabled: {name}"));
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

    /// Checks whether a write-capable redirection to `raw_path` (relative to `cwd`) is permitted
    /// under `no_write_redir` and `allow_write_dirs`, resolving symlinks on existing ancestors
    /// and dangling final symlink targets.
    #[must_use]
    pub fn check_write_redir_resolved(&self, cwd: &str, raw_path: &str) -> Option<String> {
        if self.no_write_redir {
            return Some(format!("write redirection denied: {raw_path}"));
        }
        if self.allow_write_dirs.is_empty() {
            return None;
        }
        let target = resolve_target_path(cwd, raw_path);
        let allowed = self.allow_write_dirs.iter().any(|entry| {
            let raw_dir = String::from_utf8_lossy(entry.as_bytes());
            let dir = canonicalize_allow_dir(&raw_dir);
            if dir.is_empty() {
                return false;
            }
            target == dir
                || (dir == "/" && target.starts_with('/'))
                || (target.starts_with(&dir) && target.as_bytes().get(dir.len()) == Some(&b'/'))
        });
        if allowed {
            None
        } else {
            Some(format!("write outside allowed dirs: {raw_path}"))
        }
    }

    /// Checks both network and filesystem write/delete constraints for `raw_path` under `cwd`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable denial reason when blocked by `no_network`, `no_write_redir`,
    /// or `allow_write_dirs`.
    pub fn check_write_path(&self, cwd: &str, raw_path: &[u8]) -> Result<(), String> {
        self.check_network(raw_path)?;
        if let Some(reason) =
            self.check_write_redir_resolved(cwd, &String::from_utf8_lossy(raw_path))
        {
            return Err(reason);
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
                "network module denied: {}",
                String::from_utf8_lossy(module)
            ));
        }
        Ok(())
    }
}

/// Resolves `raw_path` relative to `cwd` by canonicalizing the longest existing ancestor
/// (following dangling symlinks up to `MAX_SYMLINK_RESOLVE_DEPTH` hops) and lexically
/// normalizing remaining `.` / `..` segments.
#[must_use]
pub fn resolve_target_path(cwd: &str, raw_path: &str) -> String {
    let base = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else if cwd.is_empty() {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(raw_path)
    } else {
        PathBuf::from(cwd).join(raw_path)
    };
    resolve_path_depth(&base, 0).to_string_lossy().into_owned()
}

/// Canonicalizes an `--allow-write-dir` entry using the same longest-existing-ancestor
/// resolution as [`resolve_target_path`].
#[must_use]
pub fn canonicalize_allow_dir(dir: &str) -> String {
    if dir.is_empty() {
        return String::new();
    }
    resolve_target_path("", dir)
}

fn resolve_path_depth(path: &Path, depth: usize) -> PathBuf {
    let mut cur = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&cur) {
            return apply_lexical_tail(canon, tail);
        }
        if depth < MAX_SYMLINK_RESOLVE_DEPTH
            && let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
            && let Ok(link_target) = std::fs::read_link(&cur)
        {
            let next_base = if link_target.is_absolute() {
                link_target
            } else {
                cur.parent()
                    .unwrap_or_else(|| Path::new("/"))
                    .join(link_target)
            };
            let resolved_link = resolve_path_depth(&next_base, depth + 1);
            return apply_lexical_tail(resolved_link, tail);
        }
        match cur.components().next_back() {
            Some(Component::Normal(name)) => {
                tail.push(name.to_os_string());
                if !cur.pop() {
                    break;
                }
            }
            Some(Component::ParentDir) => {
                tail.push(std::ffi::OsString::from(".."));
                if !cur.pop() {
                    break;
                }
            }
            Some(Component::CurDir) => {
                if !cur.pop() {
                    break;
                }
            }
            Some(Component::RootDir | Component::Prefix(_)) | None => break,
        }
    }
    apply_lexical_tail(cur, tail)
}

fn apply_lexical_tail(mut base: PathBuf, mut tail: Vec<std::ffi::OsString>) -> PathBuf {
    while let Some(seg) = tail.pop() {
        let seg_path = Path::new(&seg);
        for comp in seg_path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    base.pop();
                }
                Component::Normal(n) => base.push(n),
                Component::RootDir => base = PathBuf::from("/"),
                Component::Prefix(p) => base.push(p.as_os_str()),
            }
        }
    }
    let mut normalized = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(n) => normalized.push(n),
            Component::RootDir => normalized.push("/"),
            Component::Prefix(p) => normalized.push(p.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        normalized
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
        assert!(p.check_write_redir_resolved("/tmp", "out").is_none());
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
        assert_eq!(
            deny.check_external(b"/bin/rm").unwrap_err(),
            "command denied: /bin/rm"
        );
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
        assert_eq!(
            allow
                .check_external_resolved(b"/bin/cat", b"echo")
                .unwrap_err(),
            "command not allowed: /bin/cat"
        );
        assert!(allow.check_external_resolved(b"/bin/cat", b"cat").is_err());

        let no_ext = ExecPolicy {
            no_external: true,
            ..ExecPolicy::default()
        };
        assert_eq!(
            no_ext.check_external(b"/bin/true").unwrap_err(),
            "external commands disabled: /bin/true"
        );
    }

    #[test]
    fn write_redir_and_network_checks() {
        let p = ExecPolicy {
            no_write_redir: true,
            no_network: true,
            ..ExecPolicy::default()
        };
        assert_eq!(
            p.check_write_redir(b"out.txt").unwrap_err(),
            "write redirection denied: out.txt"
        );
        assert_eq!(
            p.check_write_redir_resolved("/tmp", "out.txt"),
            Some("write redirection denied: out.txt".to_owned())
        );
        assert_eq!(
            p.check_network(b"/dev/tcp/example.com/80").unwrap_err(),
            "network access denied: /dev/tcp/example.com/80"
        );
        assert!(p.check_network(b"/dev/udp/example.com/53").is_err());
        assert!(p.check_network(b"/dev/null").is_ok());
        assert_eq!(
            p.check_network_module(b"zsh/net/tcp").unwrap_err(),
            "network module denied: zsh/net/tcp"
        );
        assert!(p.check_network_module(b"zsh/net/socket").is_err());
        assert!(p.check_network_module(b"zsh/zftp").is_err());
        assert!(p.check_network_module(b"zsh/stat").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn allow_write_dirs_blocks_prefix_dotdot_and_symlink_escapes() {
        let root = std::env::temp_dir().join(format!("osh-pol-test-{}", std::process::id()));
        let ws = root.join("ws");
        let ws2 = root.join("ws2");
        let outside = root.join("outside");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&ws).expect("ws");
        std::fs::create_dir_all(&ws2).expect("ws2");
        std::fs::create_dir_all(&outside).expect("outside");
        let link = ws.join("escape");
        std::os::unix::fs::symlink(&outside, &link).expect("symlink");

        let p = ExecPolicy {
            allow_write_dirs: vec![SmallBytes::from(ws.to_string_lossy().as_ref())],
            ..ExecPolicy::default()
        };
        assert!(p.is_active());
        let ws_s = ws.to_string_lossy();
        let ws2_s = ws2.to_string_lossy();
        assert!(p.check_write_redir_resolved(&ws_s, "ok.txt").is_none());
        assert!(p.check_write_redir_resolved(&ws_s, "sub/new.txt").is_none());
        assert_eq!(
            p.check_write_redir_resolved(&ws_s, "../ws2/nope.txt"),
            Some("write outside allowed dirs: ../ws2/nope.txt".to_owned())
        );
        assert!(
            p.check_write_redir_resolved("/", &format!("{ws2_s}/x"))
                .is_some()
        );
        assert!(
            p.check_write_redir_resolved(&ws_s, "escape/newfile.txt")
                .is_some()
        );
        assert!(
            p.check_write_redir_resolved(&ws_s, "escape/missing/../file.txt")
                .is_some()
        );

        let dangling = ws.join("dangling");
        std::os::unix::fs::symlink(outside.join("target.txt"), &dangling).expect("dangling link");
        assert!(p.check_write_redir_resolved(&ws_s, "dangling").is_some());

        let _ = std::fs::remove_dir_all(&root);
    }
}
