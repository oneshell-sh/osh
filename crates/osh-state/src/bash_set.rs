//! Options of Bash's `set -o`.

use osh_core::SmallBytes;

use crate::shell_state::{CommandSource, ShellState};

/// Where the value of an option is kept.
enum Backing {
    /// The Zsh option with the same meaning.
    Zsh(&'static str),
    /// A flag of its own, with its default.
    Flag(bool),
}

struct SetOption {
    name: &'static str,
    letter: Option<u8>,
    backing: Backing,
}

const fn zsh(name: &'static str, letter: Option<u8>, option: &'static str) -> SetOption {
    SetOption {
        name,
        letter,
        backing: Backing::Zsh(option),
    }
}

const fn flag(name: &'static str, letter: Option<u8>, default: bool) -> SetOption {
    SetOption {
        name,
        letter,
        backing: Backing::Flag(default),
    }
}

/// In the order that `set -o` lists them.
const SET_OPTIONS: &[SetOption] = &[
    zsh("allexport", Some(b'a'), "allexport"),
    zsh("braceexpand", Some(b'B'), "noignorebraces"),
    flag("emacs", None, false),
    zsh("errexit", Some(b'e'), "errexit"),
    flag("errtrace", Some(b'E'), false),
    flag("functrace", Some(b'T'), false),
    flag("hashall", Some(b'h'), true),
    flag("histexpand", Some(b'H'), false),
    flag("history", None, false),
    flag("ignoreeof", None, false),
    zsh("interactive-comments", None, "interactivecomments"),
    flag("keyword", Some(b'k'), false),
    zsh("monitor", Some(b'm'), "monitor"),
    zsh("noclobber", Some(b'C'), "noclobber"),
    zsh("noexec", Some(b'n'), "noexec"),
    zsh("noglob", Some(b'f'), "noglob"),
    flag("nolog", None, false),
    flag("notify", Some(b'b'), false),
    zsh("nounset", Some(b'u'), "nounset"),
    flag("onecmd", Some(b't'), false),
    zsh("physical", Some(b'P'), "chaselinks"),
    zsh("pipefail", None, "pipefail"),
    flag("posix", None, false),
    zsh("privileged", Some(b'p'), "privileged"),
    zsh("verbose", Some(b'v'), "verbose"),
    flag("vi", None, false),
    zsh("xtrace", Some(b'x'), "xtrace"),
];

impl ShellState {
    /// Sets the `set -o` option `name`. Returns `false` if Bash has no such option.
    pub fn set_bash_option(&mut self, name: &str, on: bool) -> bool {
        let Some(option) = SET_OPTIONS.iter().find(|option| option.name == name) else {
            return false;
        };
        match option.backing {
            // In Bash, `set -m` / `set -o monitor` updates `monitor` even without a terminal.
            Backing::Zsh("monitor") => self.set_extra_option("monitor", on),
            Backing::Zsh(zsh) => drop(self.set_zsh_option(zsh, on)),
            Backing::Flag(_) => {
                self.set_extra_option(name, on);
                if name == "posix" {
                    let _ = self.set_bash_shopt("expand_aliases", on || self.interactive);
                    self.syntax.posix_aliases = on;
                }
            }
        }
        true
    }

    /// The name of the option that `set -letter` sets.
    #[must_use]
    pub fn bash_option_for_letter(letter: u8) -> Option<&'static str> {
        SET_OPTIONS
            .iter()
            .find(|option| option.letter == Some(letter))
            .map(|option| option.name)
    }

    /// The value of `$-` in Bash.
    #[must_use]
    pub fn bash_flag_letters(&self) -> SmallBytes {
        let mut letters: Vec<u8> = SET_OPTIONS
            .iter()
            .zip(self.list_bash_options())
            .filter(|(_, (_, on))| *on)
            .filter_map(|(option, _)| option.letter)
            .collect();
        if self.interactive {
            letters.push(b'i');
        }
        letters.sort_unstable_by_key(|letter| (letter.is_ascii_uppercase(), *letter));
        match self.command_source {
            CommandSource::File => {}
            CommandSource::Argument => letters.push(b'c'),
            CommandSource::Stdin => letters.push(b's'),
        }
        SmallBytes::from(letters)
    }

