//! Sticky emulation and precomputed bitset profiles for `emulate`.

use std::sync::OnceLock;

use osh_core::{EmulationMode, OptId, OptionBits};

use crate::option_table::OPTION_SPECS;
use crate::shell_state::ShellState;

/// The emulation that `emulate MODE -c` gives to the functions defined in it.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct StickyEmulation {
    mode: EmulationMode,
    reset_all: bool,
    /// The options given on the command line, sorted, each at most once.
    options: Vec<(OptId, bool)>,
}

impl StickyEmulation {
    /// The last of several values for the same option counts.
    #[must_use]
    pub fn new(mode: EmulationMode, reset_all: bool, options: &[(OptId, bool)]) -> Self {
        let mut last: Vec<(OptId, bool)> = Vec::with_capacity(options.len());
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

/// Precomputed bitset mask for one `(EmulationMode, reset_all)` pair.
struct Profile {
    reset_mask: OptionBits,
    on_bits: OptionBits,
}

impl Profile {
    fn new(mode: EmulationMode, reset_all: bool) -> Self {
        let mut reset_mask = OptionBits::empty();
        let mut on_bits = OptionBits::empty();
        for spec in OPTION_SPECS {
            if spec.alias || !spec.is_reset(reset_all) {
                continue;
            }
            reset_mask.insert(spec.option);
            if spec.on.contains(mode) {
                on_bits.insert(spec.option);
            }
        }
        Self {
            reset_mask,
            on_bits,
        }
    }

    fn get(mode: EmulationMode, reset_all: bool) -> &'static Self {
        static PROFILES: [[OnceLock<Profile>; 2]; 4] =
            [const { [const { OnceLock::new() }; 2] }; 4];
        PROFILES[mode as usize][usize::from(reset_all)].get_or_init(|| Self::new(mode, reset_all))
    }
}

impl ShellState {
    /// Acts like the shell `mode`. Gives the options that make up the emulation their defaults in
    /// it, or every option that does not describe the session if `reset_all`.
    pub fn emulate(&mut self, mode: EmulationMode, reset_all: bool) {
        let profile = Profile::get(mode, reset_all);
        self.core.options.emulation = mode;
        self.core.options.bits = self
            .core
            .options
            .bits
            .difference(profile.reset_mask)
            .union(profile.on_bits);
        self.core.options.explicit = self.core.options.explicit.union(profile.reset_mask);
        self.core
            .options
            .bits
            .set(OptId::LastPipe, mode != EmulationMode::Sh);
        self.core.disabled_patterns.clear();
    }

    /// Takes on the emulation of a function that `emulate MODE -c` defined.
    pub fn enter_sticky_emulation(&mut self, sticky: &StickyEmulation) {
        self.emulate(sticky.mode, sticky.reset_all);
        for &(option, on) in &sticky.options {
            let _ = self.set_option(option, on);
        }
    }

    /// Every option under its main name, with its value and its default in the current emulation.
    pub fn options_and_defaults(&self) -> impl Iterator<Item = (&'static str, bool, bool)> + '_ {
        OPTION_SPECS.iter().filter(|spec| !spec.alias).map(|spec| {
            let on = self.read_option(spec.option);
            (spec.name, on, spec.on.contains(self.core.options.emulation))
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
