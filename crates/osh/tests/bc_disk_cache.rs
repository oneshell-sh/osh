//! End-to-end tests for the file-metadata-keyed `bc-v1` bytecode disk cache, 2-hit `eval`
//! admission, `$fpath` autoload caching, `zcompile` `.zwc` bundles, and bounded cache eviction.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus};
use osh_sys::UnixWorld;
use osh_vm::{
    BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BYTECODE_SCHEMA_HASH,
    verify_bytecode_bundle_header,
};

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
    cmd.args(["zsh", "-f"])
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
            .args(["zsh", "-fc", &cmd_str])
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
            .args(["zsh", "-fc", "eval \"$OSH_STATIC_PAYLOAD\""])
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
        .args(["zsh", "-fc", &compile_cmd])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("spawn osh");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "zwc file (read) for zsh-5.9.3\n{}\nvalid\nnot-zwc\n",
            lib.display()
        )
    );
    assert!(zwc.exists());
    let raw_zwc = fs::read(&zwc).unwrap();
    assert_eq!(&raw_zwc[0..4], &BYTECODE_CACHE_MAGIC);

    // Sourcing lib.zsh now loads directly from lib.zsh.zwc without writing to bc-v1.
    let use_cmd = format!(
        "source {lib}; print -r -- $ZCOMP_LOADED; zcomp_fn 99",
        lib = lib.display()
    );
    let out2 = Command::new(bin)
        .args(["zsh", "-fc", &use_cmd])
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

fn find_only_oshbc(dir: &Path) -> PathBuf {
    let entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "oshbc"))
        .collect();
    assert_eq!(entries.len(), 1, "expected exactly 1 .oshbc in {dir:?}");
    entries.into_iter().next().unwrap()
}

