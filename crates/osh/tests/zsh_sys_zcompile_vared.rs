//! Wave 3 Zsh integration tests: `syserror`, `sysseek`, ephemeral `zshaddhistory` return `2`,
//! `zcompile` (`-c`, `-a`, multi-file), and `vared` (`-h`, prompt `%`-expansion, arrays, EOF).

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::{HistFileTracker, Value};
use osh_sys::{FdIo, FsOps, MockWorld, OpenFlags, SeekWhence, UnixWorld};

fn get_var(sess: &ShellSession<MockWorld>, name: &str) -> Option<Value> {
    let sym = sess.state.core.interner.lookup(name.as_bytes())?;
    sess.state.core.scopes.get(sym)?.value.clone()
}

fn get_var_str(sess: &ShellSession<MockWorld>, name: &str) -> Option<String> {
    let val = get_var(sess, name)?;
    Some(String::from_utf8_lossy(val.to_scalar_bytes(b' ').as_bytes()).into_owned())
}

#[test]
fn syserror_resolves_names_numbers_errno_var_and_prefix() {
    let world = MockWorld::new();
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    let rc = sess.eval_source(
        br#"
zmodload zsh/system
syserror -e m_name ENOENT
syserror -p 'err: ' -e m_num 2
ERRNO=9
syserror -e m_var
syserror ENOENT
syserror NO_SUCH_ERR
bad_rc=$?
"#,
    );
    assert_eq!(rc, ExitStatus::SUCCESS);
    assert_eq!(
        get_var(&sess, "m_name"),
        Some(Value::Scalar(SmallBytes::from("No such file or directory")))
    );
    assert_eq!(
        get_var(&sess, "m_num"),
        Some(Value::Scalar(SmallBytes::from(
            "err: No such file or directory"
        )))
    );
    assert_eq!(
        get_var(&sess, "m_var"),
        Some(Value::Scalar(SmallBytes::from("Bad file descriptor")))
    );
    assert_eq!(get_var_str(&sess, "bad_rc").as_deref(), Some("1"));
    let stderr = String::from_utf8_lossy(sess.world.stderr_bytes());
    assert!(
        stderr.contains("No such file or directory\n"),
        "expected ENOENT text on stderr, got: {stderr:?}"
    );
}

