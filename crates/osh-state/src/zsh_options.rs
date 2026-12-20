use osh_core::{OptId, SmallBytes};

use crate::option_table::{OPTION_SPECS, find_spec};
use crate::scope::StateError;
use crate::shell_state::ShellState;

/// Result of normalizing a Zsh option name with case- and underscore-insensitivity plus
/// optional single `no` prefix negation.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ResolvedOption {
    pub option: OptId,
    pub negated: bool,
}

/// Resolves a Zsh option name using Zsh's normalization rules: ASCII case-insensitive,
/// underscores ignored, and a single optional leading `no` prefix flips polarity.
#[must_use]
pub fn resolve_option(name: &str) -> Option<ResolvedOption> {
    const MAX_OPTION_NAME: usize = 48;
    let mut buf = [0u8; MAX_OPTION_NAME];
    let mut len = 0usize;
    for b in name.bytes().filter(|&b| b != b'_') {
        if len == MAX_OPTION_NAME {
            return None;
        }
        buf[len] = b.to_ascii_lowercase();
        len += 1;
    }
    let normalized = std::str::from_utf8(&buf[..len]).ok()?;
    if let Some((option, negated)) = lookup_canonical_option(normalized) {
        return Some(ResolvedOption { option, negated });
    }
    let stripped = normalized.strip_prefix("no")?;
    let (option, base_negated) = lookup_canonical_option(stripped)?;
    Some(ResolvedOption {
        option,
        negated: !base_negated,
    })
}

/// Maps a Zsh (or `SH_OPTION_LETTERS`) single-letter shell option flag (`-X`/`+X` on CLI or `set`)
/// to its canonical option name (with leading `no` prefix when `-X` disables the base option).
#[must_use]
pub const fn resolve_short_option(letter: u8, sh_option_letters: bool) -> Option<&'static str> {
    if sh_option_letters {
        return match letter {
            b'a' => Some("allexport"),
            b'b' => Some("notify"),
            b'C' => Some("noclobber"),
            b'e' => Some("errexit"),
            b'f' => Some("noglob"),
            b'h' => Some("hashcmds"),
            b'i' => Some("interactive"),
            b'l' => Some("login"),
            b'm' => Some("monitor"),
            b'n' => Some("noexec"),
            b'p' => Some("privileged"),
            b'r' => Some("restricted"),
            b's' => Some("shinstdin"),
            b't' => Some("singlecommand"),
            b'u' => Some("nounset"),
            b'v' => Some("verbose"),
            b'x' => Some("xtrace"),
            b'X' => Some("markdirs"),
            b'V' => Some("vi"),
            b'E' => Some("emacs"),
            _ => None,
        };
    }
    match letter {
        b'0' => Some("correct"),
        b'1' => Some("printexitvalue"),
        b'2' => Some("nobadpattern"),
        b'3' => Some("nonomatch"),
        b'4' => Some("globdots"),
        b'5' => Some("notify"),
        b'6' => Some("bgnice"),
        b'7' => Some("ignoreeof"),
        b'8' => Some("markdirs"),
        b'9' => Some("autolist"),
        b'B' => Some("nobeep"),
        b'C' => Some("noclobber"),
        b'D' => Some("pushdtohome"),
        b'E' => Some("pushdsilent"),
        b'F' => Some("noglob"),
        b'G' => Some("nullglob"),
        b'H' => Some("rmstarsilent"),
        b'I' => Some("ignorebraces"),
        b'J' => Some("autocd"),
        b'K' => Some("nobanghist"),
        b'L' => Some("sunkeyboardhack"),
        b'M' => Some("singlelinezle"),
        b'N' => Some("autopushd"),
        b'O' => Some("correctall"),
        b'P' => Some("rcexpandparam"),
        b'Q' => Some("pathdirs"),
        b'R' => Some("longlistjobs"),
        b'S' => Some("recexact"),
        b'T' => Some("cdablevars"),
        b'U' => Some("mailwarning"),
        b'V' => Some("nopromptcr"),
        b'W' => Some("autoresume"),
        b'X' => Some("listtypes"),
        b'Y' => Some("menucomplete"),
        b'Z' => Some("zle"),
        b'a' => Some("allexport"),
        b'd' => Some("noglobalrcs"),
        b'e' => Some("errexit"),
        b'f' => Some("norcs"),
        b'g' => Some("histignorespace"),
        b'h' => Some("histignoredups"),
        b'i' => Some("interactive"),
        b'k' => Some("interactivecomments"),
        b'l' => Some("login"),
        b'm' => Some("monitor"),
        b'n' => Some("noexec"),
        b'p' => Some("privileged"),
        b'r' => Some("restricted"),
        b's' => Some("shinstdin"),
        b't' => Some("singlecommand"),
        b'u' => Some("nounset"),
        b'v' => Some("verbose"),
        b'w' => Some("chaselinks"),
        b'x' => Some("xtrace"),
        b'y' => Some("shwordsplit"),
        _ => None,
    }
}

fn lookup_canonical_option(normalized: &str) -> Option<(OptId, bool)> {
    if normalized == "globstar" {
        return Some((OptId::GlobStar, false));
    }
    find_spec(normalized).map(|spec| (spec.option, spec.negated))
}

impl ShellState {
    /// Resolves a Zsh option name via [`resolve_option`].
    #[inline]
    #[must_use]
    pub fn resolve_option(name: &str) -> Option<ResolvedOption> {
        resolve_option(name)
    }