#[test]
fn stale_schema_and_corrupt_oshbc_fail_decode_cleanly_and_overwrite_atomically() {
    let tmp = TempDir::new("schema-regen");
    let cache_dir = tmp.path.join("bc-v1");
    let script = tmp.path.join("app.zsh");

    let valid_src = pad_to_cache_threshold(
        r#"
schema_fn() {
    local x=$1
    (( x = x * 4 + 3 ))
    print -r -- "schema-ok:$x"
}
schema_fn 9
"#,
        2400,
    );
    fs::write(&script, &valid_src).unwrap();

    // 1. Cold run populates a valid v3 OSHB artifact carrying BYTECODE_SCHEMA_HASH with 0700/0600 modes.
    let (c1, out1, err1) = run_osh_script(&script, &cache_dir, &[]);
    assert_eq!(c1, 0, "stderr: {err1}");
    assert_eq!(out1, "schema-ok:39\n");
    assert_eq!(
        fs::symlink_metadata(&cache_dir).unwrap().mode() & 0o777,
        0o700
    );
    let oshbc = find_only_oshbc(&cache_dir);
    assert_eq!(fs::symlink_metadata(&oshbc).unwrap().mode() & 0o777, 0o600);
    let raw = fs::read(&oshbc).unwrap();
    assert_eq!(&raw[0..4], &BYTECODE_CACHE_MAGIC);
    assert_eq!(&raw[4..8], &BYTECODE_CACHE_VERSION.to_le_bytes());
    assert_eq!(&raw[8..16], &BYTECODE_SCHEMA_HASH.to_le_bytes());
    assert!(verify_bytecode_bundle_header(&raw).is_ok());

    // 2. Mutate schema_hash in-place and run a syntax-invalid script so `store_recorded` cannot
    //    run: `load()` must fail decode cleanly WITHOUT unlinking on the read path (no unlink race).
    let mut bad_schema = raw.clone();
    bad_schema[8] ^= 0xFF;
    fs::write(&oshbc, &bad_schema).unwrap();
    let broken_src = pad_to_cache_threshold("if then\n", 2400);
    fs::write(&script, &broken_src).unwrap();

    let (c_bad, _, _) = run_osh_script(&script, &cache_dir, &[]);
    assert_ne!(c_bad, 0, "syntax-invalid script should fail");
    assert!(
        oshbc.exists(),
        "load() must not unlink .oshbc on the read path"
    );

    // 3. Restoring valid source atomically overwrites the stale-schema .oshbc with a fresh v3 bundle.
    fs::write(&script, &valid_src).unwrap();
    let (c_ok, out_ok, err_ok) = run_osh_script(&script, &cache_dir, &[]);
    assert_eq!(c_ok, 0, "stderr: {err_ok}");
    assert_eq!(out_ok, "schema-ok:39\n");
    let replaced = fs::read(&oshbc).unwrap();
    assert_eq!(&replaced[8..16], &BYTECODE_SCHEMA_HASH.to_le_bytes());
    assert!(verify_bytecode_bundle_header(&replaced).is_ok());

    // 4. Repeat on a large (>= 4 KiB) aligned-snapshot .oshbc file with stale schema hash, then
    //    confirm normal execution atomically overwrites it with a valid v3 artifact.
    let mut big_body = String::new();
    for i in 0..80 {
        big_body.push_str(&format!("fn_{i}() {{ print -r -- \"ok:{i}\"; }}\n"));
    }
    big_body.push_str("fn_79\n");
    let big_src = pad_to_cache_threshold(&big_body, 2400);
    let big_script = tmp.path.join("big.zsh");
    fs::write(&big_script, &big_src).unwrap();
    let big_cache_dir = tmp.path.join("bc-v1-big");

    let (cb1, ob1, eb1) = run_osh_script(&big_script, &big_cache_dir, &[]);
    assert_eq!(cb1, 0, "stderr: {eb1}");
    assert_eq!(ob1, "ok:79\n");
    let big_oshbc = find_only_oshbc(&big_cache_dir);
    let big_raw = fs::read(&big_oshbc).unwrap();
    assert!(
        big_raw.len() >= 4096,
        "expected >= 4 KiB .oshbc to exercise multi-page aligned snapshot path, got {} bytes",
        big_raw.len()
    );

    let mut big_bad_schema = big_raw.clone();
    big_bad_schema[8] ^= 0x42;
    fs::write(&big_oshbc, &big_bad_schema).unwrap();

    let (cb2, ob2, eb2) = run_osh_script(&big_script, &big_cache_dir, &[]);
    assert_eq!(cb2, 0, "stderr: {eb2}");
    assert_eq!(ob2, "ok:79\n");
    let regenerated = fs::read(&big_oshbc).unwrap();
    assert_eq!(&regenerated[8..16], &BYTECODE_SCHEMA_HASH.to_le_bytes());
    assert!(verify_bytecode_bundle_header(&regenerated).is_ok());

    // 5. Truncated / bad-magic .oshbc also fails decode cleanly and is atomically overwritten.
    fs::write(&oshbc, b"BAD!").unwrap();
    let (c_regen, out_regen, err_regen) = run_osh_script(&script, &cache_dir, &[]);
    assert_eq!(c_regen, 0, "stderr: {err_regen}");
    assert_eq!(out_regen, "schema-ok:39\n");
    let fresh = fs::read(&oshbc).unwrap();
    assert_eq!(&fresh[8..16], &BYTECODE_SCHEMA_HASH.to_le_bytes());
    assert!(verify_bytecode_bundle_header(&fresh).is_ok());
    assert_eq!(fs::symlink_metadata(&oshbc).unwrap().mode() & 0o777, 0o600);
}