    /// The value of the `set -o` option `name`, if Bash has it.
    #[must_use]
    pub fn get_bash_option(&self, name: &str) -> Option<bool> {
        let option = SET_OPTIONS.iter().find(|option| option.name == name)?;
        Some(match option.backing {
            Backing::Zsh("monitor") => self.extra_option("monitor", false),
            Backing::Zsh(zsh) => self.get_zsh_option(zsh).unwrap_or(false),
            Backing::Flag(default) => self.extra_option(option.name, default),
        })
    }

    /// Every `set -o` option with its value.
    pub fn list_bash_options(&self) -> impl Iterator<Item = (&'static str, bool)> + '_ {
        SET_OPTIONS.iter().map(|option| {
            let on = match option.backing {
                Backing::Zsh("monitor") => self.extra_option("monitor", false),
                Backing::Zsh(zsh) => self.get_zsh_option(zsh).unwrap_or(false),
                Backing::Flag(default) => self.extra_option(option.name, default),
            };
            (option.name, on)
        })
    }

    /// Every `set -o` option name in Bash's canonical order.
    pub fn list_bash_option_names() -> impl Iterator<Item = &'static str> {
        SET_OPTIONS.iter().map(|option| option.name)
    }

    /// Reads the Bash history-file sync cursor stored across `history -a/-n/-r/-w`.
    #[must_use]
    pub fn bash_hist_cursor(&self) -> usize {
        let mut val = 0usize;
        for bit in 0..16 {
            let key = format!("__bh_cur_{bit}");
            if self.extra_option(&key, false) {
                val |= 1 << bit;
            }
        }
        val
    }

    /// Updates the Bash history-file sync cursor stored across `history -a/-n/-r/-w`.
    pub fn set_bash_hist_cursor(&mut self, val: usize) {
        for bit in 0..16 {
            let key = format!("__bh_cur_{bit}");
            self.set_extra_option(&key, ((val >> bit) & 1) != 0);
        }
    }

    /// Enables Bash restricted mode (`-r`, `--restricted`, `rbash`).
    pub fn set_bash_restricted(&mut self, on: bool) {
        let _ = self.set_zsh_option("restricted", on);
        let _ = self.set_bash_shopt("restricted_shell", on);
        if on {
            for name in [b"PATH".as_slice(), b"SHELL", b"ENV", b"BASH_ENV"] {
                let sym = self.intern(name);
                let mut found = false;
                for frame in self.scopes.frames.iter_mut().rev() {
                    if let Some(idx) = frame.find_slot(sym)
                        && let crate::ScopeCell::Slot(ref mut slot) = frame.slots[idx]
                    {
                        slot.flags |= crate::VarFlags::READONLY;
                        found = true;
                        break;
                    }
                }
                if !found {
                    self.scopes.frames[0].put_slot(crate::VarSlot::new(
                        sym,
                        None,
                        crate::VarFlags::READONLY,
                    ));
                }
            }
            self.scopes.bump_epoch_pub();
        }
    }

    /// Marks the session as a Bash login shell (`--login`, `-l`, `-bash`).
    pub fn set_bash_login(&mut self, on: bool) {
        self.set_extra_option("login", on);
        let _ = self.set_bash_shopt("login_shell", on);
    }
}

#[cfg(test)]
mod tests {
    use osh_core::DialectId;

    use super::*;

    #[test]
    fn every_option_can_be_set_and_read_back() {
        let mut state = ShellState::new(DialectId::Bash, false);
        for option in SET_OPTIONS {
            // `noexec` and `monitor` depend on the session.
            if matches!(option.name, "monitor" | "noexec") {
                continue;
            }
            for on in [true, false] {
                assert!(state.set_bash_option(option.name, on), "{}", option.name);
                let listed = state
                    .list_bash_options()
                    .find(|(name, _)| *name == option.name);
                assert_eq!(listed, Some((option.name, on)));
            }
        }
        assert!(!state.set_bash_option("nosuch", true));
        assert_eq!(ShellState::bash_option_for_letter(b'C'), Some("noclobber"));
    }
}
