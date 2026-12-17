//! Read-only [`AliasAdapter`] and fingerprint-cached [`AliasSnapshot`] for `osh-frontend`.

use std::collections::{HashMap, HashSet};

use osh_core::{Interner, SmallBytes, Symbol};
use osh_frontend::AliasLookup;
use osh_state::AliasTable;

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

/// Fingerprint-cached owned alias snapshot so parsing can borrow `&dyn AliasLookup`
/// simultaneously with `&mut Interner`, plus a `Symbol`-independent content fingerprint.
#[derive(Default, Debug)]
pub(crate) struct AliasSnapshot {
    fingerprint: u64,
    content_fingerprint: u64,
    initialized: bool,
    normal: HashMap<SmallBytes, SmallBytes>,
    global: HashMap<SmallBytes, SmallBytes>,
    suffix: HashMap<SmallBytes, SmallBytes>,
    pub(crate) disabled_reswords: HashSet<SmallBytes>,
}

impl AliasSnapshot {
    #[inline]
    #[must_use]
    pub(crate) const fn content_fingerprint(&self) -> u64 {
        self.content_fingerprint
    }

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

    pub(crate) fn sync(&mut self, table: &AliasTable, interner: &Interner) {
        let fp = table.fingerprint();
        if self.initialized && self.fingerprint == fp {
            return;
        }
        let mut content_fp = 0u64;
        for (kind, dst, src) in [
            (1u8, &mut self.normal, &table.normal),
            (2u8, &mut self.global, &table.global),
            (3u8, &mut self.suffix, &table.suffix),
        ] {
            content_fp ^= rebuild_alias_map(kind, dst, src, interner);
        }
        self.content_fingerprint = content_fp;
        self.fingerprint = fp;
        self.initialized = true;
    }
}

fn rebuild_alias_map<S>(
    kind: u8,
    dst: &mut HashMap<SmallBytes, SmallBytes>,
    src: &HashMap<Symbol, SmallBytes, S>,
    interner: &Interner,
) -> u64 {
    dst.clear();
    let mut fp = 0u64;
    for (&sym, val) in src {
        if let Some(name) = interner.try_resolve(sym) {
            fp ^= alias_bytes_hash(kind, name, val.as_bytes());
            dst.insert(SmallBytes::from_slice(name), val.clone());
        }
    }
    fp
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
    let step = |h: &mut u64, b: u8| {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3_u64);
    };
    step(&mut h, kind);
    for &b in name {
        step(&mut h, b);
    }
    step(&mut h, 0xff);
    for &b in val {
        step(&mut h, b);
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
