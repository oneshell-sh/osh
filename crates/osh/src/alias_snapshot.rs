//! Read-only [`AliasAdapter`] and delta-synced [`AliasSnapshot`] with content-based fingerprinting.

use std::collections::{HashMap, HashSet};

use osh_core::{Interner, SmallBytes};
use osh_frontend::AliasLookup;
use osh_state::{AliasChangeKind, AliasTable};

const ALIAS_KIND_NORMAL: u8 = 1;
const ALIAS_KIND_GLOBAL: u8 = 2;
const ALIAS_KIND_SUFFIX: u8 = 3;

/// Read-only adapter exposing [`AliasTable`] through [`AliasLookup`] for `osh-frontend`.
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
        let sym = self.interner.lookup(name)?;
        self.table.get_normal(sym).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        let sym = self.interner.lookup(name)?;
        self.table.get_global(sym).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]> {
        let sym = self.interner.lookup(ext)?;
        self.table.get_suffix(sym).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        self.table.fingerprint()
    }
}

/// Fingerprint- and delta-cached owned alias snapshot so parsing can borrow `&dyn AliasLookup`
/// simultaneously with `&mut Interner` in O(1) amortized time per alias definition.
///
/// Also maintains a `Symbol`-independent `content_fingerprint` hashed over alias name and
/// expansion bytes so on-disk HIR cache keys and per-unit guards remain deterministic across
/// independent shell processes with differing interner symbol assignments.
#[derive(Default, Debug)]
pub(crate) struct AliasSnapshot {
    fingerprint: u64,
    content_fingerprint: u64,
    sync_epoch: u64,
    sync_cursor: usize,
    initialized: bool,
    normal: HashMap<SmallBytes, SmallBytes>,
    global: HashMap<SmallBytes, SmallBytes>,
    suffix: HashMap<SmallBytes, SmallBytes>,
    pub(crate) disabled_reswords: HashSet<SmallBytes>,
}

impl AliasSnapshot {
    /// Returns the `Symbol`-independent deterministic fingerprint of the synced alias set.
    #[inline]
    #[must_use]
    pub(crate) const fn content_fingerprint(&self) -> u64 {
        self.content_fingerprint
    }

    /// Synchronizes disabled reserved words when their membership changed.
    pub(crate) fn sync_disabled_reswords<S: std::hash::BuildHasher>(
        &mut self,
        live: &HashSet<SmallBytes, S>,
    ) {
        if self.disabled_reswords.len() != live.len()
            || !live.iter().all(|k| self.disabled_reswords.contains(k))
        {
            self.disabled_reswords = live.iter().cloned().collect();
        }
    }

    /// Synchronizes this snapshot with `table`, updating `content_fingerprint` incrementally.
    pub(crate) fn sync(&mut self, table: &AliasTable, interner: &Interner) {
        let fp = table.fingerprint();
        let (epoch, cursor) = table.sync_cursor();
        if self.initialized
            && self.fingerprint == fp
            && self.sync_epoch == epoch
            && self.sync_cursor == cursor
        {
            return;
        }
        if self.initialized
            && let Some(changes) = table.changes_since(self.sync_epoch, self.sync_cursor)
        {
            for (kind, sym) in changes {
                let Some(name) = interner.try_resolve(sym) else {
                    continue;
                };
                match kind {
                    AliasChangeKind::Normal => {
                        let new_val = table.get_normal(sym).cloned();
                        Self::apply_delta(
                            &mut self.normal,
                            &mut self.content_fingerprint,
                            ALIAS_KIND_NORMAL,
                            name,
                            new_val,
                        );
                    }
                    AliasChangeKind::Global => {
                        let new_val = table.get_global(sym).cloned();
                        Self::apply_delta(
                            &mut self.global,
                            &mut self.content_fingerprint,
                            ALIAS_KIND_GLOBAL,
                            name,
                            new_val,
                        );
                    }
                    AliasChangeKind::Suffix => {
                        let new_val = table.get_suffix(sym).cloned();
                        Self::apply_delta(
                            &mut self.suffix,
                            &mut self.content_fingerprint,
                            ALIAS_KIND_SUFFIX,
                            name,
                            new_val,
                        );
                    }
                }
            }
            self.fingerprint = fp;
            self.sync_epoch = epoch;
            self.sync_cursor = cursor;
            return;
        }

        self.normal.clear();
        self.global.clear();
        self.suffix.clear();
        let mut content_fp = 0u64;
        for (&sym, val) in &table.normal {
            if let Some(name) = interner.try_resolve(sym) {
                content_fp ^= alias_bytes_hash(ALIAS_KIND_NORMAL, name, val.as_bytes());
                self.normal
                    .insert(SmallBytes::from_slice(name), val.clone());
            }
        }
        for (&sym, val) in &table.global {
            if let Some(name) = interner.try_resolve(sym) {
                content_fp ^= alias_bytes_hash(ALIAS_KIND_GLOBAL, name, val.as_bytes());
                self.global
                    .insert(SmallBytes::from_slice(name), val.clone());
            }
        }
        for (&sym, val) in &table.suffix {
            if let Some(name) = interner.try_resolve(sym) {
                content_fp ^= alias_bytes_hash(ALIAS_KIND_SUFFIX, name, val.as_bytes());
                self.suffix
                    .insert(SmallBytes::from_slice(name), val.clone());
            }
        }
        self.content_fingerprint = content_fp;
        self.fingerprint = fp;
        self.sync_epoch = epoch;
        self.sync_cursor = cursor;
        self.initialized = true;
    }

    fn apply_delta(
        map: &mut HashMap<SmallBytes, SmallBytes>,
        content_fp: &mut u64,
        kind: u8,
        name: &[u8],
        new_val: Option<SmallBytes>,
    ) {
        match new_val {
            Some(val) => {
                let new_h = alias_bytes_hash(kind, name, val.as_bytes());
                if let Some(old) = map.insert(SmallBytes::from_slice(name), val) {
                    *content_fp ^= alias_bytes_hash(kind, name, old.as_bytes());
                }
                *content_fp ^= new_h;
            }
            None => {
                if let Some(old) = map.remove(name) {
                    *content_fp ^= alias_bytes_hash(kind, name, old.as_bytes());
                }
            }
        }
    }
}

impl AliasLookup for AliasSnapshot {
    #[inline]
    fn lookup_normal(&self, name: &[u8]) -> Option<&[u8]> {
        self.normal.get(name).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_global(&self, name: &[u8]) -> Option<&[u8]> {
        self.global.get(name).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn lookup_suffix(&self, ext: &[u8]) -> Option<&[u8]> {
        self.suffix.get(ext).map(SmallBytes::as_bytes)
    }

    #[inline]
    fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    #[inline]
    fn is_resword_disabled(&self, name: &[u8]) -> bool {
        self.disabled_reswords.contains(name)
    }
}

#[inline]
fn alias_bytes_hash(kind: u8, name: &[u8], val: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    h ^= u64::from(kind);
    h = h.wrapping_mul(0x0000_0100_0000_01b3_u64);
    for &b in name {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3_u64);
    }
    h ^= 0xff;
    h = h.wrapping_mul(0x0000_0100_0000_01b3_u64);
    for &b in val {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3_u64);
    }
    mix64(h)
}

#[inline]
pub(crate) fn mix64(mut h: u64) -> u64 {
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}
