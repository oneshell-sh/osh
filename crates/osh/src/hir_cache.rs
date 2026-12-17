//! Content-addressed on-disk HIR cache with pure-Rust FIPS 180-4 SHA-256 keys and atomic writes.

use std::collections::HashSet;
use std::hash::BuildHasher;
use std::path::PathBuf;
use std::sync::Arc;

use osh_core::{Interner, SmallBytes, SourceId, SyntaxOptions};
use osh_hir::{
    CachedUnit, CachedUnitRef, HIR_CACHE_VERSION, HirUnit, decode_cached_units,
    encode_cached_units, pack_syntax_options,
};

use crate::alias_snapshot::mix64;

/// Minimum source length in bytes eligible for on-disk HIR caching.
///
/// Tiny snippets (`-fc ':'`, microbenchmarks, one-liners) bypass the disk cache completely
/// with zero environment lookups, zero hashing, and zero filesystem syscalls.
pub const MIN_CACHE_SOURCE_LEN: usize = 2048;

/// Evaluation mode discriminator folded into the SHA-256 cache key.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum CacheMode {
    Incremental = 0,
    Batch = 1,
}

/// Recorded unit captured during a live cache-miss parse (borrowing via `Arc`, zero `HirUnit` clone).
pub(crate) struct RecordedUnit {
    pub(crate) start_byte: u32,
    pub(crate) end_byte: u32,
    pub(crate) syntax_opts: SyntaxOptions,
    pub(crate) alias_fingerprint: u64,
    pub(crate) disabled_reswords_fp: u64,
    pub(crate) unit: Arc<HirUnit>,
}

#[derive(Default, Debug)]
enum CacheDirState {
    #[default]
    Uninitialized,
    Disabled,
    Ready(PathBuf),
}

/// Per-session content-addressed on-disk HIR cache handle.
#[derive(Default, Debug)]
pub(crate) struct HirDiskCache {
    enabled: bool,
    dir_state: CacheDirState,
    dir_created: bool,
    tmp_seq: u32,
}

impl HirDiskCache {
    /// Creates a new disk cache handle (disabled by default for unit tests / `MockWorld`).
    #[inline]
    #[must_use]
    pub(crate) const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            dir_state: CacheDirState::Uninitialized,
            dir_created: false,
            tmp_seq: 0,
        }
    }

    /// Enables or disables disk caching for this session.
    #[inline]
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Overrides the cache directory explicitly (enabling caching without reading env vars).
    pub(crate) fn set_override_dir(&mut self, dir: PathBuf) {
        self.enabled = true;
        self.dir_state = CacheDirState::Ready(dir);
        self.dir_created = false;
    }

    /// Fast pre-check before hashing or touching the filesystem.
    #[inline]
    #[must_use]
    pub(crate) fn is_eligible(&self, source_len: usize) -> bool {
        self.enabled
            && source_len >= MIN_CACHE_SOURCE_LEN
            && !matches!(self.dir_state, CacheDirState::Disabled)
    }

    /// Lazily resolves the cache directory once per session, respecting `OSH_NO_CACHE`.
    fn resolve_dir(&mut self) -> Option<&PathBuf> {
        if matches!(self.dir_state, CacheDirState::Uninitialized) {
            self.dir_state = match resolve_env_cache_dir() {
                Some(dir) => CacheDirState::Ready(dir),
                None => CacheDirState::Disabled,
            };
        }
        match &self.dir_state {
            CacheDirState::Ready(dir) => Some(dir),
            CacheDirState::Uninitialized | CacheDirState::Disabled => None,
        }
    }

    /// Attempts to load and decode cached HIR units for `key_hex`.
    ///
    /// Missing, unreadable, corrupt, truncated, or version-mismatched files return `None`
    /// silently so the caller falls back seamlessly to live parsing.
    pub(crate) fn load(
        &mut self,
        key_hex: &str,
        source: &[u8],
        source_id: SourceId,
        interner: &mut Interner,
    ) -> Option<Vec<CachedUnit>> {
        let dir = self.resolve_dir()?;
        let path = dir.join(format!("{key_hex}.oshc"));
        let bytes = std::fs::read(&path).ok()?;
        decode_cached_units(&bytes, source, source_id, interner).ok()
    }

    /// Encodes and atomically persists `recorded` units under `key_hex`, ignoring all I/O errors.
    pub(crate) fn store_recorded(
        &mut self,
        key_hex: &str,
        recorded: &[RecordedUnit],
        interner: &Interner,
    ) {
        let Some(dir) = self.resolve_dir().cloned() else {
            return;
        };
        if !self.dir_created {
            if std::fs::create_dir_all(&dir).is_err() {
                return;
            }
            self.dir_created = true;
        }
        let refs: Vec<CachedUnitRef<'_>> = recorded
            .iter()
            .map(|r| CachedUnitRef {
                start_byte: r.start_byte,
                end_byte: r.end_byte,
                syntax_opts: r.syntax_opts,
                alias_fingerprint: r.alias_fingerprint,
                disabled_reswords_fp: r.disabled_reswords_fp,
                unit: &r.unit,
            })
            .collect();
        let encoded = encode_cached_units(&refs, interner);

        let pid = std::process::id();
        let seq = self.tmp_seq;
        self.tmp_seq = self.tmp_seq.wrapping_add(1);
        let tmp_path = dir.join(format!("{key_hex}.tmp.{pid}.{seq}"));
        let final_path = dir.join(format!("{key_hex}.oshc"));
        if std::fs::write(&tmp_path, &encoded).is_ok() {
            if std::fs::rename(&tmp_path, &final_path).is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        } else {
            let _ = std::fs::remove_file(&tmp_path);
        }
    }
}

