//! Signal numbers and names of the platform.

use crate::ids::Signal;

/// Names by signal number, starting from 1.
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const NAMES: [&str; 31] = [
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
    "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
    "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];
#[cfg(any(target_os = "macos", target_os = "ios"))]
const NAMES: [&str; 31] = [
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "EMT", "FPE", "KILL", "BUS", "SEGV", "SYS",
    "PIPE", "ALRM", "TERM", "URG", "STOP", "TSTP", "CONT", "CHLD", "TTIN", "TTOU", "IO", "XCPU",
    "XFSZ", "VTALRM", "PROF", "WINCH", "INFO", "USR1", "USR2",
];

/// Second names that some signals have, with their first names.
const ALIASES: [(&str, &str); 3] = [("IOT", "ABRT"), ("CLD", "CHLD"), ("POLL", "IO")];

const fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Looks `name` up at compile time, so a constant cannot name a signal the platform lacks.
const fn known(name: &str) -> Signal {
    match Signal::from_name(name.as_bytes()) {
        Some(signal) => signal,
        None => panic!("no such signal"),
    }
}

impl Signal {
    pub const HUP: Self = known("HUP");
    pub const INT: Self = known("INT");
    pub const QUIT: Self = known("QUIT");
    pub const KILL: Self = known("KILL");
    pub const USR1: Self = known("USR1");
    pub const USR2: Self = known("USR2");
    pub const PIPE: Self = known("PIPE");
    pub const TERM: Self = known("TERM");
    pub const CHLD: Self = known("CHLD");
    pub const CONT: Self = known("CONT");
    pub const STOP: Self = known("STOP");
    pub const TSTP: Self = known("TSTP");
    pub const TTIN: Self = known("TTIN");
    pub const TTOU: Self = known("TTOU");
    pub const WINCH: Self = known("WINCH");
    pub const IO: Self = known("IO");

    /// Finds a signal by its name in upper case, without `SIG`. Real-time signals have no name here.
    #[must_use]
    pub const fn from_name(name: &[u8]) -> Option<Self> {
        let mut i = 0;
        while i < ALIASES.len() {
            let (alias, first) = ALIASES[i];
            if same(alias.as_bytes(), name) {
                return Self::from_name(first.as_bytes());
            }
            i += 1;
        }
        i = 0;
        while i < NAMES.len() {
            if same(NAMES[i].as_bytes(), name) {
                return Some(Self(i as i32 + 1));
            }
            i += 1;
        }
        None
    }

    /// The name of the signal without `SIG`, unless it is a real-time signal.
    #[must_use]
    pub const fn name(self) -> Option<&'static str> {
        if self.0 < 1 || self.0 as usize > NAMES.len() {
            return None;
        }
        Some(NAMES[self.0 as usize - 1])
    }

    /// Every name of the signal without `SIG`.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        let first = self.name();
        let aliases = ALIASES
            .into_iter()
            .filter(move |(_, name)| Some(*name) == first)
            .map(|(alias, _)| alias);
        first.into_iter().chain(aliases)
    }
}