#[test]
fn sysseek_supports_start_current_end_and_sets_errno_on_error() {
    let mut world = MockWorld::new();
    world.add_file("/seek.txt", b"0123456789abcdef".to_vec());
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    let rc = sess.eval_source(
        br#"
zmodload zsh/system
sysopen -r -u fd /seek.txt
sysseek -u $fd -w start 5
sysread -i $fd -s 4 s1
sysseek -u $fd -w current -2
sysread -i $fd -s 2 s2
sysseek -u $fd -w end -4
sysread -i $fd -s 4 s3
sysseek -u 999 0
rc_bad_fd=$?
err_bad_fd=$ERRNO
sysseek -u $fd -w start -1
rc_neg=$?
err_neg=$ERRNO
"#,
    );
    assert_eq!(rc, ExitStatus::SUCCESS);
    assert_eq!(
        get_var(&sess, "s1"),
        Some(Value::Scalar(SmallBytes::from("5678")))
    );
    assert_eq!(
        get_var(&sess, "s2"),
        Some(Value::Scalar(SmallBytes::from("78")))
    );
    assert_eq!(
        get_var(&sess, "s3"),
        Some(Value::Scalar(SmallBytes::from("cdef")))
    );
    assert_eq!(get_var_str(&sess, "rc_bad_fd").as_deref(), Some("1"));
    assert_eq!(get_var_str(&sess, "err_bad_fd").as_deref(), Some("9"));
    assert_eq!(get_var_str(&sess, "rc_neg").as_deref(), Some("1"));
    assert_eq!(get_var_str(&sess, "err_neg").as_deref(), Some("22"));

    // Verify `UnixWorld::seek_fd` on a real regular file.
    let pid = std::process::id();
    let path = format!("/tmp/osh-wave3-seek-{pid}.txt");
    std::fs::write(&path, b"abcdefghij").expect("write temp file");
    let mut uworld = UnixWorld::new();
    let nfb = NulFreeBytes::new(path.as_bytes()).expect("nfb");
    let fd = uworld.open_fd(&nfb, OpenFlags::READ_ONLY, 0).expect("open");
    assert_eq!(uworld.seek_fd(fd, 4, SeekWhence::Start).expect("start"), 4);
    assert_eq!(uworld.seek_fd(fd, -2, SeekWhence::Current).expect("cur"), 2);
    assert_eq!(uworld.seek_fd(fd, -3, SeekWhence::End).expect("end"), 7);
    let _ = uworld.close_fd(fd);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn ephemeral_zshaddhistory_excluded_under_inc_append_and_share_history() {
    for opt in ["INC_APPEND_HISTORY", "SHARE_HISTORY"] {
        let mut world = MockWorld::new();
        world.add_dir("/tmp");
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        world.set_stdin(b"echo first\recho SECRET\recho third\rexit 0\r");

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        let setup = format!(
            "HISTFILE=/tmp/eph.hist\nHISTSIZE=100\nSAVEHIST=100\nsetopt {opt}\n\
             zshaddhistory() {{ [[ $1 == *SECRET* ]] && return 2; return 0; }}\n"
        );
        assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
        assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);

        let mem: Vec<&str> = sess
            .state
            .session
            .history
            .entries()
            .iter()
            .filter_map(|e| e.command.as_str().ok())
            .collect();
        assert!(
            mem.contains(&"echo SECRET"),
            "{opt}: return 2 must stay in memory history, got {mem:?}"
        );
        let disk = String::from_utf8_lossy(
            sess.world
                .virtual_file("/tmp/eph.hist")
                .expect("histfile written"),
        )
        .into_owned();
        assert!(
            disk.contains("echo first") && disk.contains("echo third"),
            "{opt}: expected non-ephemeral entries on disk, got {disk:?}"
        );
        assert!(
            !disk.contains("SECRET"),
            "{opt}: ephemeral entry leaked into $HISTFILE: {disk:?}"
        );
    }

    let mut world = MockWorld::new();
    world.add_dir("/tmp");
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, false);
    sess.eval_source(
        b"HISTFILE=/tmp/eph_rw.hist\nHISTSIZE=100\nSAVEHIST=100\nsetopt NO_APPEND_HISTORY\n",
    );
    let mut tracker = HistFileTracker::default();
    let mut hist = osh_state::zsh_tables::HistoryStore::new();
    hist.push(1, SmallBytes::from("keep_one"));
    let eph = hist.push(2, SmallBytes::from("drop_secret"));
    hist.push(3, SmallBytes::from("keep_two"));
    tracker.mark_ephemeral(eph);
    tracker.on_exit(&sess.state.core, &mut hist, &mut sess.world);
    let rw_disk = String::from_utf8_lossy(
        sess.world
            .virtual_file("/tmp/eph_rw.hist")
            .expect("rewrite histfile"),
    )
    .into_owned();
    assert_eq!(rw_disk, "keep_one\nkeep_two\n");
}

