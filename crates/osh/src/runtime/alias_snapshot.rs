//! Thin `osh-state` adapters wrapping [`osh_parse::alias::AliasSnapshot`] and [`AliasLookup`].

use std::collections::HashSet;
use std::hash::BuildHasher;

use osh_core::{Interner, SmallBytes};
use osh_parse::AliasLookup;
use osh_parse::alias::AliasSnapshot as InnerSnapshot;
use osh_state::{AliasChangeKind, AliasTable};

/// Read-only adapter exposing [`AliasTable`] through [`AliasLookup`] for `osh-parse`.
#[derive(Debug)]
pub struct AliasAdapter<'a> {
    table: &'a AliasTable,
    interner: &'a Interner,
}

impl<'a> AliasAdapter<'a> {
    /// Creates an [`AliasAdapter`] borrowing `table` and `interner`.
    #[inline]
    #[must_use]
    pub const fn new(table: &'a AliasTable, interner: &'a Interner) -> Self {
        Self { table, interner }
    }
}

impl AliasLookup for AliasAdapter<'_> {
    #[inline]
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        self.table
            .get_normal(self.interner.lookup(name)?)
            .map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        self.table
            .get_global(self.interner.lookup(name)?)
            .map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]> {
        self.table
            .get_suffix(self.interner.lookup(ext)?)
            .map(SmallBytes::as_bytes)
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        self.table.fingerprint()
    }
}

/// Thin wrapper binding [`osh_parse::alias::AliasSnapshot`] to `osh_state::AliasTable`
/// with O(1) incremental delta synchronization.
#[derive(Default, Debug)]
pub(crate) struct AliasSnapshot {
    inner: InnerSnapshot,
    synced_table_id: Option<u64>,
    synced_epoch: u64,
}

impl AliasSnapshot {
    #[inline]
    #[must_use]
    pub(crate) const fn content_fingerprint(&self) -> u64 {
        self.inner.content_fingerprint()
    }

    pub(crate) fn sync_disabled_reswords<S: BuildHasher>(&mut self, live: &HashSet<SmallBytes, S>) {
        self.inner.sync_disabled_reswords(live);
    }

    pub(crate) fn sync(&mut self, table: &AliasTable, interner: &Interner) {
        let table_id = table.table_id();
        let epoch = table.mutation_epoch();
        let fp = table.fingerprint();
        if self.synced_table_id == Some(table_id)
            && self.synced_epoch == epoch
            && self.inner.is_current(fp)
        {
            return;
        }
        if self.synced_table_id == Some(table_id)
            && let Some(deltas) = table.deltas_since(self.synced_epoch)
            && deltas
                .iter()
                .all(|&(_, sym)| interner.try_resolve(sym).is_some())
        {
            for &(kind, sym) in deltas {
                let Some(name) = interner.try_resolve(sym) else {
                    continue;
                };
                let (tag, val) = match kind {
                    AliasChangeKind::Normal => (1u8, table.get_normal(sym)),
                    AliasChangeKind::Global => (2u8, table.get_global(sym)),
                    AliasChangeKind::Suffix => (3u8, table.get_suffix(sym)),
                };
                self.inner.apply_entry_delta(tag, name, val);
            }
            self.inner.finish_delta_sync(fp);
            self.synced_epoch = epoch;
            return;
        }
        self.inner.invalidate();
        self.inner.sync_entries(
            fp,
            table
                .normal
                .iter()
                .filter_map(|(&sym, val)| interner.try_resolve(sym).map(|name| (name, val))),
            table
                .global
                .iter()
                .filter_map(|(&sym, val)| interner.try_resolve(sym).map(|name| (name, val))),
            table
                .suffix
                .iter()
                .filter_map(|(&sym, val)| interner.try_resolve(sym).map(|name| (name, val))),
        );
        self.synced_table_id = Some(table_id);
        self.synced_epoch = epoch;
    }
}

impl AliasLookup for AliasSnapshot {
    #[inline]
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        self.inner.lookup_normal(name)
    }

    #[inline]
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        self.inner.lookup_global(name)
    }

    #[inline]
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]> {
        self.inner.lookup_suffix(ext)
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        self.inner.fingerprint()
    }

    #[inline]
    fn is_resword_disabled(&self, name: &[u8]) -> bool {
        self.inner.is_resword_disabled(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_matches_fresh(snap: &AliasSnapshot, table: &AliasTable, interner: &Interner) {
        let mut fresh = AliasSnapshot::default();
        fresh.sync(table, interner);
        assert_eq!(snap.content_fingerprint(), fresh.content_fingerprint());
        assert_eq!(snap.fingerprint(), fresh.fingerprint());
        for (&sym, expected) in &table.normal {
            let name = interner.resolve(sym);
            assert_eq!(snap.lookup_normal(name), Some(expected.as_bytes()));
        }
        for (&sym, expected) in &table.global {
            let name = interner.resolve(sym);
            assert_eq!(snap.lookup_global(name), Some(expected.as_bytes()));
        }
        for (&sym, expected) in &table.suffix {
            let name = interner.resolve(sym);
            assert_eq!(snap.lookup_suffix(name), Some(expected.as_bytes()));
        }
    }

    #[test]
    fn incremental_sync_matches_full_rebuild_across_mutations_rollover_and_clone() {
        let mut interner = Interner::new();
        let mut tbl = AliasTable::new();
        let mut snap = AliasSnapshot::default();
        snap.sync(&tbl, &interner);

        let mut syms = Vec::new();
        for i in 0..300 {
            let name = format!("g{i}");
            let sym = interner.intern_str(&name);
            syms.push(sym);
            tbl.set_normal(sym, SmallBytes::from(format!("git cmd {i}")));
            snap.sync(&tbl, &interner);
            assert_matches_fresh(&snap, &tbl, &interner);
        }

        // Overwrite existing, add global/suffix, remove some.
        tbl.set_normal(syms[0], SmallBytes::from("git status --short"));
        let gsym = interner.intern_str("G");
        let ssym = interner.intern_str("md");
        tbl.set_global(gsym, SmallBytes::from("| rg"));
        tbl.set_suffix(ssym, SmallBytes::from("glow"));
        snap.sync(&tbl, &interner);
        assert_matches_fresh(&snap, &tbl, &interner);

        tbl.remove_normal(syms[1]);
        tbl.remove_global(gsym);
        snap.sync(&tbl, &interner);
        assert_eq!(snap.lookup_normal(b"g1"), None);
        assert_eq!(snap.lookup_global(b"G"), None);
        assert_matches_fresh(&snap, &tbl, &interner);

        // Clone gets distinct table_id and triggers a clean rebuild.
        let mut cloned = tbl.clone();
        cloned.set_suffix(ssym, SmallBytes::from("bat"));
        snap.sync(&cloned, &interner);
        assert_eq!(snap.lookup_suffix(b"md"), Some(b"bat".as_slice()));
        assert_matches_fresh(&snap, &cloned, &interner);

        // clear_normal and recompute_fingerprint invalidate deltas cleanly.
        cloned.clear_normal();
        snap.sync(&cloned, &interner);
        assert_eq!(snap.lookup_normal(b"g0"), None);
        assert_matches_fresh(&snap, &cloned, &interner);

        cloned.normal.insert(syms[2], SmallBytes::from("direct"));
        cloned.recompute_fingerprint();
        snap.sync(&cloned, &interner);
        assert_eq!(snap.lookup_normal(b"g2"), Some(b"direct".as_slice()));
        assert_matches_fresh(&snap, &cloned, &interner);
    }
}
