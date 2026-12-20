//! GNU Bash 5.3 `hashlib.c` FNV-1 32-bit associative-array iteration order and Park-Miller
//! LCRNG (`$RANDOM`).

use osh_core::SmallBytes;
use rustc_hash::FxHashMap;

/// Initial bucket count for Bash associative arrays (`ASSOC_HASH_BUCKETS` in `assoc.h`).
pub const ASSOC_HASH_BUCKETS: usize = 1024;

/// Default bucket count in Bash `hashlib.c` (`DEFAULT_HASH_BUCKETS`).
pub const DEFAULT_HASH_BUCKETS: usize = 128;

/// Bucket count for `BASH_ALIASES` (`ALIAS_HASH_BUCKETS` in `alias.c`).
pub const ALIAS_HASH_BUCKETS: usize = 64;

/// Bucket count for `BASH_CMDS` (`FILENAME_HASH_BUCKETS` in `hashcmd.h`).
pub const FILENAME_HASH_BUCKETS: usize = 256;

/// Computes GNU Bash `hashlib.c::hash_string` (32-bit FNV-1 with C `signed char` promotion).
#[must_use]
pub fn hash_string(s: &[u8]) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for &b in s {
        h = h.wrapping_mul(16_777_619);
        // `hash_string(const char *s)` on x86_64 Linux sign-extends `char` before XOR.
        h ^= (b as i8 as i32) as u32;
    }
    h
}

/// Computes the active power-of-two bucket count for `len` entries starting at `initial`.
#[inline]
#[must_use]
pub const fn effective_buckets(initial: usize, len: usize) -> usize {
    let mut nbuckets = if initial == 0 {
        DEFAULT_HASH_BUCKETS
    } else {
        initial
    };
    while len >= nbuckets * 2 {
        if let Some(grown) = nbuckets.checked_mul(4) {
            nbuckets = grown;
        } else {
            break;
        }
    }
    nbuckets
}

/// Sorts `(key, value)` pairs in GNU Bash 5.3 `hashlib.c` bucket traversal order using
/// `ASSOC_HASH_BUCKETS` (1024).
pub fn sort_assoc_pairs_bash(pairs: &mut [(SmallBytes, SmallBytes)]) {
    sort_assoc_pairs_bash_buckets(pairs, ASSOC_HASH_BUCKETS);
}

/// Sorts `(key, value)` pairs in GNU Bash 5.3 `hashlib.c` bucket traversal order starting from
/// `initial_buckets` (`1024` for user associative arrays, `128` for `BASH_ALIASES`/`BASH_CMDS`).
pub fn sort_assoc_pairs_bash_buckets(
    pairs: &mut [(SmallBytes, SmallBytes)],
    initial_buckets: usize,
) {
    if pairs.len() <= 1 {
        return;
    }
    let mask = (effective_buckets(initial_buckets, pairs.len()) - 1) as u32;
    pairs.sort_unstable_by(|(ka, _), (kb, _)| {
        let ba = hash_string(ka.as_bytes()) & mask;
        let bb = hash_string(kb.as_bytes()) & mask;
        ba.cmp(&bb).then_with(|| ka.cmp(kb))
    });
}

/// Collects associative-array entries in GNU Bash 5.3 `hashlib.c` bucket traversal order.
#[must_use]
pub fn sorted_assoc_entries(
    map: &FxHashMap<SmallBytes, SmallBytes>,
) -> Vec<(&SmallBytes, &SmallBytes)> {
    sorted_assoc_entries_buckets(map, ASSOC_HASH_BUCKETS)
}

/// Collects associative-array entries in GNU Bash 5.3 `hashlib.c` bucket traversal order
/// starting from `initial_buckets` (`1024` for fresh associative arrays, `128` for converted
/// scalar-to-associative arrays).
#[must_use]
pub fn sorted_assoc_entries_buckets(
    map: &FxHashMap<SmallBytes, SmallBytes>,
    initial_buckets: usize,
) -> Vec<(&SmallBytes, &SmallBytes)> {
    let mut entries: Vec<(&SmallBytes, &SmallBytes)> = map.iter().collect();
    if entries.len() <= 1 {
        return entries;
    }
    let mask = (effective_buckets(initial_buckets, entries.len()) - 1) as u32;
    entries.sort_unstable_by(|(ka, _), (kb, _)| {
        let ba = hash_string(ka.as_bytes()) & mask;
        let bb = hash_string(kb.as_bytes()) & mask;
        ba.cmp(&bb).then_with(|| ka.cmp(kb))
    });
    entries
}

/// GNU Bash 5.3 Park-Miller minimal-standard LCRNG (`lib/sh/random.c`) for `$RANDOM`.
#[derive(Copy, Clone, Debug)]
pub struct BashRandom {
    seed: u32,
    last: u16,
}

impl Default for BashRandom {
    fn default() -> Self {
        Self::new()
    }
}

impl BashRandom {
    /// Creates a new `$RANDOM` generator with Bash's default initial seed (`1`).
    #[must_use]
    pub const fn new() -> Self {
        Self { seed: 1, last: 0 }
    }

    /// Resets the generator seed (`RANDOM=value`), matching `sbrand`.
    pub const fn seed(&mut self, seed: u32) {
        self.seed = seed;
        self.last = 0;
    }

    /// Advances the generator and returns a 15-bit value in `0..=32767` distinct from the
    /// previous value (`get_random_number` in `variables.c`).
    pub fn next_val(&mut self) -> u16 {
        loop {
            self.seed = intrand32(self.seed);
            let rv = (((self.seed >> 16) ^ (self.seed & 0xffff)) & 0x7fff) as u16;
            if rv != self.last {
                self.last = rv;
                return rv;
            }
        }
    }
}

const fn intrand32(last: u32) -> u32 {
    let ret = if last == 0 { 123_459_876 } else { last };
    let h = (ret / 127_773) as i64;
    let l = (ret % 127_773) as i64;
    let t = 16_807_i64 * l - 2_836_i64 * h;
    (if t < 0 { t + 0x7fff_ffff } else { t }) as u32
}

#[cfg(test)]
mod tests {
    use super::{BashRandom, hash_string};

    #[test]
    fn bash_hash_bucket_order_matches_bash53() {
        let keys = [b"four".as_slice(), b"0", b"two", b"three", b"one"];
        let buckets: Vec<u32> = keys.iter().map(|k| hash_string(k) & 1023).collect();
        assert_eq!(buckets, [89, 303, 541, 719, 767]);
    }

    #[test]
    fn bash_random_seed_42_matches_bash53() {
        let mut rng = BashRandom::new();
        rng.seed(42);
        let seq = [
            rng.next_val(),
            rng.next_val(),
            rng.next_val(),
            rng.next_val(),
            rng.next_val(),
            rng.next_val(),
        ];
        assert_eq!(seq, [17772, 26794, 1435, 24388, 11074, 32198]);
    }
}
