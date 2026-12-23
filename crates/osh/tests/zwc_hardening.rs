//! Regression tests for wave-15 `.zwc` streaming validation, atomic writes, deferred source
//! path absolutization, and stale `.tmp.*` cache eviction.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use osh_sys::{HostInfo, UnixWorld};
use osh_vm::fast_hash64;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const HEADER_LEN: usize = 80;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("osh-wave15-zwc-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn find_unique_subslice(haystack: &[u8], needle: &[u8]) -> usize {
    let mut matches = haystack
        .windows(needle.len())
        .enumerate()
        .filter_map(|(i, w)| (w == needle).then_some(i));
    let first = matches
        .next()
        .unwrap_or_else(|| panic!("needle {needle:02x?} not found in payload"));
    assert!(
        matches.next().is_none(),
        "needle {needle:02x?} matched more than once in payload"
    );
    first
}

fn recompute_wire_checksum(bundle: &mut [u8]) {
    let wire_len = u64::from_le_bytes(bundle[72..80].try_into().expect("wire_len")) as usize;
    let wire_end = HEADER_LEN + wire_len;
    let csum = fast_hash64(&bundle[24..wire_end]);
    bundle[16..24].copy_from_slice(&csum.to_le_bytes());
}

fn zcompile_file(lib: &Path, cache_dir: &Path) {
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &format!("zcompile -U '{}'", lib.display())])
        .env("OSH_CACHE_DIR", cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run zcompile");
    assert!(
        out.status.success(),
        "zcompile failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn zwc_corrupted_before_exec_warns_and_runs_source_once() {
    let tmp = TempDir::new("before-exec");
    let cache_dir = tmp.path.join("cache");
    let lib = tmp.path.join("lib.zsh");
    let zwc = tmp.path.join("lib.zsh.zwc");
    let marker = tmp.path.join("marker.txt");

    let src = format!(
        "print -r -- ran >> '{}'\nlazy_fn() {{\n  print -r -- lazy\n}}\n",
        marker.display()
    );
    fs::write(&lib, &src).expect("write lib");
    zcompile_file(&lib, &cache_dir);

    let mut bytes = fs::read(&zwc).expect("read zwc");
    let wire_len = u64::from_le_bytes(bytes[72..80].try_into().expect("wire_len")) as usize;
    let wire_end = HEADER_LEN + wire_len;
    let body_blob_start = (wire_end + 15) & !15;
    let body_blob_len = (bytes.len() - body_blob_start) as u32;
    assert!(body_blob_len > 0, "expected non-empty lazy body_blob");

    // Corrupt `WireLazyFuncGroup.body_len` beyond `body_blob_len` while keeping `wire_checksum`
    // valid so pre-exec `validate_stream_plan` catches it before chunk 0 executes.
    let pos = HEADER_LEN
        + find_unique_subslice(&bytes[HEADER_LEN..wire_end], &body_blob_len.to_le_bytes());
    bytes[pos..pos + 4].copy_from_slice(&(body_blob_len + 16).to_le_bytes());
    recompute_wire_checksum(&mut bytes);
    fs::write(&zwc, &bytes).expect("write mutated zwc");

    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &format!("source '{}'", lib.display())])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run source");
    assert!(
        out.status.success(),
        "expected clean source fallback, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid description"),
        "expected invalid description warning, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("read marker"),
        "ran\n",
        "chunk 0 must not execute twice when entry 1 fails pre-exec validation"
    );
}