#[test]
fn untrusted_cache_directory_permissions_and_symlinks_refuse_load_and_store() {
    let tmp = TempDir::new("trust-boundary");
    let script = tmp.path.join("app.zsh");
    let src = pad_to_cache_threshold("print -r -- trust-ok\n", 2400);
    fs::write(&script, &src).unwrap();

    // 1. Group-writable (0o770) and world-writable (0o777) cache directories refuse both store and load.
    for (name, mode) in [("group-writable", 0o770), ("world-writable", 0o777)] {
        let dir = tmp.path.join(name);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();

        let (code, out, err) = run_osh_script(&script, &dir, &[]);
        assert_eq!(code, 0, "{name} stderr: {err}");
        assert_eq!(out, "trust-ok\n");
        assert_eq!(
            count_oshbc_files(&dir),
            0,
            "{name} cache dir ({mode:#o}) must refuse storing .oshbc files"
        );
    }

    // 2. Populating a valid 0o700 cache dir and then relaxing it to 0o770 disables load & store.
    let relaxed_dir = tmp.path.join("relaxed");
    let (c0, out0, err0) = run_osh_script(&script, &relaxed_dir, &[]);
    assert_eq!(c0, 0, "stderr: {err0}");
    assert_eq!(out0, "trust-ok\n");
    let existing = find_only_oshbc(&relaxed_dir);
    // Corrupt existing .oshbc; if load/store were still active, the next run would overwrite it.
    fs::write(&existing, b"CORRUPT").unwrap();
    fs::set_permissions(&relaxed_dir, fs::Permissions::from_mode(0o770)).unwrap();

    let (c1, out1, err1) = run_osh_script(&script, &relaxed_dir, &[]);
    assert_eq!(c1, 0, "stderr: {err1}");
    assert_eq!(out1, "trust-ok\n");
    assert_eq!(
        fs::read(&existing).unwrap(),
        b"CORRUPT",
        "relaxed 0o770 cache dir must disable both load and store"
    );

    // 3. Symlink cache directory refuses both load and store even when target dir is 0o700.
    let real_target = tmp.path.join("real-target");
    fs::create_dir(&real_target).unwrap();
    fs::set_permissions(&real_target, fs::Permissions::from_mode(0o700)).unwrap();
    let link_dir = tmp.path.join("symlink-cache");
    symlink(&real_target, &link_dir).unwrap();

    let (cs, outs, errs) = run_osh_script(&script, &link_dir, &[]);
    assert_eq!(cs, 0, "stderr: {errs}");
    assert_eq!(outs, "trust-ok\n");
    assert_eq!(
        count_oshbc_files(&real_target),
        0,
        "symlink cache directory must refuse storing .oshbc files into target"
    );

    // 4. Symlink .oshbc inside a valid 0o700 dir is never followed on load and is atomically
    //    replaced by a real 0o600 regular file without modifying the symlink target.
    let valid_dir = tmp.path.join("valid-with-file-symlink");
    let (cv1, _, ev1) = run_osh_script(&script, &valid_dir, &[]);
    assert_eq!(cv1, 0, "stderr: {ev1}");
    let cached_path = find_only_oshbc(&valid_dir);
    let decoy = tmp.path.join("decoy.bin");
    fs::write(&decoy, b"DO-NOT-CLOBBER").unwrap();
    fs::remove_file(&cached_path).unwrap();
    symlink(&decoy, &cached_path).unwrap();

    let (cv2, outv2, ev2) = run_osh_script(&script, &valid_dir, &[]);
    assert_eq!(cv2, 0, "stderr: {ev2}");
    assert_eq!(outv2, "trust-ok\n");
    assert_eq!(fs::read(&decoy).unwrap(), b"DO-NOT-CLOBBER");
    let final_meta = fs::symlink_metadata(&cached_path).unwrap();
    assert!(final_meta.file_type().is_file());
    assert_eq!(final_meta.mode() & 0o777, 0o600);
}

#[test]
fn pinned_dirfd_survives_cache_directory_rename_and_symlink_swap() {
    let tmp = TempDir::new("dirfd-pin");
    let cache_dir = tmp.path.join("bc-v1");
    let moved_dir = tmp.path.join("bc-v1-moved");
    let decoy_dir = tmp.path.join("decoy-target");
    fs::create_dir(&decoy_dir).unwrap();
    fs::set_permissions(&decoy_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let script1 = tmp.path.join("first.zsh");
    let script2 = tmp.path.join("second.zsh");
    fs::write(&script1, pad_to_cache_threshold("PIN_A=1\n", 2400)).unwrap();
    fs::write(&script2, pad_to_cache_threshold("PIN_B=2\n", 2400)).unwrap();

    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, false);
    sess.set_disk_cache_dir(cache_dir.clone());

    // First run creates `cache_dir` (0o700), pins its `dirfd`, and writes `script1`'s `.oshbc`.
    assert_eq!(
        sess.run_file(script1.as_os_str().as_encoded_bytes()),
        ExitStatus::SUCCESS
    );
    assert_eq!(count_oshbc_files(&cache_dir), 1);

    // Rename the original cache directory away and swap a symlink to `decoy_dir` at the old path.
    fs::rename(&cache_dir, &moved_dir).unwrap();
    symlink(&decoy_dir, &cache_dir).unwrap();

    // Subsequent load and store in the same session remain pinned to `moved_dir`, never `decoy_dir`.
    assert_eq!(
        sess.run_file(script1.as_os_str().as_encoded_bytes()),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        sess.run_file(script2.as_os_str().as_encoded_bytes()),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        count_oshbc_files(&moved_dir),
        2,
        "pinned dirfd must continue writing to the original directory inode after path rename"
    );
    assert_eq!(
        count_oshbc_files(&decoy_dir),
        0,
        "swapped symlink at original cache path must never receive cache artifacts"
    );
}

