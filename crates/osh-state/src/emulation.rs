//! The shell that Zsh emulates, and the options that go with it.

use std::sync::{Arc, OnceLock};

use osh_core::{DialectId, SmallBytes};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::hot_options::HotOptions;
use crate::option_table::OPTION_SPECS;
use crate::shell_state::ShellState;
use crate::zsh_options::{ZshOption, unset_option_value};

/// The shell that `emulate` makes Zsh act like.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum EmulationMode {
    Zsh,
    Sh,
    Ksh,
    Csh,
}

impl EmulationMode {
    /// The mode for the shell called `name`, which Zsh tells from the first letter, or from the
    /// second one if the first is the `r` of a restricted shell.
    #[must_use]
    pub fn from_shell_name(name: &[u8]) -> Self {
        match name.strip_prefix(b"r").unwrap_or(name).first() {
            Some(b'c') => Self::Csh,
            Some(b'k') => Self::Ksh,
            Some(b's' | b'b') => Self::Sh,
            _ => Self::Zsh,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Zsh => "zsh",
            Self::Sh => "sh",
            Self::Ksh => "ksh",
            Self::Csh => "csh",
        }
    }

    /// The mode that a shell for `dialect` starts in.
    #[must_use]
    pub const fn for_dialect(dialect: DialectId) -> Self {
        match dialect {
            DialectId::Posix => Self::Sh,
            DialectId::Zsh | DialectId::Bash | DialectId::Fish => Self::Zsh,
        }
    }
}

/// The emulation that `emulate MODE -c` gives to the functions defined in it.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct StickyEmulation {
    mode: EmulationMode,
    reset_all: bool,
    /// The options given on the command line, sorted, each at most once.
    options: Vec<(ZshOption, bool)>,
}

impl StickyEmulation {
    /// The last of several values for the same option counts.
    #[must_use]
    pub fn new(mode: EmulationMode, reset_all: bool, options: &[(ZshOption, bool)]) -> Self {
        let mut last: Vec<(ZshOption, bool)> = Vec::with_capacity(options.len());
        for &(option, on) in options {
            match last.iter_mut().find(|(seen, _)| *seen == option) {
                Some(slot) => slot.1 = on,
                None => last.push((option, on)),
            }
        }
        last.sort_unstable();
        Self {
            mode,
            reset_all,
            options: last,
        }
    }
}

/// What one form of `emulate` does to the options, grouped by where they are stored.
struct Profile {
    hot_reset: HotOptions,
    hot_on: HotOptions,
    typed: Vec<(ZshOption, bool)>,
    /// The options that [`ShellState::extra_options`] holds.
    extra_reset: FxHashSet<&'static str>,
    /// Those of `extra_reset` whose value differs from that of an option nothing has set.
    extra: Arc<FxHashMap<SmallBytes, bool>>,
}

impl Profile {
    fn new(mode: EmulationMode, reset_all: bool) -> Self {
        let mut hot_reset = HotOptions::empty();
        let mut hot_on = HotOptions::empty();
        let mut typed = Vec::new();
        let mut extra_reset = FxHashSet::default();
        let mut extra = FxHashMap::default();
        for spec in OPTION_SPECS {
            if spec.alias || !spec.is_reset(reset_all) {
                continue;
            }
            let on = spec.on.contains(mode);
            let ZshOption::Extended(name) = spec.option else {
                typed.push((spec.option, on));
                continue;
            };
            if let Some(bit) = HotOptions::from_canonical(name) {
                hot_reset.insert(bit);
                hot_on.set(bit, on);
                continue;
            }
            extra_reset.insert(name);
            if on != unset_option_value(name, false) {
                extra.insert(SmallBytes::from(name), on);
            }
        }
        Self {
            hot_reset,
            hot_on,
            typed,
            extra_reset,
            extra: Arc::new(extra),
        }
    }

    fn get(mode: EmulationMode, reset_all: bool) -> &'static Self {
        static PROFILES: [[OnceLock<Profile>; 2]; 4] =
            [const { [const { OnceLock::new() }; 2] }; 4];
        PROFILES[mode as usize][usize::from(reset_all)].get_or_init(|| Self::new(mode, reset_all))
    }

    fn resets_extra(&self, name: &SmallBytes) -> bool {
        std::str::from_utf8(name.as_bytes()).is_ok_and(|name| self.extra_reset.contains(name))
    }
}

impl ShellState {
    /// Acts like the shell `mode`. Gives the options that make up the emulation their defaults in
    /// it, or every option that does not describe the session if `reset_all`.
    pub fn emulate(&mut self, mode: EmulationMode, reset_all: bool) {
        let profile = Profile::get(mode, reset_all);
        self.emulation = mode;
        self.hot_opts = (self.hot_opts - profile.hot_reset) | profile.hot_on;
        self.explicit_hot_opts |= profile.hot_reset;
        self.scopes.allexport = self.hot_opt(HotOptions::ALL_EXPORT);
        for &(option, on) in &profile.typed {
            // Only options that describe the session can refuse a value.
            let _ = self.set_option(option, on);
        }
        self.policy_mut().lastpipe = mode != EmulationMode::Sh;
        self.reset_extra_options(profile);
        self.disabled_patterns.clear();
    }

    fn reset_extra_options(&mut self, profile: &Profile) {
        if self.extra_options.keys().all(|k| profile.resets_extra(k)) {
            self.extra_options = Arc::clone(&profile.extra);
            return;
        }
        let mut options = FxHashMap::clone(&profile.extra);
        for (name, &on) in self.extra_options.iter() {
            if !profile.resets_extra(name) {
                options.insert(name.clone(), on);
            }
        }
        self.extra_options = Arc::new(options);
    }

    /// Takes on the emulation of a function that `emulate MODE -c` defined.
    pub fn enter_sticky_emulation(&mut self, sticky: &StickyEmulation) {
        self.emulate(sticky.mode, sticky.reset_all);
        for &(option, on) in &sticky.options {
            // `emulate` already reported the options that cannot change.
            let _ = self.set_option(option, on);
        }
    }

    /// Every option under its main name, with its value and its default in the current emulation.
    pub fn options_and_defaults(&self) -> impl Iterator<Item = (&'static str, bool, bool)> + '_ {
        OPTION_SPECS.iter().filter(|spec| !spec.alias).map(|spec| {
            let on = self.read_option(spec.option);
            (spec.name, on, spec.on.contains(self.emulation))
        })
    }

    /// The options that `emulate`, or `emulate -R` if `reset_all`, sets, with their values.
    pub fn emulation_options(
        mode: EmulationMode,
        reset_all: bool,
    ) -> impl Iterator<Item = (&'static str, bool)> {
        OPTION_SPECS
            .iter()
            .filter(move |spec| !spec.alias && spec.is_reset(reset_all))
            .map(move |spec| (spec.name, spec.on.contains(mode)))
    }
}
