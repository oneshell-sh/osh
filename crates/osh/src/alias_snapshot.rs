//! Thin `osh-state` adapters wrapping [`osh_parse::alias::AliasSnapshot`] and [`AliasLookup`].

use std::collections::HashSet;
use std::hash::BuildHasher;

use osh_core::{Interner, SmallBytes};
use osh_parse::AliasLookup;
use osh_parse::alias::AliasSnapshot as InnerSnapshot;
use osh_state::AliasTable;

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

/// Thin wrapper binding [`osh_parse::alias::AliasSnapshot`] to `osh_state::AliasTable`.
#[derive(Default, Debug)]
pub(crate) struct AliasSnapshot(InnerSnapshot);

impl AliasSnapshot {
    #[inline]
    #[must_use]
    pub(crate) const fn content_fingerprint(&self) -> u64 {
        self.0.content_fingerprint()
    }

    pub(crate) fn sync_disabled_reswords<S: BuildHasher>(&mut self, live: &HashSet<SmallBytes, S>) {
        self.0.sync_disabled_reswords(live);
    }

    pub(crate) fn sync(&mut self, table: &AliasTable, interner: &Interner) {
        let fp = table.fingerprint();
        if self.0.is_current(fp) {
            return;
        }
        self.0.sync_entries(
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
    }
}

impl AliasLookup for AliasSnapshot {
    #[inline]
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        self.0.lookup_normal(name)
    }

    #[inline]
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        self.0.lookup_global(name)
    }

    #[inline]
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]> {
        self.0.lookup_suffix(ext)
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        self.0.fingerprint()
    }

    #[inline]
    fn is_resword_disabled(&self, name: &[u8]) -> bool {
        self.0.is_resword_disabled(name)
    }
}
