//! File-metadata-keyed on-disk `OSHB` bytecode cache (`bc-v1`) and `.zwc` loader.
//!
//! File-backed scripts (`source` / `.`, startup RC files, `run_file`, `$fpath` autoloads,
//! and explicit `zcompile` `.zwc` bundles) cache directly on first compilation. Anonymous
//! `eval` / `-c` batches use a fixed 512-byte 2-hit admission filter (`eval_seen.bin`) so
//! repeated static init scripts promote cleanly while dynamic hooks never write `.oshbc` files.

use std::collections::HashSet;
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use osh_core::{Interner, NulFreeBytes, SmallBytes, SourceId, SyntaxOptions};
use osh_hir::pack_syntax_options;
#[cfg(unix)]
use osh_sys::UnixWorld;
use osh_sys::{FileMeta, OpenFlags, OsWorld};
use osh_vm::bytecode::codec::read_aligned_bundle;
use osh_vm::{
    BYTECODE_CACHE_VERSION, BytecodeChunk, CachedChunk, CachedChunkRef, FileStamp,
    decode_bytecode_bundle, encode_bytecode_bundle, fast_hash64,
};

use crate::alias_snapshot::mix64;

/// Minimum source length in bytes eligible for automatic `bc-v1` disk caching.
///
/// Tiny scripts and one-liners bypass disk caching with zero environment lookups or I/O.
pub const MIN_CACHE_SOURCE_LEN: usize = 2048;

/// Default maximum number of `.oshbc` artifacts retained in the cache directory.
pub const DEFAULT_MAX_CACHE_FILES: usize = 128;

/// Default maximum total size (16 MiB) of `.oshbc` artifacts retained in the cache directory.
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;

/// Number of 64-bit fingerprints tracked in the 2-hit `eval` admission ring (`eval_seen.bin`).
const EVAL_SEEN_SLOTS: usize = 64;

/// Fixed on-disk size in bytes of `eval_seen.bin` (`64 * u64` LE).
const EVAL_SEEN_BYTES: usize = EVAL_SEEN_SLOTS * 8;

/// Filename of the fixed-size 2-hit `eval` admission filter inside the `bc-v1` cache directory.
const EVAL_SEEN_FILE: &str = "eval_seen.bin";

/// Evaluation mode discriminator folded into the 64-bit cache key.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum CacheMode {
    FileIncremental = 0,
    AutoloadRaw = 1,
    AutoloadWrapped = 2,
    EvalBatch = 3,
}

/// File identity passed into `eval_incremental` / `eval_autoload` for disk-cache lookup.
#[derive(Copy, Clone, Debug)]
pub(crate) struct FileCacheCtx<'a> {
    pub(crate) path: &'a [u8],
    pub(crate) meta: FileMeta,
}

/// Recorded compiled chunk captured during a live cache-miss parse+compile pass.
pub(crate) struct RecordedChunk {
    pub(crate) start_byte: u32,
    pub(crate) end_byte: u32,
    pub(crate) syntax_opts: SyntaxOptions,
    pub(crate) alias_fingerprint: u64,
    pub(crate) disabled_reswords_fp: u64,
    pub(crate) chunk: Arc<BytecodeChunk>,
}

#[derive(Default, Debug)]
enum CacheDirState {
    #[default]
    Uninitialized,
    Disabled,
    Ready(PathBuf),
}

/// Per-session on-disk bytecode cache handle (`~/.cache/osh/bc-v1/`).
#[derive(Debug)]
pub(crate) struct BytecodeDiskCache {
    enabled: bool,
    dir_state: CacheDirState,
    tmp_seq: u32,
    max_files: usize,
    max_bytes: u64,
    eval_seen: Option<Box<[u64; EVAL_SEEN_SLOTS]>>,
}

impl Default for BytecodeDiskCache {
    fn default() -> Self {
        Self::new(false)
    }
}