#[test]
fn zcompile_supports_funcs_autoloads_and_multiple_files() {
    let mut world = MockWorld::new();
    world.add_dir("/zwc");
    world.add_dir("/zwc/fp");
    world.add_file("/zwc/fp/auto_fn", b"print auto_ok\n".to_vec());
    world.add_file("/zwc/a.zsh", b"print part_a\n".to_vec());
    world.add_file("/zwc/b.zsh", b"print part_b\n".to_vec());
    world.add_file("/zwc/single.zsh", b"print single_ok\n".to_vec());

    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    let rc = sess.eval_source(
        br#"
fpath=(/zwc/fp)
alpha() { print alpha_ok; }
beta() { print beta_ok; }
zcompile -c /zwc/funcs.zwc alpha beta
rc_c=$?
zcompile -t /zwc/funcs.zwc
rc_ct=$?
zcompile -c /zwc/bad.zwc does_not_exist
rc_cmiss=$?
autoload -Uz auto_fn
zcompile -a /zwc/auto.zwc auto_fn
rc_a=$?
zcompile -t /zwc/auto.zwc
rc_at=$?
zcompile /zwc/multi.zwc /zwc/a.zsh /zwc/b.zsh
rc_m=$?
zcompile -t /zwc/multi.zwc
rc_mt=$?
zcompile /zwc/single.zsh
rc_s=$?
zcompile -t /zwc/single.zsh.zwc
rc_st=$?
"#,
    );
    assert_eq!(rc, ExitStatus::SUCCESS);
    for (var, expected) in [
        ("rc_c", "0"),
        ("rc_ct", "0"),
        ("rc_cmiss", "1"),
        ("rc_a", "0"),
        ("rc_at", "0"),
        ("rc_m", "0"),
        ("rc_mt", "0"),
        ("rc_s", "0"),
        ("rc_st", "0"),
    ] {
        assert_eq!(
            get_var_str(&sess, var).as_deref(),
            Some(expected),
            "unexpected exit status for {var}"
        );
    }
    let dir_entries = sess
        .world
        .read_dir(&NulFreeBytes::new("/zwc").expect("dir"))
        .expect("read_dir");
    assert!(
        dir_entries
            .iter()
            .all(|e| !e.name.as_str().is_ok_and(|n| n.contains(".osh-zwc-tmp-"))),
        "temp file leaked in /zwc: {dir_entries:?}"
    );
}

