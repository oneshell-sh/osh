//! Fingerprint-cached [`AliasSnapshot`] for dialect-agnostic parsing without borrowing
//! runtime state simultaneously with `&mut Interner`.

use std::collections::HashSet;
use std::hash::BuildHasher;

use osh_core::SmallBytes;
use rustc_hash::FxHashMap;

use crate::AliasLookup;

/// Fingerprint-cached owned alias snapshot so parsing can borrow `&dyn AliasLookup`
/// simultaneously with `&mut Interner`, plus a `Symbol`-independent content fingerprint.
#[derive(Default, Debug)]
pub struct AliasSnapshot {
    fingerprint: u64,
    content_fingerprint: u64,
    initialized: bool,
    normal: FxHashMap<SmallBytes, SmallBytes>,
    global: FxHashMap<SmallBytes, SmallBytes>,
    suffix: FxHashMap<SmallBytes, SmallBytes>,
    /// Reserved words currently disabled via `disable -r`.
    pub disabled_reswords: HashSet<SmallBytes>,
}

impl AliasSnapshot {
    /// Creates an empty [`AliasSnapshot`].
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the `Symbol`-independent hash of the currently cached alias entries.
    #[inline]
    #[must_use]
    pub const fn content_fingerprint(&self) -> u64 {
        self.content_fingerprint
    }

    /// Returns the source alias-table fingerprint this snapshot was synced from.
    #[inline]
    #[must_use]
    pub const fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Returns `true` if `fingerprint` already matches the initialized snapshot cache.
    #[inline]
    #[must_use]
    pub const fn is_current(&self, fingerprint: u64) -> bool {
        self.initialized && self.fingerprint == fingerprint
    }

    /// Updates the set of disabled reserved words only when it changed.
    pub fn sync_disabled_reswords<S: BuildHasher>(&mut self, live: &HashSet<SmallBytes, S>) {
        if self.disabled_reswords.len() != live.len()
            || !live.iter().all(|k| self.disabled_reswords.contains(k))
        {
            self.disabled_reswords = live.iter().cloned().collect();
        }
    }

    /// Marks this snapshot stale so the next [`Self::sync_entries`] performs a full rebuild.
    #[inline]
    pub fn invalidate(&mut self) {
        self.initialized = false;
    }

    /// Applies one entry mutation (`1` normal, `2` global, `3` suffix) in O(1), keeping
    /// `content_fingerprint` identical to a full rebuild.
    pub fn apply_entry_delta(&mut self, kind: u8, name: &[u8], new_val: Option<&SmallBytes>) {
        let map = match kind {
            1 => &mut self.normal,
            2 => &mut self.global,
            _ => &mut self.suffix,
        };
        match new_val {
            Some(val) => {
                if map.get(name) == Some(val) {
                    return;
                }
                if let Some(old) = map.insert(SmallBytes::from_slice(name), val.clone()) {
                    self.content_fingerprint ^= alias_bytes_hash(kind, name, old.as_bytes());
                }
                self.content_fingerprint ^= alias_bytes_hash(kind, name, val.as_bytes());
            }
            None => {
                if let Some(old) = map.remove(name) {
                    self.content_fingerprint ^= alias_bytes_hash(kind, name, old.as_bytes());
                }
            }
        }
    }

    /// Records the source alias-table fingerprint after applying a complete delta batch.
    #[inline]
    pub fn finish_delta_sync(&mut self, fingerprint: u64) {
        self.fingerprint = fingerprint;
        self.initialized = true;
    }

    /// Rebuilds the snapshot maps from resolved `(name, value)` iterators when `fingerprint`
    /// changes from the cached value.
    pub fn sync_entries<'a>(
        &mut self,
        fingerprint: u64,
        normal: impl IntoIterator<Item = (&'a [u8], &'a SmallBytes)>,
        global: impl IntoIterator<Item = (&'a [u8], &'a SmallBytes)>,
        suffix: impl IntoIterator<Item = (&'a [u8], &'a SmallBytes)>,
    ) {
        if self.is_current(fingerprint) {
            return;
        }
        let mut content_fp = 0u64;
        content_fp ^= rebuild_alias_map(1u8, &mut self.normal, normal);
        content_fp ^= rebuild_alias_map(2u8, &mut self.global, global);
        content_fp ^= rebuild_alias_map(3u8, &mut self.suffix, suffix);
        self.content_fingerprint = content_fp;
        self.fingerprint = fingerprint;
        self.initialized = true;
    }
}

fn rebuild_alias_map<'a>(
    kind: u8,
    dst: &mut FxHashMap<SmallBytes, SmallBytes>,
    entries: impl IntoIterator<Item = (&'a [u8], &'a SmallBytes)>,
) -> u64 {
    dst.clear();
    let mut fp = 0u64;
    for (name, val) in entries {
        fp ^= alias_bytes_hash(kind, name, val.as_bytes());
        dst.insert(SmallBytes::from_slice(name), val.clone());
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

/// SplitMix64 finalizer shared across alias snapshots and bytecode cache fingerprints.
#[inline]
#[must_use]
pub fn mix64(mut h: u64) -> u64 {
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}