#[test]
fn zwc_corrupted_after_exec_does_not_replay_source() {
    let tmp = TempDir::new("after-exec");
    let cache_dir = tmp.path.join("cache");
    let lib = tmp.path.join("lib.zsh");
    let zwc = tmp.path.join("lib.zsh.zwc");
    let marker = tmp.path.join("marker.txt");

    let chunk0 = format!("print -r -- ran >> '{}'\n", marker.display());
    let sep = "lazy_sep() {\n  print -r -- sep\n}\n";
    let chunk1 = format!(
        "for __zwc_i in a b; do\n  print -r -- second >> '{}'\ndone\n",
        marker.display()
    );
    let src = format!("{chunk0}{sep}{chunk1}");
    fs::write(&lib, &src).expect("write lib");
    zcompile_file(&lib, &cache_dir);

    let mut bytes = fs::read(&zwc).expect("read zwc");
    let wire_len = u64::from_le_bytes(bytes[72..80].try_into().expect("wire_len")) as usize;
    let wire_end = HEADER_LEN + wire_len;
    let payload = &bytes[HEADER_LEN..wire_end];

    // Locate `ArchivedWireChunk` for chunk1 via its unique `(start_byte, end_byte)` pair.
    let c1_start = (chunk0.len() + sep.len()) as u32;
    let c1_end = src.len() as u32;
    let mut pair = [0u8; 8];
    pair[0..4].copy_from_slice(&c1_start.to_le_bytes());
    pair[4..8].copy_from_slice(&c1_end.to_le_bytes());
    let c1_off = HEADER_LEN + find_unique_subslice(payload, &pair);

    // Search forward from chunk1's `start_byte` for its `loop_count` (`1u32`) and flip it to `0`,
    // keeping header checksum and `validate_stream_plan` valid so chunk 0 executes first and
    // chunk 1 fails `validate_decoded_chunk_with_scratch` with `CorruptedAfterExec`.
    let one = 1u32.to_le_bytes();
    let mut mutated_ok = false;
    for off in (c1_off + 24..=wire_end.saturating_sub(4)).step_by(4) {
        if bytes[off..off + 4] == one {
            let mut candidate = bytes.clone();
            candidate[off..off + 4].copy_from_slice(&0u32.to_le_bytes());
            recompute_wire_checksum(&mut candidate);
            let mut interner = osh_core::Interner::new();
            let err = osh_vm::decode_bytecode_bundle(
                &candidate,
                None,
                src.as_bytes(),
                osh_core::SourceId(0),
                &mut interner,
            );
            if matches!(
                err,
                Err(osh_vm::bytecode::codec::BytecodeCodecError::InvalidChunkIndex)
            ) {
                bytes = candidate;
                mutated_ok = true;
                break;
            }
        }
    }
    assert!(
        mutated_ok,
        "failed to locate chunk1 loop_count inside archived WireChunk"
    );
    fs::write(&zwc, &bytes).expect("write mutated zwc");

    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &format!("source '{}'", lib.display())])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run source");
    assert!(
        !out.status.success(),
        "expected non-zero exit when chunk1 fails after chunk0 executed"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid description"),
        "expected invalid description warning, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("read marker"),
        "ran\n",
        "source must NOT be replayed after chunk 0 already executed"
    );
}

#[test]
fn zwc_deferred_source_survives_cd_inside_script() {
    let tmp = TempDir::new("deferred-cd");
    let cache_dir = tmp.path.join("cache");
    let dir_a = tmp.path.join("dir_a");
    let dir_b = tmp.path.join("dir_b");
    fs::create_dir_all(&dir_a).expect("create dir_a");
    fs::create_dir_all(&dir_b).expect("create dir_b");

    let script_a = dir_a.join("script.zsh");
    let script_b = dir_b.join("script.zsh");
    let src_a = format!(
        "cd '{}'\nlazy_fn() {{\n  :\n  print -r -- \"lazy:$LINENO\"\n  whence -f lazy_fn\n}}\n",
        dir_b.display()
    );
    let src_b = "lazy_fn() {\n  print -r -- DECOY_SHOULD_NOT_BE_READ\n}\n";
    fs::write(&script_a, &src_a).expect("write script_a");
    fs::write(&script_b, src_b).expect("write decoy script_b");
    zcompile_file(&script_a, &cache_dir);

    let out = Command::new(OSH_BIN)
        .current_dir(&dir_a)
        .args(["zsh", "-fc", "source ./script.zsh; lazy_fn"])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run source with cd");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("lazy:2"),
        "expected deferred LINENO from dir_a/script.zsh, got stdout={stdout:?}"
    );
    assert!(
        stdout.contains("print -r -- \"lazy:$LINENO\""),
        "expected whence -f body from dir_a/script.zsh, got stdout={stdout:?}"
    );
    assert!(
        !stdout.contains("DECOY"),
        "deferred source read was redirected to dir_b after cd: {stdout:?}"
    );
}

