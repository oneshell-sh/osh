//! Programmable completion specification tables for the Bash dialect (`complete`/`compopt`).

use std::collections::{BTreeMap, BTreeSet};

use osh_core::SmallBytes;

/// Valid Bash `complete -o` / `compopt -o` option names in sorted order.
pub const BASH_COMPOPT_NAMES: &[&str] = &[
    "bashdefault",
    "default",
    "dirnames",
    "filenames",
    "noquote",
    "nosort",
    "nospace",
    "plusdirs",
];

/// Returns `true` if `name` is a recognized Bash completion option.
#[must_use]
pub fn is_valid_compopt(name: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(name) else {
        return false;
    };
    BASH_COMPOPT_NAMES.binary_search(&s).is_ok()
}

/// Stored Bash programmable completion specification for a command or `-D`/`-E`/`-I` slot.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BashCompletionSpec {
    pub options: BTreeSet<SmallBytes>,
    pub flags: BTreeSet<u8>,
    pub actions: Vec<SmallBytes>,
    pub globpat: Option<SmallBytes>,
    pub wordlist: Option<SmallBytes>,
    pub function: Option<SmallBytes>,
    pub command: Option<SmallBytes>,
    pub filterpat: Option<SmallBytes>,
    pub prefix: Option<SmallBytes>,
    pub suffix: Option<SmallBytes>,
}

/// Per-shell table of Bash `complete` specifications.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BashCompletions {
    pub commands: BTreeMap<SmallBytes, BashCompletionSpec>,
    pub insert_order: BTreeMap<SmallBytes, u64>,
    pub next_seq: u64,
    pub default_spec: Option<BashCompletionSpec>,
    pub empty_spec: Option<BashCompletionSpec>,
    pub initial_spec: Option<BashCompletionSpec>,
    /// Active completion option set while executing a `-F` handler (for bare `compopt`).
    pub active_compopt: Option<BTreeSet<SmallBytes>>,
}

impl BashCompletions {
    /// Inserts or updates a command specification, preserving initial hash-bucket insertion rank.
    pub fn insert(&mut self, name: SmallBytes, spec: BashCompletionSpec) {
        if !self.insert_order.contains_key(&name) {
            self.next_seq = self.next_seq.saturating_add(1);
            self.insert_order.insert(name.clone(), self.next_seq);
        }
        self.commands.insert(name, spec);
    }

    /// Returns the specification slot for a command name, if present.
    #[must_use]
    pub fn get(&self, name: &[u8]) -> Option<&BashCompletionSpec> {
        self.commands.get(name)
    }

    /// Returns a mutable reference to the specification slot for a command name, if present.
    pub fn get_mut(&mut self, name: &[u8]) -> Option<&mut BashCompletionSpec> {
        self.commands.get_mut(name)
    }

    /// Removes the specification for `name`, returning `true` if it existed.
    pub fn remove(&mut self, name: &[u8]) -> bool {
        self.insert_order.remove(name);
        self.commands.remove(name).is_some()
    }
}