    /// Reads the current boolean state of a Zsh option by name (respecting `no` prefixes).
    #[must_use]
    pub fn get_zsh_option(&self, name: &str) -> Option<bool> {
        let resolved = resolve_option(name)?;
        let base = self.read_option(resolved.option);
        Some(if resolved.negated { !base } else { base })
    }

    /// Returns all canonical Zsh 5.9.2 options and their current boolean states in sorted order.
    #[must_use]
    pub fn list_zsh_options(&self) -> Vec<(SmallBytes, bool)> {
        OPTION_SPECS
            .iter()
            .map(|spec| {
                let base = self.read_option(spec.option);
                (
                    SmallBytes::from(spec.name),
                    if spec.negated { !base } else { base },
                )
            })
            .collect()
    }

    /// Enables or disables a Zsh option by name (case- and underscore-insensitive, honoring
    /// optional leading `no` negation).
    ///
    /// # Errors
    ///
    /// Returns [`StateError::UnknownOption`] if `name` does not match a known Zsh option, and
    /// [`StateError::FixedOption`] if the option cannot take this value now.
    pub fn set_zsh_option(&mut self, name: &str, on: bool) -> Result<(), StateError> {
        let Some(resolved) = resolve_option(name) else {
            return Err(StateError::UnknownOption {
                name: name.to_owned(),
            });
        };
        self.set_option(resolved.option, on != resolved.negated)
    }

    /// Enables or disables `option` directly on [`crate::CoreState::options`].
    ///
    /// # Errors
    ///
    /// Returns [`StateError::FixedOption`] if `option` cannot take this value now.
    pub fn set_option(&mut self, option: OptId, eff: bool) -> Result<(), StateError> {
        match option {
            OptId::Interactive => {
                self.core.interactive = eff;
                self.core.options.set_explicit(OptId::Interactive, eff);
            }
            OptId::Restricted => {
                if !eff && self.core.options.get(OptId::Restricted) {
                    return Err(StateError::FixedOption { name: "restricted" });
                }
                self.core.options.set_explicit(OptId::Restricted, eff);
            }
            OptId::Monitor => {
                if eff && !self.core.interactive && !self.core.has_tty.unwrap_or(false) {
                    return Err(StateError::FixedOption { name: "monitor" });
                }
                self.core.options.set_explicit(OptId::Monitor, eff);
            }
            _ => self.core.options.set_explicit(option, eff),
        }
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn read_option(&self, option: OptId) -> bool {
        match option {
            OptId::Interactive => self.core.interactive,
            _ => self.core.options.get(option),
        }
    }
}

pub(crate) fn discover_system_fpath_dirs() -> Vec<SmallBytes> {
    let mut dirs = vec![
        SmallBytes::from("/usr/local/share/zsh/site-functions"),
        SmallBytes::from("/usr/share/zsh/site-functions"),
    ];
    if std::path::Path::new("/usr/share/zsh/vendor-functions").is_dir() {
        dirs.push(SmallBytes::from("/usr/share/zsh/vendor-functions"));
        if std::path::Path::new("/usr/share/zsh/vendor-completions").is_dir() {
            dirs.push(SmallBytes::from("/usr/share/zsh/vendor-completions"));
        }
    }
    if let Some(func_root) = system_function_root(std::path::Path::new("/usr/share/zsh")) {
        let subdirs = sorted_child_dirs(&func_root);
        if subdirs.is_empty() {
            dirs.push(SmallBytes::from(func_root.to_string_lossy().as_ref()));
        } else {
            for sub in subdirs {
                dirs.push(SmallBytes::from(sub.to_string_lossy().as_ref()));
                if sub
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| matches!(n, "Completion" | "VCS_Info"))
                {
                    for nested in sorted_child_dirs(&sub) {
                        dirs.push(SmallBytes::from(nested.to_string_lossy().as_ref()));
                    }
                }
            }
        }
    }
    dirs
}

/// Distributions install the functions in `functions`. Zsh itself, and macOS, use
/// `<version>/functions`.
fn system_function_root(share: &std::path::Path) -> Option<std::path::PathBuf> {
    let unversioned = share.join("functions");
    if unversioned.is_dir() {
        return Some(unversioned);
    }
    sorted_child_dirs(share)
        .into_iter()
        .rev()
        .map(|version| version.join("functions"))
        .find(|dir| dir.is_dir())
}

fn sorted_child_dirs(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort_unstable();
    dirs
}

#[cfg(test)]
mod tests {
    use super::system_function_root;

    #[test]
    fn functions_are_found_with_and_without_a_version_directory() {
        let share = std::env::temp_dir().join(format!("osh-fpath-{}", std::process::id()));
        let versioned = share.join("5.9/functions");
        std::fs::create_dir_all(share.join("site-functions")).expect("create site-functions");
        assert_eq!(system_function_root(&share), None);
        std::fs::create_dir_all(&versioned).expect("create versioned functions");
        assert_eq!(system_function_root(&share), Some(versioned));
        let unversioned = share.join("functions");
        std::fs::create_dir_all(&unversioned).expect("create functions");
        assert_eq!(system_function_root(&share), Some(unversioned));
        std::fs::remove_dir_all(&share).expect("remove temp dir");
    }
}