#[test]
fn zcompile_does_not_truncate_existing_zwc_when_atomic_create_fails() {
    if UnixWorld::new().euid() == 0 {
        return;
    }
    let tmp = TempDir::new("no-trunc");
    let cache_dir = tmp.path.join("cache");
    let locked = tmp.path.join("locked");
    fs::create_dir_all(&locked).expect("create locked dir");
    let lib = locked.join("lib.zsh");
    let zwc = locked.join("lib.zsh.zwc");
    fs::write(&lib, "X=1\n").expect("write lib");
    fs::write(&zwc, b"KEEP_EXISTING_ZWC").expect("write existing zwc");
    fs::set_permissions(&zwc, fs::Permissions::from_mode(0o644)).expect("chmod zwc 0644");
    let orig_ino = fs::metadata(&zwc).expect("stat zwc").ino();

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).expect("chmod locked 0555");
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &format!("zcompile -U '{}'", lib.display())])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run zcompile in read-only dir");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("restore locked 0755");

    assert!(
        !out.status.success(),
        "zcompile must fail instead of falling back to in-place O_TRUNC"
    );
    assert_eq!(
        fs::read(&zwc).expect("read zwc after failure"),
        b"KEEP_EXISTING_ZWC"
    );
    assert_eq!(fs::metadata(&zwc).expect("stat zwc").ino(), orig_ino);
    let left_tmps: Vec<_> = fs::read_dir(&locked)
        .expect("read dir")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        left_tmps.is_empty(),
        "unexpected leftover tmp files: {left_tmps:?}"
    );
}

#[test]
fn cache_eviction_removes_stale_tmp_files_only() {
    let tmp = TempDir::new("stale-tmp");
    let cache_dir = tmp.path.join("cache");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let stale_tmp = cache_dir.join("deadbeef01234567.tmp.99999.0");
    let fresh_tmp = cache_dir.join("feedface01234567.tmp.88888.0");
    let unrelated = cache_dir.join("notes.txt");
    fs::write(&stale_tmp, b"old orphan").expect("write stale tmp");
    fs::write(&fresh_tmp, b"in flight").expect("write fresh tmp");
    fs::write(&unrelated, b"keep me").expect("write unrelated");

    let old_time = SystemTime::now()
        .checked_sub(Duration::from_secs(120))
        .expect("old timestamp");
    fs::File::options()
        .write(true)
        .open(&stale_tmp)
        .expect("open stale tmp")
        .set_modified(old_time)
        .expect("backdate stale tmp");
    fs::File::options()
        .write(true)
        .open(&unrelated)
        .expect("open unrelated")
        .set_modified(old_time)
        .expect("backdate unrelated");

    let script = tmp.path.join("big.zsh");
    let mut body = String::from("print ok\n");
    for i in 0..80 {
        body.push_str(&format!("# padding line {i:04} for disk cache write\n"));
    }
    fs::write(&script, body).expect("write script");

    let out = Command::new(OSH_BIN)
        .args(["zsh", "-f"])
        .arg(&script)
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run big script");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !stale_tmp.exists(),
        "expected stale .tmp.* orphan to be evicted"
    );
    assert!(
        fresh_tmp.exists(),
        "fresh .tmp.* file must not be evicted (concurrent write grace window)"
    );
    assert!(
        unrelated.exists(),
        "unrelated non-temp file must not be evicted"
    );
}

