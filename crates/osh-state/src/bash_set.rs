//! Options of Bash's `set -o`, backed directly by [`OptId`] bits in [`osh_core::ShellOptions`].

use osh_core::{OptId, SmallBytes};

use crate::shell_state::{CommandSource, ShellState};

struct SetOption {
    name: &'static str,
    letter: Option<u8>,
    opt: OptId,
    negated: bool,
}

const fn opt(name: &'static str, letter: Option<u8>, opt: OptId) -> SetOption {
    SetOption {
        name,
        letter,
        opt,
        negated: false,
    }
}

const fn inv(name: &'static str, letter: Option<u8>, opt: OptId) -> SetOption {
    SetOption {
        name,
        letter,
        opt,
        negated: true,
    }
}

/// In the order that `set -o` lists them.
const SET_OPTIONS: &[SetOption] = &[
    opt("allexport", Some(b'a'), OptId::AllExport),
    inv("braceexpand", Some(b'B'), OptId::IgnoreBraces),
    opt("emacs", None, OptId::Emacs),
    opt("errexit", Some(b'e'), OptId::ErrExit),
    opt("errtrace", Some(b'E'), OptId::BashErrTrace),
    opt("functrace", Some(b'T'), OptId::BashFuncTrace),
    opt("hashall", Some(b'h'), OptId::BashHashAll),
    opt("histexpand", Some(b'H'), OptId::BashHistExpand),
    opt("history", None, OptId::BashHistory),
    opt("ignoreeof", None, OptId::IgnoreEof),
    opt("interactive-comments", None, OptId::InteractiveComments),
    opt("keyword", Some(b'k'), OptId::BashKeyword),
    opt("monitor", Some(b'm'), OptId::Monitor),
    inv("noclobber", Some(b'C'), OptId::Clobber),
    inv("noexec", Some(b'n'), OptId::Exec),
    inv("noglob", Some(b'f'), OptId::Glob),
    opt("nolog", None, OptId::BashNoLog),
    opt("notify", Some(b'b'), OptId::Notify),
    inv("nounset", Some(b'u'), OptId::Unset),
    opt("onecmd", Some(b't'), OptId::BashOneCmd),
    opt("physical", Some(b'P'), OptId::ChaseLinks),
    opt("pipefail", None, OptId::PipeFail),
    opt("posix", None, OptId::BashPosix),
    opt("privileged", Some(b'p'), OptId::Privileged),
    opt("verbose", Some(b'v'), OptId::Verbose),
    opt("vi", None, OptId::Vi),
    opt("xtrace", Some(b'x'), OptId::Xtrace),
];

impl ShellState {
    /// Sets the `set -o` option `name`. Returns `false` if Bash has no such option.
    pub fn set_bash_option(&mut self, name: &str, on: bool) -> bool {
        let Some(option) = SET_OPTIONS.iter().find(|option| option.name == name) else {
            return false;
        };
        let eff = if option.negated { !on } else { on };
        // In Bash, `set -m` / `set -o monitor` updates `monitor` even without a terminal.
        self.core.options.set_explicit(option.opt, eff);
        if option.opt == OptId::BashPosix {
            self.core
                .options
                .set_explicit(OptId::Aliases, on || self.core.interactive);
            self.core.options.set_explicit(OptId::PosixAliases, on);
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
        if self.core.interactive {
            letters.push(b'i');
        }
        if self.core.options.get(OptId::Restricted) {
            letters.push(b'r');
        }
        letters.sort_unstable_by_key(|letter| (letter.is_ascii_uppercase(), *letter));
        match self.core.command_source {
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
        let raw = self.core.options.get(option.opt);
        Some(if option.negated { !raw } else { raw })
    }

    /// Every `set -o` option with its value.
    pub fn list_bash_options(&self) -> impl Iterator<Item = (&'static str, bool)> + '_ {
        SET_OPTIONS.iter().map(|option| {
            let raw = self.core.options.get(option.opt);
            (option.name, if option.negated { !raw } else { raw })
        })
    }

    /// Every `set -o` option name in Bash's canonical order.
    pub fn list_bash_option_names() -> impl Iterator<Item = &'static str> {
        SET_OPTIONS.iter().map(|option| option.name)
    }

    /// Reads the Bash history-file sync cursor stored across `history -a/-n/-r/-w`.
    #[inline]
    #[must_use]
    pub const fn bash_hist_cursor(&self) -> usize {
        self.session.history.bash_hist_cursor()
    }

    /// Updates the Bash history-file sync cursor stored across `history -a/-n/-r/-w`.
    #[inline]
    pub fn set_bash_hist_cursor(&mut self, val: usize) {
        self.session.history.set_bash_hist_cursor(val);
    }

    /// Enables Bash restricted mode (`-r`, `--restricted`, `rbash`).
    pub fn set_bash_restricted(&mut self, on: bool) {
        let _ = self.set_zsh_option("restricted", on);
        let _ = self.set_bash_shopt("restricted_shell", on);
        if on {
            for name in [b"PATH".as_slice(), b"SHELL", b"ENV", b"BASH_ENV"] {
                let sym = self.intern(name);
                let mut found = false;
                for frame in self.core.scopes.frames.iter_mut().rev() {
                    if let Some(idx) = frame.find_slot(sym)
                        && let crate::ScopeCell::Slot(ref mut slot) = frame.slots[idx]
                    {
                        slot.flags |= crate::VarFlags::READONLY;
                        found = true;
                        break;
                    }
                }
                if !found {
                    self.core.scopes.frames[0].put_slot(crate::VarSlot::new(
                        sym,
                        None,
                        crate::VarFlags::READONLY,
                    ));
                }
            }
            self.core.scopes.bump_epoch_pub();
        }
    }

    /// Marks the session as a Bash login shell (`--login`, `-l`, `-bash`).
    pub fn set_bash_login(&mut self, on: bool) {
        self.core.options.set_explicit(OptId::Login, on);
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
