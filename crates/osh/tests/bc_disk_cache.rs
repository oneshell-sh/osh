//! End-to-end tests for the file-metadata-keyed `bc-v1` bytecode disk cache, 2-hit `eval`
//! admission, `$fpath` autoload caching, `zcompile` `.zwc` bundles, and bounded cache eviction.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus};
use osh_sys::UnixWorld;
use osh_vm::BYTECODE_CACHE_MAGIC;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("osh-bc-cache-{tag}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn count_oshbc_files(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "oshbc"))
        .count()
}

fn pad_to_cache_threshold(body: &str, target_len: usize) -> String {
    let mut s = String::with_capacity(target_len + 128);
    s.push_str(body);
    if !s.ends_with('\n') {
        s.push('\n');
    }
    let mut n = 0usize;
    while s.len() < target_len {
        s.push_str(&format!("# padding line {n:04} for bc-v1 threshold\n"));
        n += 1;
    }
    s
}

fn run_osh_script(
    script: &Path,
    cache_dir: &Path,
    extra_env: &[(&str, &str)],
) -> (i32, String, String) {
    let bin = env!("CARGO_BIN_EXE_osh");
    let mut cmd = Command::new(bin);
    cmd.arg("-f")
        .arg(script)
        .env("OSH_CACHE_DIR", cache_dir)
        .env_remove("OSH_NO_CACHE");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn osh");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn file_source_caches_bytecode_and_in_place_same_size_edit_invalidates_without_orphans() {
    let tmp = TempDir::new("source-inplace");
    let cache_dir = tmp.path.join("bc-v1");
    let script = tmp.path.join("app.zsh");

    // First version (> 2048 bytes) with function, arithmetic, and alias mid-file.
    let v1 = pad_to_cache_threshold(
        r#"
helper() {
    local x=$1
    (( x = x * 3 + 1 ))
    print -r -- "v1:$x:$LINENO"
}
alias say='print -r --'
say "alias-ok"
helper 7
"#,
        2400,
    );
    fs::write(&script, &v1).unwrap();

    let (c1, out1, err1) = run_osh_script(&script, &cache_dir, &[]);
    assert_eq!(c1, 0, "stderr: {err1}");
    assert_eq!(out1, "alias-ok\nv1:22:3\n");
    assert_eq!(count_oshbc_files(&cache_dir), 1);

    // Verify stored artifact has OSHB magic.
    let oshbc = fs::read_dir(&cache_dir)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "oshbc"))
        .unwrap()
        .path();
    let raw = fs::read(&oshbc).unwrap();
    assert_eq!(&raw[0..4], &BYTECODE_CACHE_MAGIC);

    // Second run hits warm bytecode cache with exact output & LINENO parity.
    let (c2, out2, err2) = run_osh_script(&script, &cache_dir, &[]);
    assert_eq!(c2, 0, "stderr: {err2}");
    assert_eq!(out2, out1);
    assert_eq!(count_oshbc_files(&cache_dir), 1);

    // Same-size in-place edit within <1ms (tests racy-mtime immunity + zero orphaned cache files!).
    let v2 = v1.replace("v1:$x:$LINENO", "v2:$x:$LINENO");
    assert_eq!(v1.len(), v2.len(), "test requires identical file size");
    fs::write(&script, &v2).unwrap();

    let (c3, out3, err3) = run_osh_script(&script, &cache_dir, &[]);
    assert_eq!(c3, 0, "stderr: {err3}");
    assert_eq!(out3, "alias-ok\nv2:22:3\n");
    assert_eq!(
        count_oshbc_files(&cache_dir),
        1,
        "in-place edit must overwrite the same .oshbc file, leaving zero orphans"
    );
}

#[test]
fn dynamic_eval_and_dash_c_never_pollute_disk_cache() {
    let tmp = TempDir::new("eval-exclusion");
    let cache_dir = tmp.path.join("bc-v1");
    let bin = env!("CARGO_BIN_EXE_osh");

    for run in 0..3 {
        let dynamic_payload = pad_to_cache_threshold(
            &format!("export __SESSION_TOKEN=tok_{run}_dynamic; print -r -- $__SESSION_TOKEN"),
            3000,
        );
        let cmd_str = format!("eval '{dynamic_payload}'");
        let out = Command::new(bin)
            .args(["-fc", &cmd_str])
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("spawn osh");
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("tok_{run}_dynamic\n")
        );
    }

    assert_eq!(
        count_oshbc_files(&cache_dir),
        0,
        "anonymous -c and dynamic eval strings must never create disk cache files"
    );
    let seen_path = cache_dir.join("eval_seen.bin");
    if seen_path.exists() {
        assert_eq!(
            fs::metadata(&seen_path).unwrap().len(),
            512,
            "eval_seen.bin must remain fixed at 512 bytes"
        );
    }
}