fn resolve_env_cache_dir() -> Option<PathBuf> {
    if let Some(no_cache) = std::env::var_os("OSH_NO_CACHE")
        && !no_cache.is_empty()
        && no_cache != "0"
    {
        return None;
    }
    if let Some(explicit) = std::env::var_os("OSH_CACHE_DIR")
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("osh").join("hir-v1"));
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Some(
            PathBuf::from(home)
                .join(".cache")
                .join("osh")
                .join("hir-v1"),
        );
    }
    None
}

/// Computes an order-independent 64-bit fingerprint over disabled reserved words (`0` when empty).
#[inline]
#[must_use]
pub(crate) fn disabled_reswords_fp<S: BuildHasher>(set: &HashSet<SmallBytes, S>) -> u64 {
    if set.is_empty() {
        return 0;
    }
    let mut fp = 0u64;
    for word in set {
        let mut h = 0xcbf2_9ce4_8422_2325_u64;
        for &b in word.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3_u64);
        }
        fp ^= mix64(h);
    }
    fp
}

/// Computes the 64-character hex SHA-256 content-addressed cache key for a source buffer and
/// its initial parse-time state.
#[must_use]
pub(crate) fn compute_cache_key(
    mode: CacheMode,
    source: &[u8],
    initial_syntax_opts: SyntaxOptions,
    initial_alias_fp: u64,
    initial_disabled_rw_fp: u64,
    force_comments: bool,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(&HIR_CACHE_VERSION.to_le_bytes());
    hasher.update(&[mode as u8, u8::from(force_comments)]);
    hasher.update(&pack_syntax_options(initial_syntax_opts));
    hasher.update(&initial_alias_fp.to_le_bytes());
    hasher.update(&initial_disabled_rw_fp.to_le_bytes());
    hasher.update(&(source.len() as u64).to_le_bytes());
    hasher.update(source);
    hex_encode_32(&hasher.finalize())
}

fn hex_encode_32(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Minimal pure-Rust FIPS 180-4 SHA-256 streaming hasher (zero external dependencies).
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

impl Sha256 {
    const fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let delta = [a, b, c, d, e, f, g, h];
        for i in 0..8 {
            self.state[i] = self.state[i].wrapping_add(delta[i]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_hex(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        hex_encode_32(&h.finalize())
    }

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Streaming update across arbitrary chunk boundaries matches single-shot.
        let mut s = Sha256::new();
        s.update(b"abcdbcdecdefdefgefgh");
        s.update(b"fghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex_encode_32(&s.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn small_sources_skip_cache_eligibility() {
        let mut cache = HirDiskCache::new(true);
        assert!(!cache.is_eligible(0));
        assert!(!cache.is_eligible(MIN_CACHE_SOURCE_LEN - 1));
        assert!(cache.is_eligible(MIN_CACHE_SOURCE_LEN));
        cache.set_enabled(false);
        assert!(!cache.is_eligible(MIN_CACHE_SOURCE_LEN * 4));
    }
}