#[test]
fn zcompile_t_manifest_flags_multifile_funcs_and_basename_matching() {
    let tmp = TempDir::new("zcompile-manifest");
    let cache_dir = tmp.path.join("bc-v1");
    let file_a = tmp.path.join("alpha.zsh");
    let file_b = tmp.path.join("beta.zsh");
    let multi_zwc = tmp.path.join("multi.zwc");
    let func_zwc = tmp.path.join("funcs.zwc");
    fs::write(&file_a, "ALPHA=1\n").unwrap();
    fs::write(&file_b, "BETA=2\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_osh");
    let cmd = format!(
        r#"
zcompile -M -U {a}
zcompile -t {a}.zwc
zcompile -R -U {a}
zcompile -t {a}.zwc
zcompile {multi} {a} {b}
zcompile -t {multi}
zcompile -t {multi} alpha.zsh beta.zsh && print multi-ok
zcompile -t {multi} alpha.zsh missing.zsh || print multi-missing
zcompile -t {multi} {a} || print multi-fullpath-rejected
f1() {{ print one; }}
f2() {{ print two; }}
zcompile -c {funcs} f1 f2
zcompile -t {funcs}
zcompile -t {funcs} f1 f2 && print funcs-ok
zcompile -t {funcs} f1 f3 || print funcs-missing
lines=("${{(@f)$(zcompile -t {a}.zwc)}}")
print -r -- "hdr:${{lines[1]}}|cnt:$(( ${{#lines}} - 1 ))"
"#,
        a = file_a.display(),
        b = file_b.display(),
        multi = multi_zwc.display(),
        funcs = func_zwc.display(),
    );
    let out = Command::new(bin)
        .args(["zsh", "-fc", &cmd])
        .env("OSH_CACHE_DIR", &cache_dir)
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("spawn osh");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = format!(
        "zwc file (mapped) for zsh-5.9.3\n{a}\n\
         zwc file (read) for zsh-5.9.3\n{a}\n\
         zwc file (read) for zsh-5.9.3\n{a}\n{b}\n\
         multi-ok\nmulti-missing\nmulti-fullpath-rejected\n\
         zwc file (read) for zsh-5.9.3\nf1\nf2\n\
         funcs-ok\nfuncs-missing\n\
         hdr:zwc file (read) for zsh-5.9.3|cnt:1\n",
        a = file_a.display(),
        b = file_b.display(),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn zcompile_t_allows_zrecompile_to_skip_warm_zwc() {
    let zrecompile_path = std::path::Path::new("/usr/share/zsh/functions/Misc/zrecompile");
    if !zrecompile_path.exists() {
        return;
    }
    let tmp = TempDir::new("zrecompile-skip");
    let cache_dir = tmp.path.join("bc-v1");
    let dump = tmp.path.join("zcompdump");
    let zwc = tmp.path.join("zcompdump.zwc");
    fs::write(&dump, "#compdef dummy\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_osh");
    let cmd = format!(
        "fpath=(/usr/share/zsh/functions/Misc $fpath); autoload -Uz zrecompile; zrecompile -q -p {d}",
        d = dump.display()
    );
    let run = || {
        Command::new(bin)
            .args(["zsh", "-fc", &cmd])
            .env("OSH_CACHE_DIR", &cache_dir)
            .env_remove("OSH_NO_CACHE")
            .output()
            .expect("spawn osh")
    };
    let out1 = run();
    assert!(
        out1.status.success(),
        "run1 stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let mtime1 = fs::metadata(&zwc).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let out2 = run();
    assert!(
        out2.status.success(),
        "run2 stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let mtime2 = fs::metadata(&zwc).unwrap().modified().unwrap();
    assert_eq!(
        mtime1, mtime2,
        "zrecompile should skip recompiling a fresh .zwc bundle"
    );
}