#[test]
fn vared_supports_history_prompt_expansion_arrays_and_eof() {
    let mut world = MockWorld::new();
    world.set_stdin(b"hello world\n");
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    let rc = sess.eval_source(
        br#"
scalar=""
(exit 7)
vared -h -p 'RC=%?%% ' scalar
rc_scalar=$?
"#,
    );
    assert_eq!(rc, ExitStatus::SUCCESS);
    assert_eq!(get_var_str(&sess, "rc_scalar").as_deref(), Some("0"));
    assert_eq!(
        get_var(&sess, "scalar"),
        Some(Value::Scalar(SmallBytes::from("hello world")))
    );
    let stderr = String::from_utf8_lossy(sess.world.stderr_bytes());
    assert!(
        stderr.contains("RC=7% "),
        "expected expanded prompt on stderr, got: {stderr:?}"
    );
    assert!(
        sess.state
            .session
            .history
            .entries()
            .iter()
            .any(|e| e.command.as_bytes() == b"hello world"),
        "expected vared -h to push non-empty line to history"
    );

    // Array splitting and clean EOF leaving variable unchanged.
    let mut world2 = MockWorld::new();
    world2.set_stdin(b"one   two\tthree\n");
    let mut sess2 = ShellSession::new_fast(world2, DialectId::Zsh, true);
    assert_eq!(
        sess2.eval_source(
            br#"
arr=(old)
vared -h arr
rc_arr=$?
keep=untouched
vared keep
rc_eof=$?
"#,
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(get_var_str(&sess2, "rc_arr").as_deref(), Some("0"));
    assert_eq!(
        get_var(&sess2, "arr"),
        Some(Value::DenseArray(vec![
            SmallBytes::from("one"),
            SmallBytes::from("two"),
            SmallBytes::from("three"),
        ]))
    );
    assert_eq!(get_var_str(&sess2, "rc_eof").as_deref(), Some("1"));
    assert_eq!(
        get_var(&sess2, "keep"),
        Some(Value::Scalar(SmallBytes::from("untouched")))
    );
}

#[test]
fn zcompile_zwc_loads_uncalled_functions_lazily() {
    let dir = std::env::temp_dir().join(format!(
        "osh-lazy-zwc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let lib = dir.join("lib.zsh");
    let zwc = dir.join("lib.zsh.zwc");
    let top_out = dir.join("top.out");
    std::fs::write(
        &lib,
        format!(
            "echo top_ok > '{}'\nused_fn() {{ USED_OUT=ok; }}\nunused_fn() {{ UNUSED_OUT=lazy_ok; }}\n",
            top_out.display()
        ),
    )
    .expect("write lib.zsh");

    let mut sess = ShellSession::new_fast(osh_sys::UnixWorld::new(), DialectId::Zsh, false);
    sess.set_disk_cache_enabled(true);
    let compile_cmd = format!("zcompile -U '{}'", lib.display());
    assert_eq!(
        sess.eval_source(compile_cmd.as_bytes()),
        ExitStatus::SUCCESS
    );
    assert!(zwc.exists(), "expected lib.zsh.zwc");

    // Fresh session defines a caller alias, then sources lib.zsh (hitting lib.zsh.zwc lazily).
    // Upstream zsh ignores caller aliases when sourcing a fresh zcompile -U bundle.
    let mut sess2 = ShellSession::new_fast(osh_sys::UnixWorld::new(), DialectId::Zsh, false);
    sess2.set_disk_cache_enabled(true);
    assert_eq!(
        sess2.eval_source(b"alias echo='print CALLER_ALIAS'"),
        ExitStatus::SUCCESS
    );
    let src_cmd = format!("source '{}'", lib.display());
    assert_eq!(sess2.eval_source(src_cmd.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(
        std::fs::read_to_string(&top_out).expect("read top.out"),
        "top_ok\n",
        "zcompile -U .zwc must ignore caller aliases for direct commands"
    );
    let get_scalar = |s: &ShellSession<osh_sys::UnixWorld>, name: &str| {
        let sym = s.state.core.interner.lookup(name.as_bytes())?;
        s.state
            .core
            .scopes
            .get(sym)?
            .value
            .as_ref()
            .map(|v| String::from_utf8_lossy(v.to_scalar_bytes(b' ').as_bytes()).into_owned())
    };
    let used_sym = sess2.state.intern_str("used_fn");
    let unused_sym = sess2.state.intern_str("unused_fn");
    assert!(
        sess2
            .state
            .core
            .functions
            .get(used_sym)
            .expect("used_fn registered")
            .is_lazy_unloaded(),
        "uncalled used_fn from .zwc must remain lazy after source"
    );
    assert!(
        sess2
            .state
            .core
            .functions
            .get(unused_sym)
            .expect("unused_fn registered")
            .is_lazy_unloaded(),
        "uncalled unused_fn from .zwc must remain lazy after source"
    );

    assert_eq!(sess2.eval_source(b"used_fn"), ExitStatus::SUCCESS);
    assert_eq!(get_scalar(&sess2, "USED_OUT").as_deref(), Some("ok"));
    assert!(
        sess2
            .state
            .core
            .functions
            .get(unused_sym)
            .expect("unused_fn registered")
            .is_lazy_unloaded(),
        "calling used_fn must leave unused_fn lazy"
    );

    assert_eq!(sess2.eval_source(b"unused_fn"), ExitStatus::SUCCESS);
    assert_eq!(get_scalar(&sess2, "UNUSED_OUT").as_deref(), Some("lazy_ok"));
    assert!(
        !sess2
            .state
            .core
            .functions
            .get(unused_sym)
            .expect("unused_fn registered")
            .is_lazy_unloaded()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn large_zwc_uses_mmap_survives_unlink_and_atomic_recompile() {
    let dir = std::env::temp_dir().join(format!(
        "osh-zwc-mmap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let lib = dir.join("big.zsh");
    let zwc = dir.join("big.zsh.zwc");
    let mut body = String::from("big_used() { BIG_OUT=v1; }\nbig_lazy() { LAZY_OUT=ok; }\n");
    for i in 0..400 {
        body.push_str(&format!(
            "unused_pad_{i}() {{ local x={i}; print -r -- \"$x\"; }}\n"
        ));
    }
    assert!(body.len() > 20_000);
    std::fs::write(&lib, &body).expect("write big.zsh");

    let mut sess = ShellSession::new_fast(osh_sys::UnixWorld::new(), DialectId::Zsh, false);
    sess.set_disk_cache_enabled(true);
    let compile_cmd = format!("zcompile -U '{}'", lib.display());
    assert_eq!(
        sess.eval_source(compile_cmd.as_bytes()),
        ExitStatus::SUCCESS
    );
    assert!(std::fs::metadata(&zwc).expect("stat zwc").len() >= 16 * 1024);

    let mut sess2 = ShellSession::new_fast(osh_sys::UnixWorld::new(), DialectId::Zsh, false);
    sess2.set_disk_cache_enabled(true);
    let src_cmd = format!("source '{}'", lib.display());
    assert_eq!(sess2.eval_source(src_cmd.as_bytes()), ExitStatus::SUCCESS);
    // Unlink .zwc immediately after source: the lazy mmap must stay valid in memory.
    std::fs::remove_file(&zwc).expect("unlink zwc");
    let lazy_sym = sess2.state.intern_str("big_lazy");
    assert!(
        sess2
            .state
            .core
            .functions
            .get(lazy_sym)
            .expect("big_lazy registered")
            .is_lazy_unloaded()
    );
    assert_eq!(sess2.eval_source(b"big_lazy"), ExitStatus::SUCCESS);
    let sym = sess2
        .state
        .core
        .interner
        .lookup(b"LAZY_OUT")
        .expect("LAZY_OUT sym");
    let val = sess2
        .state
        .core
        .scopes
        .get(sym)
        .and_then(|e| e.value.as_ref())
        .map(|v| String::from_utf8_lossy(v.to_scalar_bytes(b' ').as_bytes()).into_owned());
    assert_eq!(val.as_deref(), Some("ok"));

    // Atomic recompile replaces the .zwc cleanly without leaving .tmp.* leftovers.
    assert_eq!(
        sess.eval_source(compile_cmd.as_bytes()),
        ExitStatus::SUCCESS
    );
    assert!(zwc.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty(), "unexpected tmp files: {leftovers:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn xdg_cache_home_uses_bytecode_dir_and_writes_cachedir_tag() {
    let dir = std::env::temp_dir().join(format!(
        "osh-xdg-bytecode-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let xdg = dir.join("xdg");
    let script = dir.join("init.zsh");
    std::fs::create_dir_all(&xdg).expect("create xdg dir");
    let mut src = String::from("echo ok\n");
    for i in 0..80 {
        src.push_str(&format!("# padding line {i:03} for bytecode disk cache\n"));
    }
    assert!(src.len() > 2048);
    std::fs::write(&script, &src).expect("write init.zsh");

    let bin = env!("CARGO_BIN_EXE_osh");
    let out = std::process::Command::new(bin)
        .args(["zsh", "-fc", &format!("source '{}'", script.display())])
        .env("XDG_CACHE_HOME", &xdg)
        .env_remove("OSH_CACHE_DIR")
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run osh");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cache_dir = xdg.join("osh").join("bytecode");
    assert!(cache_dir.is_dir(), "expected {}", cache_dir.display());
    assert!(
        !xdg.join("osh").join("bc-v1").exists(),
        "must not create legacy bc-v1 directory"
    );
    let tag = std::fs::read_to_string(cache_dir.join("CACHEDIR.TAG")).expect("read CACHEDIR.TAG");
    assert!(
        tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"),
        "unexpected CACHEDIR.TAG: {tag:?}"
    );
    // Pre-existing directory missing CACHEDIR.TAG also receives it on first write.
    std::fs::remove_file(cache_dir.join("CACHEDIR.TAG")).expect("remove tag");
    let script2 = dir.join("init2.zsh");
    std::fs::write(&script2, &src).expect("write init2.zsh");
    let out2 = std::process::Command::new(bin)
        .args(["zsh", "-fc", &format!("source '{}'", script2.display())])
        .env("XDG_CACHE_HOME", &xdg)
        .env_remove("OSH_CACHE_DIR")
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run osh on pre-existing dir");
    assert!(out2.status.success());
    assert!(
        cache_dir.join("CACHEDIR.TAG").is_file(),
        "expected CACHEDIR.TAG to be restored on write to pre-existing dir"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zcompile_zwc_deferred_source_preserves_lineno_functions_and_inline_if_func() {
    let dir = std::env::temp_dir().join(format!(
        "osh-zwc-deferred-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let lib = dir.join("script.zsh");
    let zwc = dir.join("script.zsh.zwc");
    let src = "\
TOP_MARK=loaded
if true; then
  inline_fn() {
    print -r -- \"inline:$LINENO\"
  }
fi
lazy_fn() {
  print -r -- \"lazy:$LINENO\"
}
";
    std::fs::write(&lib, src).expect("write script.zsh");

    let mut compiler = ShellSession::new_fast(osh_sys::UnixWorld::new(), DialectId::Zsh, false);
    compiler.set_disk_cache_enabled(true);
    assert_eq!(
        compiler.eval_source(format!("zcompile -U '{}'", lib.display()).as_bytes()),
        ExitStatus::SUCCESS
    );
    assert!(zwc.exists());

    // Source via deferred .zwc fast path: lazy_fn stays lazy until called.
    let mut sess = ShellSession::new_fast(osh_sys::UnixWorld::new(), DialectId::Zsh, false);
    sess.set_disk_cache_enabled(true);
    assert_eq!(
        sess.eval_source(format!("source '{}'", lib.display()).as_bytes()),
        ExitStatus::SUCCESS
    );
    let lazy_sym = sess.state.intern_str("lazy_fn");
    assert!(
        sess.state
            .core
            .functions
            .get(lazy_sym)
            .expect("lazy_fn registered")
            .is_lazy_unloaded()
    );
    let _ = std::fs::remove_dir_all(&dir);

    // Re-create to verify $LINENO, functions output, and copied-inode fallback end-to-end.
    let dir2 = std::env::temp_dir().join(format!(
        "osh-zwc-deferred-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir2).expect("create temp dir2");
    let lib2 = dir2.join("script.zsh");
    let zwc2 = dir2.join("script.zsh.zwc");
    let lib_copy = dir2.join("copy.zsh");
    let zwc_copy = dir2.join("copy.zsh.zwc");
    std::fs::write(&lib2, src).expect("write script.zsh");
    let bin = env!("CARGO_BIN_EXE_osh");
    let compile = std::process::Command::new(bin)
        .args(["zsh", "-fc", &format!("zcompile -U '{}'", lib2.display())])
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("compile zwc");
    assert!(compile.status.success());
    std::fs::copy(&lib2, &lib_copy).expect("copy script");
    std::fs::copy(&zwc2, &zwc_copy).expect("copy zwc");

    let run = std::process::Command::new(bin)
        .args([
            "zsh",
            "-fc",
            &format!(
                "source '{}'; print -r -- $TOP_MARK; inline_fn; lazy_fn; functions lazy_fn",
                lib2.display()
            ),
        ])
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run deferred zwc");
    assert!(
        run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.starts_with("loaded\ninline:1\nlazy:1\nlazy_fn () {"),
        "unexpected stdout: {stdout:?}"
    );
    assert!(stdout.contains("lazy:$LINENO"), "missing body: {stdout:?}");

    // Copied files have a different inode: deferred probe returns Stale and content_hash hits cleanly.
    let run_copy = std::process::Command::new(bin)
        .args([
            "zsh",
            "-fc",
            &format!(
                "source '{}'; print -r -- $TOP_MARK; inline_fn; lazy_fn",
                lib_copy.display()
            ),
        ])
        .env_remove("OSH_NO_CACHE")
        .output()
        .expect("run copied zwc");
    assert!(
        run_copy.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_copy.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_copy.stdout),
        "loaded\ninline:1\nlazy:1\n"
    );
    let _ = std::fs::remove_dir_all(&dir2);
}