fn build_synthetic_zsh_zwc(
    little: bool,
    start_words: u32,
    len_bytes: u32,
    npats: u32,
    strs_bytes: u32,
    total_bytes: usize,
) -> Vec<u8> {
    let mut buf = vec![0u8; total_bytes];
    let magic = if little {
        [0x07u8, 0x06, 0x05, 0x04]
    } else {
        [0x04u8, 0x05, 0x06, 0x07]
    };
    buf[0..4].copy_from_slice(&magic);
    let write_u32 = |b: &mut [u8], off: usize, v: u32| {
        let bytes = if little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        };
        b[off..off + 4].copy_from_slice(&bytes);
    };
    write_u32(&mut buf, 48, start_words);
    write_u32(&mut buf, 52, len_bytes);
    write_u32(&mut buf, 56, npats);
    write_u32(&mut buf, 60, strs_bytes);
    buf
}

#[test]
fn foreign_zsh_zwc_larger_than_quarter_file_falls_back_silently() {
    let tmp = TempDir::new("foreign-zsh-zwc");
    let cache_dir = tmp.path.join("cache");
    let lib = tmp.path.join("lib.zsh");
    let zwc = tmp.path.join("lib.zsh.zwc");
    fs::write(&lib, "print -r -- foreign-ok\n").expect("write lib");

    // Valid LE and BE headers where `start = 28` wordcodes (112 bytes), `len = 400` bytes
    // (`start + len = 428 > total_words = 256`), which used to fail due to word/byte mismatch.
    for little in [true, false] {
        let raw = build_synthetic_zsh_zwc(little, 28, 400, 4, 360, 1024);
        fs::write(&zwc, &raw).expect("write synthetic zwc");
        fs::set_permissions(&zwc, fs::Permissions::from_mode(0o644)).expect("chmod zwc 0644");
        let out = Command::new(OSH_BIN)
            .args(["zsh", "-fc", &format!("source '{}'", lib.display())])
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("source with synthetic foreign zwc");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "foreign-ok\n");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "",
            "valid foreign zsh .zwc (little={little}) must fall back silently"
        );
    }

    // Corrupted native Zsh headers must still emit `invalid description`.
    for (label, args) in [
        ("start_plus_len_overflow", (28u32, 920u32, 4u32, 360u32)),
        ("npats_gt_len", (28u32, 400u32, 401u32, 360u32)),
        ("strs_gt_len", (28u32, 400u32, 4u32, 401u32)),
    ] {
        let raw = build_synthetic_zsh_zwc(true, args.0, args.1, args.2, args.3, 1024);
        fs::write(&zwc, &raw).expect("write corrupt foreign zwc");
        fs::set_permissions(&zwc, fs::Permissions::from_mode(0o644)).expect("chmod zwc 0644");
        let out = Command::new(OSH_BIN)
            .args(["zsh", "-fc", &format!("source '{}'", lib.display())])
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("source with corrupt foreign zwc");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "foreign-ok\n");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("invalid description"),
            "corrupt foreign zsh .zwc ({label}) must emit invalid description, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // When real /usr/bin/zsh exists, verify its zcompile output falls back silently.
    let real_zsh = Path::new("/usr/bin/zsh");
    if real_zsh.is_file() {
        let big = tmp.path.join("real_big.zsh");
        let mut body = String::from("print -r -- real-zsh-ok\n");
        for i in 0..80 {
            body.push_str(&format!("_v_{i}={i}\n"));
        }
        fs::write(&big, body).expect("write real_big.zsh");
        let zc = Command::new(real_zsh)
            .args(["-fc", &format!("zcompile '{}'", big.display())])
            .output()
            .expect("run real zsh zcompile");
        assert!(
            zc.status.success(),
            "real zsh zcompile failed: {}",
            String::from_utf8_lossy(&zc.stderr)
        );
        let out = Command::new(OSH_BIN)
            .args(["zsh", "-fc", &format!("source '{}'", big.display())])
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("source real zsh zwc in osh");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "real-zsh-ok\n");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "",
            "real /usr/bin/zsh .zwc must not emit invalid description"
        );
    }
}

