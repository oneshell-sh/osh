//! Versioned hash set and structural protector key for Tier-2 JIT entry guards.

use std::borrow::Borrow;
use std::collections::hash_set::Iter;
use std::hash::Hash;

use rustc_hash::FxHashSet;

/// A [`FxHashSet`] carrying a monotonic `epoch` bumped whenever membership changes.
#[derive(Clone, Debug)]
pub struct EpochSet<T> {
    inner: FxHashSet<T>,
    epoch: u64,
}

impl<T> Default for EpochSet<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Eq + Hash> PartialEq for EpochSet<T> {
    fn eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}

impl<T: Eq + Hash> Eq for EpochSet<T> {}

impl<T> EpochSet<T> {
    /// Creates an empty set at epoch `0`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: FxHashSet::default(),
            epoch: 0,
        }
    }

    /// Returns the monotonic mutation epoch.
    #[inline]
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Returns `true` if the set contains no elements.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Returns the number of elements in the set.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns an iterator over all elements.
    #[inline]
    pub fn iter(&self) -> Iter<'_, T> {
        self.inner.iter()
    }

    /// Returns `true` if the set contains a value equal to `value`.
    #[inline]
    #[must_use]
    pub fn contains<Q>(&self, value: &Q) -> bool
    where
        T: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        self.inner.contains(value)
    }

    /// Inserts `value`, bumping `epoch` only when membership changed.
    #[inline]
    pub fn insert(&mut self, value: T) -> bool
    where
        T: Eq + Hash,
    {
        let inserted = self.inner.insert(value);
        if inserted {
            self.bump();
        }
        inserted
    }

    /// Removes `value`, bumping `epoch` only when membership changed.
    #[inline]
    pub fn remove<Q>(&mut self, value: &Q) -> bool
    where
        T: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let removed = self.inner.remove(value);
        if removed {
            self.bump();
        }
        removed
    }

    /// Clears the set, bumping `epoch` only when it was non-empty.
    #[inline]
    pub fn clear(&mut self) {
        if !self.inner.is_empty() {
            self.inner.clear();
            self.bump();
        }
    }

    /// Replaces membership from `other`, bumping `epoch` only when contents differ.
    pub fn replace_from(&mut self, other: &FxHashSet<T>)
    where
        T: Clone + Eq + Hash,
    {
        if &self.inner != other {
            self.inner.clone_from(other);
            self.bump();
        }
    }

    /// Clones the underlying [`FxHashSet`] without the epoch counter.
    #[must_use]
    pub fn clone_inner(&self) -> FxHashSet<T>
    where
        T: Clone,
    {
        self.inner.clone()
    }

    #[inline]
    fn bump(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }
}

/// Compact structural protector key covering the shell state checked by Whole-Function JIT.
///
/// Any change to scopes, functions, traps, disabled builtins/patterns, hot options, or
/// native-relevant policy bits changes this key in O(1).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct JitProtectorKey {
    pub scope_epoch: u64,
    pub func_epoch: u64,
    pub trap_epoch: u64,
    pub disabled_builtins_epoch: u64,
    pub disabled_patterns_epoch: u64,
    pub hot_opts_bits: u64,
    pub policy_bits: u16,
}

pub(crate) fn compute_jit_protector_key(state: &crate::ShellState) -> JitProtectorKey {
    use osh_core::{ArrayBase, DialectId, NulPolicy, ScopeLookupMode};

    let p = &state.policy;
    let dialect = match p.dialect {
        DialectId::Zsh => 0u16,
        DialectId::Posix => 1,
        DialectId::Bash => 2,
        DialectId::Fish => 3,
    };
    let nul = match p.nul_in_scalar {
        NulPolicy::Allow => 0u16,
        NulPolicy::StripSilent => 1,
    };
    let policy_bits = dialect
        | (u16::from(p.array_base == ArrayBase::OneBased) << 2)
        | (u16::from(p.word_split_default) << 3)
        | (u16::from(p.glob_on_expansion) << 4)
        | (u16::from(p.scope_mode == ScopeLookupMode::Lexical) << 5)
        | (u16::from(p.glob_nocase) << 6)
        | (u16::from(state.syntax.posix_identifiers) << 7)
        | (u16::from(p.nounset) << 8)
        | (nul << 9)
        | (u16::from(state.scopes.allexport) << 11)
        | (u16::from(state.xtrace_local) << 12)
        | (u16::from(state.func_exit_trap.is_some()) << 13);
    JitProtectorKey {
        scope_epoch: state.scopes.scope_epoch(),
        func_epoch: state.functions.epoch(),
        trap_epoch: state.traps.epoch(),
        disabled_builtins_epoch: state.disabled_builtins.epoch(),
        disabled_patterns_epoch: state.disabled_patterns.epoch(),
        hot_opts_bits: state.hot_opts.bits(),
        policy_bits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_set_bumps_only_on_actual_changes() {
        let mut set = EpochSet::new();
        assert_eq!(set.epoch(), 0);
        assert!(set.is_empty());

        // Removing missing item is a no-op.
        assert!(!set.remove("echo"));
        assert_eq!(set.epoch(), 0);

        // Clearing empty set is a no-op.
        set.clear();
        assert_eq!(set.epoch(), 0);

        // Insert bumps epoch.
        assert!(set.insert("echo".to_string()));
        assert_eq!(set.epoch(), 1);
        assert!(set.contains("echo"));

        // Duplicate insert is a no-op.
        assert!(!set.insert("echo".to_string()));
        assert_eq!(set.epoch(), 1);

        // replace_from with identical set is a no-op.
        let same = set.clone_inner();
        set.replace_from(&same);
        assert_eq!(set.epoch(), 1);

        // replace_from with different set bumps epoch.
        let mut other = FxHashSet::default();
        other.insert("print".to_string());
        set.replace_from(&other);
        assert_eq!(set.epoch(), 2);
        assert!(!set.contains("echo"));
        assert!(set.contains("print"));

        // Remove bumps epoch.
        assert!(set.remove("print"));
        assert_eq!(set.epoch(), 3);
        assert!(set.is_empty());

        // Clear non-empty bumps epoch.
        assert!(set.insert("a".to_string()));
        assert_eq!(set.epoch(), 4);
        set.clear();
        assert_eq!(set.epoch(), 5);
        assert!(set.is_empty());
    }
}