impl BytecodeDiskCache {
    /// Creates a new bytecode disk cache handle (disabled by default for isolated unit tests).
    #[inline]
    #[must_use]
    pub(crate) const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            dir_state: CacheDirState::Uninitialized,
            tmp_seq: 0,
            max_files: DEFAULT_MAX_CACHE_FILES,
            max_bytes: DEFAULT_MAX_CACHE_BYTES,
            eval_seen: None,
        }
    }

    /// Enables or disables automatic disk caching for this session.
    #[inline]
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Overrides the cache directory explicitly (enabling caching without reading env vars).
    pub(crate) fn set_override_dir(&mut self, dir: PathBuf) {
        self.enabled = true;
        self.dir_state = CacheDirState::Ready(dir);
        self.eval_seen = None;
    }

    /// Overrides the maximum retained `.oshbc` file count (used in bounded-eviction tests).
    #[inline]
    pub(crate) fn set_max_files(&mut self, max_files: usize) {
        self.max_files = max_files.max(1);
    }

    /// Fast pre-check before hashing or touching the cache directory.
    #[inline]
    #[must_use]
    pub(crate) fn is_eligible(&self, source_len: usize) -> bool {
        self.enabled
            && source_len >= MIN_CACHE_SOURCE_LEN
            && !matches!(self.dir_state, CacheDirState::Disabled)
    }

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

    fn ensure_trusted_dir(&mut self) -> Option<PathBuf> {
        let dir = self.resolve_dir()?.clone();
        match check_cache_dir(&dir) {
            DirCheck::Trusted => Some(dir),
            DirCheck::Untrusted => {
                self.dir_state = CacheDirState::Disabled;
                None
            }
            DirCheck::Missing => {
                if create_cache_dir(&dir).is_err() {
                    return None;
                }
                match check_cache_dir(&dir) {
                    DirCheck::Trusted => Some(dir),
                    DirCheck::Missing | DirCheck::Untrusted => {
                        self.dir_state = CacheDirState::Disabled;
                        None
                    }
                }
            }
        }
    }

    /// Attempts to load and validate cached compiled chunks matching `key_hex` and `stamp`.
    ///
    /// Missing, stale, corrupt, truncated, schema-mismatched, or version-mismatched files return
    /// `None` silently without unlinking on the read path; the subsequent cache-miss compile
    /// atomically replaces stale artifacts via `O_EXCL` temp file + `rename`.
    pub(crate) fn load(
        &mut self,
        key_hex: &str,
        expected_stamp: FileStamp,
        source: &[u8],
        source_id: SourceId,
        interner: &mut Interner,
    ) -> Option<Vec<CachedChunk>> {
        let dir = self.resolve_dir()?.clone();
        match check_cache_dir(&dir) {
            DirCheck::Trusted => {}
            DirCheck::Missing => return None,
            DirCheck::Untrusted => {
                self.dir_state = CacheDirState::Disabled;
                return None;
            }
        }
        let path = dir.join(format!("{key_hex}.oshbc"));
        let (mut file, len) = open_trusted_regular_file(&path, self.max_bytes)?;
        let max_bytes = usize::try_from(self.max_bytes).unwrap_or(usize::MAX);
        let size_hint = usize::try_from(len).unwrap_or(max_bytes);
        let snapshot = read_aligned_bundle(&mut file, size_hint, max_bytes).ok()??;
        drop(file);
        decode_bytecode_bundle(&snapshot, Some(expected_stamp), source, source_id, interner)
            .ok()
            .map(|(_, chunks)| chunks)
    }

    /// Encodes and atomically persists `recorded` compiled chunks under `key_hex`, pruning old
    /// entries when the cache exceeds `max_files` or `max_bytes`.
    pub(crate) fn store_recorded(
        &mut self,
        key_hex: &str,
        stamp: FileStamp,
        recorded: &[RecordedChunk],
        interner: &Interner,
    ) {
        let Some(dir) = self.ensure_trusted_dir() else {
            return;
        };
        let encoded = encode_recorded_bundle(stamp, recorded, interner);
        let final_name = format!("{key_hex}.oshbc");
        let pid = std::process::id();
        if !write_atomic_private(&dir, key_hex, pid, &mut self.tmp_seq, &final_name, &encoded) {
            return;
        }
        evict_if_needed(&dir, &final_name, self.max_files, self.max_bytes);
    }

    /// Two-hit admission filter for anonymous `eval` / `-c` batches backed by `eval_seen.bin`.
    ///
    /// Reads `eval_seen.bin` at most once per session. Returns `true` when `fingerprint` was
    /// previously observed (admitting the batch for `.oshbc` storage), or `false` on first
    /// observation after rotating `fingerprint` into the fixed 512-byte ring buffer.
    pub(crate) fn check_or_record_eval_seen(&mut self, fingerprint: u64) -> bool {
        let Some(dir) = self.resolve_dir().cloned() else {
            return false;
        };
        if matches!(check_cache_dir(&dir), DirCheck::Untrusted) {
            self.dir_state = CacheDirState::Disabled;
            return false;
        }
        // Reserve `0` exclusively for unfilled ring slots.
        let fp = if fingerprint == 0 { 1 } else { fingerprint };
        let slots = self
            .eval_seen
            .get_or_insert_with(|| Box::new(read_eval_seen(&dir)));
        if slots.contains(&fp) {
            return true;
        }
        slots.rotate_right(1);
        slots[0] = fp;
        let snapshot = **slots;
        self.write_eval_seen(&snapshot);
        false
    }

    fn write_eval_seen(&mut self, slots: &[u64; EVAL_SEEN_SLOTS]) {
        let Some(dir) = self.ensure_trusted_dir() else {
            return;
        };
        let mut buf = [0u8; EVAL_SEEN_BYTES];
        let (chunks, _) = buf.as_chunks_mut::<8>();
        for (slot, dst) in slots.iter().zip(chunks) {
            *dst = slot.to_le_bytes();
        }
        let pid = std::process::id();
        let _ = write_atomic_private(
            &dir,
            "eval_seen",
            pid,
            &mut self.tmp_seq,
            EVAL_SEEN_FILE,
            &buf,
        );
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum DirCheck {
    Trusted,
    Missing,
    Untrusted,
}

#[cfg(unix)]
#[inline]
fn current_euid() -> u32 {
    UnixWorld::new().euid()
}

fn is_trusted_dir_meta(meta: &Metadata) -> bool {
    if !meta.file_type().is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        meta.uid() == current_euid() && (meta.mode() & 0o022) == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_trusted_file_meta(meta: &Metadata, max_bytes: u64) -> bool {
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return false;
    }
    #[cfg(unix)]
    {
        meta.uid() == current_euid() && (meta.mode() & 0o022) == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}

fn check_cache_dir(dir: &Path) -> DirCheck {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if is_trusted_dir_meta(&meta) {
                DirCheck::Trusted
            } else {
                DirCheck::Untrusted
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => DirCheck::Missing,
        Err(_) => DirCheck::Untrusted,
    }
}

fn create_cache_dir(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn open_trusted_regular_file(path: &Path, max_bytes: u64) -> Option<(File, u64)> {
    let lmeta = std::fs::symlink_metadata(path).ok()?;
    if !is_trusted_file_meta(&lmeta, max_bytes) {
        return None;
    }
    let file = OpenOptions::new().read(true).open(path).ok()?;
    let fmeta = file.metadata().ok()?;
    if !is_trusted_file_meta(&fmeta, max_bytes) || !same_inode(&lmeta, &fmeta) {
        return None;
    }
    Some((file, fmeta.len()))
}

fn write_atomic_private(
    dir: &Path,
    tmp_prefix: &str,
    pid: u32,
    tmp_seq: &mut u32,
    final_name: &str,
    data: &[u8],
) -> bool {
    for _ in 0..4 {
        let seq = *tmp_seq;
        *tmp_seq = tmp_seq.wrapping_add(1);
        let tmp_path = dir.join(format!("{tmp_prefix}.tmp.{pid}.{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = match opts.open(&tmp_path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        };
        if file.write_all(data).is_err() {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return false;
        }
        drop(file);
        let final_path = dir.join(final_name);
        if std::fs::rename(&tmp_path, &final_path).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            return false;
        }
        return true;
    }
    false
}

fn read_eval_seen(dir: &Path) -> [u64; EVAL_SEEN_SLOTS] {
    let mut slots = [0u64; EVAL_SEEN_SLOTS];
    let Some((file, _)) =
        open_trusted_regular_file(&dir.join(EVAL_SEEN_FILE), EVAL_SEEN_BYTES as u64)
    else {
        return slots;
    };
    let mut bytes = Vec::with_capacity(EVAL_SEEN_BYTES);
    if file
        .take((EVAL_SEEN_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() != EVAL_SEEN_BYTES
    {
        return slots;
    }
    let (chunks, _) = bytes.as_chunks::<8>();
    for (slot, &chunk) in slots.iter_mut().zip(chunks) {
        *slot = u64::from_le_bytes(chunk);
    }
    slots
}

/// Encodes recorded compiled chunks into an `OSHB` byte vector (shared by `bc-v1` and `zcompile`).
#[must_use]
pub(crate) fn encode_recorded_bundle(
    stamp: FileStamp,
    recorded: &[RecordedChunk],
    interner: &Interner,
) -> Vec<u8> {
    let refs: Vec<CachedChunkRef<'_>> = recorded
        .iter()
        .map(|r| CachedChunkRef {
            start_byte: r.start_byte,
            end_byte: r.end_byte,
            syntax_opts: r.syntax_opts,
            alias_fingerprint: r.alias_fingerprint,
            disabled_reswords_fp: r.disabled_reswords_fp,
            chunk: &r.chunk,
        })
        .collect();
    encode_bytecode_bundle(stamp, &refs, interner)
}

/// Checks for a fresh `<src_path>.zwc` sibling compiled by `zcompile` and decodes it if valid.
pub(crate) fn try_load_zwc<W: OsWorld>(
    world: &mut W,
    src_path: &[u8],
    src_meta: FileMeta,
    source: &[u8],
    source_id: SourceId,
    interner: &mut Interner,
) -> Option<Vec<CachedChunk>> {
    if src_path.is_empty() || src_path.ends_with(b".zwc") || src_path.contains(&0) {
        return None;
    }
    let mut zwc = Vec::with_capacity(src_path.len() + 4);
    zwc.extend_from_slice(src_path);
    zwc.extend_from_slice(b".zwc");
    let nfb = NulFreeBytes::new(zwc).ok()?;
    let zwc_meta = world.stat(&nfb).ok()?;
    if !zwc_meta.is_file {
        return None;
    }
    if (zwc_meta.mtime_sec, zwc_meta.mtime_nsec) < (src_meta.mtime_sec, src_meta.mtime_nsec) {
        return None;
    }
    let fd = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0).ok()?;
    let mut raw = Vec::with_capacity(zwc_meta.size.min(4 * 1024 * 1024) as usize);
    let mut buf = [0u8; 8192];
    let mut ok = true;
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if err.is_interrupted() => continue,
            Err(_) => {
                ok = false;
                break;
            }
        }
    }
    let _ = world.close_fd(fd);
    if !ok {
        return None;
    }
    let (stamp, chunks) = decode_bytecode_bundle(&raw, None, source, source_id, interner).ok()?;
    if stamp.size != source.len() as u64 || stamp.content_hash != fast_hash64(source) {
        return None;
    }
    Some(chunks)
}

fn evict_if_needed(dir: &PathBuf, keep_name: &str, max_files: usize, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(u128, u64, PathBuf, bool)> = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".oshbc") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let is_keep = name == keep_name;
        files.push((mtime, len, path, is_keep));
    }
    if files.len() <= max_files && total_bytes <= max_bytes {
        return;
    }
    files.sort_unstable_by_key(|(mtime, _, _, _)| *mtime);
    let mut count = files.len();
    for (_, len, path, is_keep) in files {
        if count <= max_files && total_bytes <= max_bytes {
            break;
        }
        if is_keep {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            count = count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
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
        return Some(PathBuf::from(xdg).join("osh").join("bc-v1"));
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home).join(".cache").join("osh").join("bc-v1"));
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
        fp ^= mix64(fast_hash64(word.as_bytes()));
    }
    fp
}