#[test]
fn oshb_schema_and_version_mismatch_fall_back_silently_while_corrupt_warns() {
    let tmp = TempDir::new("oshb-compat");
    let cache_dir = tmp.path.join("cache");
    let lib = tmp.path.join("lib.zsh");
    let zwc = tmp.path.join("lib.zsh.zwc");
    fs::write(&lib, "print -r -- compat-ok\n").expect("write lib");
    zcompile_file(&lib, &cache_dir);
    let orig = fs::read(&zwc).expect("read zwc");

    let run_source = || {
        Command::new(OSH_BIN)
            .args(["zsh", "-fc", &format!("source '{}'", lib.display())])
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("source lib")
    };

    // Schema mismatch with valid wire_checksum -> silent fallback.
    let mut diff_schema = orig.clone();
    diff_schema[8] ^= 0xFF;
    recompute_wire_checksum(&mut diff_schema);
    fs::write(&zwc, &diff_schema).expect("write diff_schema zwc");
    let out = run_source();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "compat-ok\n");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "",
        "schema mismatch with valid wire checksum must fall back silently"
    );

    // Schema mismatch + corrupted payload (invalid wire_checksum) -> must warn.
    let mut corrupt_schema = diff_schema;
    if let Some(last) = corrupt_schema.last_mut() {
        *last ^= 0xAA;
    }
    fs::write(&zwc, &corrupt_schema).expect("write corrupt_schema zwc");
    let out = run_source();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "compat-ok\n");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid description"),
        "schema mismatch with bad checksum must emit invalid description, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Older valid OSHB version (9) -> silent fallback.
    let mut old_ver = orig.clone();
    old_ver[4..8].copy_from_slice(&9u32.to_le_bytes());
    fs::write(&zwc, &old_ver).expect("write old_ver zwc");
    let out = run_source();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "compat-ok\n");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "",
        "older valid OSHB version must fall back silently"
    );

    // ASCII garbage version (`corr`) -> must warn.
    let mut garbage_ver = orig;
    garbage_ver[4..8].copy_from_slice(b"corr");
    fs::write(&zwc, &garbage_ver).expect("write garbage_ver zwc");
    let out = run_source();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "compat-ok\n");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid description"),
        "garbage OSHB version must emit invalid description, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn zcompile_two_arg_single_source_stamps_real_source_for_stream_hit() {
    let tmp = TempDir::new("two-arg-stamp");
    let cache_dir = tmp.path.join("cache");
    let lib = tmp.path.join("comp.zsh");
    let zwc = tmp.path.join("comp.zsh.zwc");
    let mut body = String::from("COMP_LOADED=yes\nprint -r -- two-arg-ok\n");
    for i in 0..80 {
        body.push_str(&format!("# padding line {i:04} for cache threshold\n"));
    }
    fs::write(&lib, &body).expect("write lib");
    let lib_ino = fs::metadata(&lib).expect("stat lib").ino();

    let zc = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            &format!("zcompile -R '{}' '{}'", zwc.display(), lib.display()),
        ])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run zcompile -R");
    assert!(
        zc.status.success(),
        "zcompile -R failed: {}",
        String::from_utf8_lossy(&zc.stderr)
    );

    let zwc_bytes = fs::read(&zwc).expect("read zwc");
    assert!(zwc_bytes.len() >= HEADER_LEN, "zwc too short");
    let stamped_ino = u64::from_le_bytes(zwc_bytes[32..40].try_into().expect("ino bytes"));
    assert_eq!(
        stamped_ino, lib_ino,
        "zcompile -R <out.zwc> <src> must stamp real source inode instead of temp file"
    );

    let out = Command::new(OSH_BIN)
        .args([
            "zsh",
            "-fc",
            &format!("source '{}'; print -r -- $COMP_LOADED", lib.display()),
        ])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("source two-arg zwc");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "two-arg-ok\nyes\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");

    let oshbc_count = fs::read_dir(&cache_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "oshbc"))
        .count();
    assert_eq!(
        oshbc_count, 0,
        "fresh zcompile -R .zwc should hit streaming path without writing .oshbc"
    );
}