#[test]
fn static_eval_promotes_on_second_observation_and_hits_on_third() {
    let tmp = TempDir::new("eval-static-2hit");
    let cache_dir = tmp.path.join("bc-v1");
    let bin = env!("CARGO_BIN_EXE_osh");

    let static_payload = pad_to_cache_threshold(
        r#"
static_eval_fn() {
    local x=$1
    (( x = x * 5 + 2 ))
    print -r -- "static:$x:$LINENO"
}
static_eval_fn 6
"#,
        2400,
    );

    let run_eval = || {
        let out = Command::new(bin)
            .args(["-fc", "eval \"$OSH_STATIC_PAYLOAD\""])
            .env("OSH_STATIC_PAYLOAD", &static_payload)
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("spawn osh");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Run 1: first observation records fingerprint in eval_seen.bin with 0 .oshbc files.
    let out1 = run_eval();
    assert_eq!(out1, "static:32:3\n");
    assert_eq!(
        count_oshbc_files(&cache_dir),
        0,
        "1st observation of static eval must not write an .oshbc file"
    );
    let seen_meta = fs::metadata(cache_dir.join("eval_seen.bin")).expect("eval_seen.bin exists");
    assert_eq!(seen_meta.len(), 512);

    // Run 2: second observation promotes compiled bytecode into 1 .oshbc file with OSHB magic.
    let out2 = run_eval();
    assert_eq!(out2, out1);
    assert_eq!(
        count_oshbc_files(&cache_dir),
        1,
        "2nd observation of identical static eval must promote to 1 .oshbc file"
    );
    let oshbc = fs::read_dir(&cache_dir)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "oshbc"))
        .unwrap()
        .path();
    let raw = fs::read(&oshbc).unwrap();
    assert_eq!(&raw[0..4], &BYTECODE_CACHE_MAGIC);

    // Run 3: third observation hits cached .oshbc cleanly with identical output and still 1 file.
    let out3 = run_eval();
    assert_eq!(out3, out1);
    assert_eq!(
        count_oshbc_files(&cache_dir),
        1,
        "3rd observation must hit existing .oshbc without creating duplicates"
    );
}

#[test]
fn autoload_caches_fpath_file_in_bc_v1() {
    let tmp = TempDir::new("autoload");
    let cache_dir = tmp.path.join("bc-v1");
    let fpath_dir = tmp.path.join("funcs");
    fs::create_dir_all(&fpath_dir).unwrap();

    let fn_file = fpath_dir.join("big_auto_fn");
    let fn_body = pad_to_cache_threshold(
        r#"
local n=$1
(( n = n * 10 + 5 ))
print -r -- "auto:$n"
"#,
        2400,
    );
    fs::write(&fn_file, &fn_body).unwrap();

    let runner = tmp.path.join("run.zsh");
    fs::write(
        &runner,
        format!(
            "fpath=({} $fpath)\nautoload -Uz big_auto_fn\nbig_auto_fn 4\n",
            fpath_dir.display()
        ),
    )
    .unwrap();

    let (c1, out1, err1) = run_osh_script(&runner, &cache_dir, &[]);
    assert_eq!(c1, 0, "stderr: {err1}");
    assert_eq!(out1, "auto:45\n");
    assert_eq!(
        count_oshbc_files(&cache_dir),
        1,
        "autoloaded $fpath file >= 2KB should be cached in bc-v1"
    );

    let (c2, out2, err2) = run_osh_script(&runner, &cache_dir, &[]);
    assert_eq!(c2, 0, "stderr: {err2}");
    assert_eq!(out2, "auto:45\n");
    assert_eq!(count_oshbc_files(&cache_dir), 1);
}

#[test]
fn zcompile_writes_valid_zwc_and_source_loads_it_without_bc_v1() {
    let tmp = TempDir::new("zcompile");
    let cache_dir = tmp.path.join("bc-v1");
    let lib = tmp.path.join("lib.zsh");
    let zwc = tmp.path.join("lib.zsh.zwc");

    let src = pad_to_cache_threshold(
        r#"
zcomp_fn() {
    print -r -- "from-zwc:$1"
}
ZCOMP_LOADED=yes
"#,
        2400,
    );
    fs::write(&lib, &src).unwrap();

    let bin = env!("CARGO_BIN_EXE_osh");
    let compile_cmd = format!(
        "zcompile -U {lib}; zcompile -t {zwc} && print valid; zcompile -t {lib} || print not-zwc",
        lib = lib.display(),
        zwc = zwc.display()
    );
    let out = Command::new(bin)
        .args(["-fc", &compile_cmd])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("spawn osh");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "valid\nnot-zwc\n");
    assert!(zwc.exists());
    let raw_zwc = fs::read(&zwc).unwrap();
    assert_eq!(&raw_zwc[0..4], &BYTECODE_CACHE_MAGIC);

    // Sourcing lib.zsh now loads directly from lib.zsh.zwc without writing to bc-v1.
    let use_cmd = format!(
        "source {lib}; print -r -- $ZCOMP_LOADED; zcomp_fn 99",
        lib = lib.display()
    );
    let out2 = Command::new(bin)
        .args(["-fc", &use_cmd])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("spawn osh");
    assert!(out2.status.success());
    assert_eq!(String::from_utf8_lossy(&out2.stdout), "yes\nfrom-zwc:99\n");
    assert_eq!(
        count_oshbc_files(&cache_dir),
        0,
        "fresh .zwc sibling should satisfy source without writing to bc-v1"
    );
}

#[test]
fn bounded_eviction_caps_oshbc_file_count() {
    let tmp = TempDir::new("evict");
    let cache_dir = tmp.path.join("bc-v1");

    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, false);
    sess.set_disk_cache_dir(cache_dir.clone());
    sess.set_disk_cache_max_files(3);

    for i in 0..6 {
        let p = tmp.path.join(format!("mod_{i}.zsh"));
        let body = pad_to_cache_threshold(&format!("MOD_VAL={i}"), 2400);
        fs::write(&p, &body).unwrap();
        let st = sess.run_file(p.as_os_str().as_encoded_bytes());
        assert_eq!(st, ExitStatus::SUCCESS);
    }

    let kept = count_oshbc_files(&cache_dir);
    assert!(
        (1..=3).contains(&kept),
        "expected bounded cache <= 3 files, found {kept}"
    );
}