fn hash_cache_prefix(
    mode: CacheMode,
    initial_syntax_opts: SyntaxOptions,
    initial_alias_fp: u64,
    initial_disabled_rw_fp: u64,
    force_comments: bool,
) -> u64 {
    let packed = pack_syntax_options(initial_syntax_opts);
    let mut h = mix64(u64::from(BYTECODE_CACHE_VERSION));
    h ^= mix64(
        u64::from(mode as u8)
            | (u64::from(u8::from(force_comments)) << 8)
            | (u64::from(u32::from_le_bytes(packed)) << 16),
    );
    h = mix64(h ^ initial_alias_fp);
    mix64(h ^ initial_disabled_rw_fp)
}

/// Computes a compact 16-hex-character key from file path and initial parse-time context.
///
/// Keying by path (not file content) means editing a script atomically replaces its single
/// `.oshbc` file in place rather than accumulating orphaned versions on disk; freshness is
/// enforced by the 48-byte [`FileStamp`] in the bundle header.
#[must_use]
pub(crate) fn compute_file_cache_key(
    mode: CacheMode,
    path: &[u8],
    initial_syntax_opts: SyntaxOptions,
    initial_alias_fp: u64,
    initial_disabled_rw_fp: u64,
    force_comments: bool,
) -> String {
    let mut h = hash_cache_prefix(
        mode,
        initial_syntax_opts,
        initial_alias_fp,
        initial_disabled_rw_fp,
        force_comments,
    );
    h = mix64(h ^ fast_hash64(path));
    format!("{h:016x}")
}

/// Computes the 64-bit admission fingerprint and 16-hex-character cache key for an `eval` batch.
#[must_use]
pub(crate) fn compute_eval_cache_key(
    content_hash: u64,
    source_len: usize,
    initial_syntax_opts: SyntaxOptions,
    initial_alias_fp: u64,
    initial_disabled_rw_fp: u64,
    force_comments: bool,
) -> (u64, String) {
    let mut h = hash_cache_prefix(
        CacheMode::EvalBatch,
        initial_syntax_opts,
        initial_alias_fp,
        initial_disabled_rw_fp,
        force_comments,
    );
    h = mix64(h ^ content_hash);
    h = mix64(h ^ (source_len as u64));
    (h, format!("{h:016x}"))
}
