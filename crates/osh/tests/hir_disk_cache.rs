#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_sys::MockWorld;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempCacheDir(PathBuf);

impl TempCacheDir {
    fn new(tag: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "osh-hir-cache-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp cache dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn cache_files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().is_some_and(|e| e == "oshc") {
                    out.push(p);
                }
            }
        }
        out.sort();
        out
    }
}

impl Drop for TempCacheDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pad_to_cacheable(script: &str) -> Vec<u8> {
    let mut out = String::from(script);
    while out.len() < 2400 {
        out.push_str("\n# padding comment to exceed the 2048-byte disk cache threshold\n");
    }
    out.into_bytes()
}

fn run_with_cache(
    cache_dir: Option<&Path>,
    script: &[u8],
    batch: bool,
    extra_env: &[(&str, &str)],
    pre_intern_noise: usize,
) -> (ExitStatus, Vec<u8>) {
    let pairs: Vec<(SmallBytes, SmallBytes)> = extra_env
        .iter()
        .map(|(k, v)| (SmallBytes::from(*k), SmallBytes::from(*v)))
        .collect();
    let mut sess = ShellSession::from_env_pairs(MockWorld::new(), DialectId::Zsh, false, &pairs);
    for i in 0..pre_intern_noise {
        sess.state.intern_str(&format!("noise_sym_{i}"));
    }
    if let Some(dir) = cache_dir {
        sess.set_disk_cache_dir(dir.to_path_buf());
    }
    let status = if batch {
        sess.eval_command_string(script)
    } else {
        sess.eval_source(script)
    };
    (status, sess.world.stdout_bytes().to_vec())
}

#[test]
fn cold_miss_writes_cache_and_warm_hit_matches_across_fresh_interner() {
    let dir = TempCacheDir::new("basic");
    let script = pad_to_cacheable(
        r#"
alias say='print -r --'
helper() {
    local x=$1
    typeset -A tbl=(k1 "v1_$x" k2 "v2_$x")
    print -r -- "$#tbl:${tbl[k1]}:${LINENO}"
}
say "start"
helper "ok"
(( sum = 0 ))
for i in 1 2 3 4; do
    (( sum += i ))
done
print -r -- "sum=$sum"
"#,
    );

    // Cold run writes exactly one .oshc file.
    let (st1, out1) = run_with_cache(Some(dir.path()), &script, false, &[], 0);
    assert_eq!(st1, ExitStatus::SUCCESS);
    let files = dir.cache_files();
    assert_eq!(files.len(), 1, "expected 1 cached .oshc artifact");
    let mtime1 = std::fs::metadata(&files[0]).unwrap().modified().unwrap();

    // Warm hit with shifted symbol table executes identically and does not create new files.
    let (st2, out2) = run_with_cache(Some(dir.path()), &script, false, &[], 37);
    assert_eq!(st2, ExitStatus::SUCCESS);
    assert_eq!(out1, out2);
    assert_eq!(dir.cache_files().len(), 1);
    let mtime2 = std::fs::metadata(&files[0]).unwrap().modified().unwrap();
    assert_eq!(mtime1, mtime2, "warm hit should not rewrite cache file");

    // Small script (< 2048 bytes) never writes a cache file.
    let small_dir = TempCacheDir::new("small");
    let (st_s, out_s) =
        run_with_cache(Some(small_dir.path()), b"print -r -- tiny\n", false, &[], 0);
    assert_eq!(st_s, ExitStatus::SUCCESS);
    assert_eq!(out_s, b"tiny\n");
    assert!(small_dir.cache_files().is_empty());
}

#[test]
fn content_change_and_conditional_midfile_alias_or_setopt_fallback_soundly() {
    let dir = TempCacheDir::new("fallback");
    // When FLAG=1, unit 1 defines alias `emit` and turns on `rc_quotes` mid-file!
    // When FLAG=0, unit 1 leaves defaults untouched.
    // Both runs share the exact same source AND initial parse state, so run 2 hits the cache
    // on unit 1 and MUST detect the mid-file alias/setopt mismatch on unit 2 and fall back!
    let script = pad_to_cacheable(
        r#"
if [[ "$FLAG" == 1 ]]; then
    alias emit='print -r -- ALIASED'
    setopt rc_quotes
fi
emit 'it''s'
"#,
    );
    let script_with_fn = {
        let mut s = String::from("emit() { print -r -- \"FUNC:$1\"; }\n");
        s.push_str(std::str::from_utf8(&script).unwrap());
        s.into_bytes()
    };

    // Baseline uncached results for FLAG=0 and FLAG=1.
    let (st_ref0, ref0) = run_with_cache(None, &script_with_fn, false, &[("FLAG", "0")], 0);
    let (st_ref1, ref1) = run_with_cache(None, &script_with_fn, false, &[("FLAG", "1")], 0);
    assert_eq!(st_ref0, ExitStatus::SUCCESS);
    assert_eq!(st_ref1, ExitStatus::SUCCESS);
    assert_ne!(ref0, ref1, "FLAG=0 and FLAG=1 must produce distinct output");

    // Cold run with FLAG=0 populates cache; warm run with FLAG=1 hits cache on unit 1..2,
    // detects alias+setopt mismatch on `emit 'it''s'`, and falls back to live parse!
    let (st0, out0) = run_with_cache(
        Some(dir.path()),
        &script_with_fn,
        false,
        &[("FLAG", "0")],
        0,
    );
    let (st1, out1) = run_with_cache(
        Some(dir.path()),
        &script_with_fn,
        false,
        &[("FLAG", "1")],
        11,
    );
    assert_eq!(st0, ExitStatus::SUCCESS);
    assert_eq!(st1, ExitStatus::SUCCESS);
    assert_eq!(out0, ref0);
    assert_eq!(out1, ref1);

    // Changing a single byte of script content produces a distinct cache key and output.
    let mut modified = script_with_fn.clone();
    modified.extend_from_slice(b"print -r -- modified\n");
    let (st_mod, out_mod) = run_with_cache(Some(dir.path()), &modified, false, &[("FLAG", "0")], 0);
    assert_eq!(st_mod, ExitStatus::SUCCESS);
    assert!(out_mod.ends_with(b"modified\n"));
    assert_eq!(dir.cache_files().len(), 2);
}

#[test]
fn corrupt_cache_file_falls_back_cleanly_and_batch_mode_caches() {
    let dir = TempCacheDir::new("corrupt");
    let script = pad_to_cacheable(
        r#"
fn_batch() { print -r -- "batch:$1"; }
fn_batch "hello"
"#,
    );

    // Cold batch run creates cache file.
    let (st1, out1) = run_with_cache(Some(dir.path()), &script, true, &[], 0);
    assert_eq!(st1, ExitStatus::SUCCESS);
    assert_eq!(out1, b"batch:hello\n");
    let files = dir.cache_files();
    assert_eq!(files.len(), 1);

    // Warm batch run succeeds identically.
    let (st2, out2) = run_with_cache(Some(dir.path()), &script, true, &[], 19);
    assert_eq!(st2, ExitStatus::SUCCESS);
    assert_eq!(out2, out1);

    // Corrupt the cache file with truncated/garbage bytes -> live fallback with zero errors.
    std::fs::write(&files[0], b"OSHC\x01\x00\x00\x00corrupted_payload").unwrap();
    let (st3, out3) = run_with_cache(Some(dir.path()), &script, true, &[], 5);
    assert_eq!(st3, ExitStatus::SUCCESS);
    assert_eq!(out3, out1);
}
