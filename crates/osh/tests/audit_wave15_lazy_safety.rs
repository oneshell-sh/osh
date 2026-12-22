use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Interner, SourceId, Span};
use osh_hir::{
    AssignRhs, AssignScope, AssignTarget, Assignment, CodecError, HirUnit, LazyHirArchive,
    ParamExpand, SimpleCmd, Stmt, StmtId, WordExpr, WordPart, encode_lazy_hir_body_aligned,
};
use osh_sys::{MockWorld, UnixWorld};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn unique_tmp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("osh-w15-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn build_self_contained_assign_archive(
    var_name: &str,
    val_var_name: &str,
) -> (LazyHirArchive, StmtId) {
    let mut src_interner = Interner::new();
    let target_sym = src_interner.intern_str(var_name);
    let val_sym = src_interner.intern_str(val_var_name);
    let sp = Span::new(SourceId(0), 0, 1);
    let mut unit = HirUnit::new(DialectId::Zsh);
    let rhs_word = unit.alloc_word(
        WordExpr {
            parts: std::iter::once(WordPart::Param(Box::new(ParamExpand::named(val_sym))))
                .collect(),
            concat_override: None,
        },
        sp,
    );
    let root = unit.alloc_stmt(
        Stmt::Simple(SimpleCmd {
            assigns: vec![Assignment {
                scope: AssignScope::Default,
                target: AssignTarget::Var(target_sym),
                rhs: AssignRhs::Scalar(rhs_word),
                append: false,
            }],
            args: Default::default(),
            redirs: Default::default(),
        }),
        sp,
    );
    unit.set_root(root);

    let (encoded, _) = encode_lazy_hir_body_aligned(&unit, &src_interner);
    let len = encoded.len();
    let archive = LazyHirArchive::new(
        Arc::new(encoded),
        0,
        len,
        SourceId(0),
        DialectId::Zsh,
        [root],
        Vec::new().into(),
        None,
    )
    .expect("construct aligned lazy archive")
    .with_self_contained_symbols();
    (archive, root)
}

fn get_scalar<W: osh_sys::OsWorld>(sess: &ShellSession<W>, name: &str) -> Option<String> {
    let sym = sess.state.core.interner.lookup(name.as_bytes())?;
    sess.state
        .core
        .scopes
        .get(sym)?
        .value
        .as_ref()
        .map(|v| String::from_utf8_lossy(v.to_scalar_bytes(b' ').as_bytes()).into_owned())
}

#[test]
fn p1_1_try_get_without_interner_does_not_poison_oncelock() {
    let (archive, _) = build_self_contained_assign_archive("w15_direct_out", "w15_direct_in");
    assert!(archive.is_unloaded_self_contained());
    assert!(archive.try_loaded().is_none());

    assert_eq!(
        archive.try_get().unwrap_err(),
        CodecError::NeedsInterner,
        "internerless try_get() on self_contained_symbols archive must fail with NeedsInterner"
    );
    assert_eq!(
        archive.decode_now().unwrap_err(),
        CodecError::NeedsInterner,
        "internerless decode_now() on self_contained_symbols archive must fail with NeedsInterner"
    );
    assert!(
        archive.is_unloaded_self_contained(),
        "failed internerless try_get() must not poison OnceLock"
    );
    assert!(archive.try_loaded().is_none());

    let mut interner = Interner::new();
    let unit = archive
        .try_get_with_interner(&mut interner)
        .expect("subsequent try_get_with_interner() must succeed");
    assert!(archive.try_loaded().is_some());
    assert!(Arc::ptr_eq(unit, archive.try_loaded().expect("loaded")));
    assert!(interner.lookup(b"w15_direct_out").is_some());
    assert!(interner.lookup(b"w15_direct_in").is_some());
}

#[test]
fn p1_1_hot_jit_loop_and_func_jit_do_not_poison_cold_lazy_callee() {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let (archive, root) = build_self_contained_assign_archive("w15_jit_out", "w15_jit_in");
    let fn_sym = sess.state.intern_str("cold_lazy_fn");
    let sp = Span::new(SourceId(0), 0, 1);
    Arc::make_mut(&mut sess.state.core.functions).define_lazy_inline(
        fn_sym,
        DialectId::Zsh,
        archive,
        root,
        None,
        sp,
        None,
        0,
        false,
        false,
        None,
    );

    // Hot OSR loop (>= 32 iterations) with an untaken branch calling the cold lazy function.
    let loop_script = concat!(
        "integer i=0\n",
        "while (( i < 64 )); do\n",
        "  if (( 0 )); then cold_lazy_fn; fi\n",
        "  (( i += 1 ))\n",
        "done\n",
    );
    assert_eq!(
        sess.eval_source(loop_script.as_bytes()),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        sess.osr_compiled_count(),
        0,
        "OSR inliner must decline unloaded cold lazy callee rather than decoding without interner"
    );
    assert!(
        sess.state
            .core
            .functions
            .get(fn_sym)
            .expect("cold_lazy_fn present")
            .is_lazy_unloaded(),
        "OSR inliner must not decode or poison cold self-contained lazy callee"
    );
    assert_eq!(
        sess.eval_source(b"integer j=0\nwhile (( j < 64 )); do (( j += 1 )); done\n"),
        ExitStatus::SUCCESS
    );
    assert!(
        sess.osr_compiled_count() >= 1,
        "expected native OSR loop compilation for control loop"
    );

    // Hot Whole-Function JIT caller (>= 16 calls) also referencing the cold lazy callee.
    let caller_script = concat!(
        "hot_caller() { if (( $1 )); then cold_lazy_fn; fi; }\n",
        "integer k=0\n",
        "while (( k < 24 )); do hot_caller 0; (( k += 1 )); done\n",
    );
    assert_eq!(
        sess.eval_source(caller_script.as_bytes()),
        ExitStatus::SUCCESS
    );
    assert!(
        sess.state
            .core
            .functions
            .get(fn_sym)
            .expect("cold_lazy_fn present")
            .is_lazy_unloaded(),
        "func JIT must not decode or poison cold self-contained lazy callee"
    );

    // Calling the cold lazy callee afterwards must succeed with the right symbol bindings.
    assert_eq!(
        sess.eval_source(b"w15_jit_in=lazy_survived\ncold_lazy_fn\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_scalar(&sess, "w15_jit_out").as_deref(),
        Some("lazy_survived")
    );
    assert!(
        !sess
            .state
            .core
            .functions
            .get(fn_sym)
            .expect("cold_lazy_fn present")
            .is_lazy_unloaded()
    );
}

#[test]
fn p1_1_hot_jit_loop_with_real_zwc_cold_callee() {
    let dir = unique_tmp_dir("p1-zwc");
    let lib = dir.join("lib.zsh");
    std::fs::write(&lib, "cold_zwc_fn() { w15_zwc_out=\"zwc:$w15_zwc_in\"; }\n")
        .expect("write lib.zsh");

    let mut compiler = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, false);
    compiler.set_disk_cache_enabled(true);
    let compile_cmd = format!("zcompile -U '{}'", lib.display());
    assert_eq!(
        compiler.eval_source(compile_cmd.as_bytes()),
        ExitStatus::SUCCESS
    );

    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, false);
    sess.set_disk_cache_enabled(true);
    let src_cmd = format!("source '{}'", lib.display());
    assert_eq!(sess.eval_source(src_cmd.as_bytes()), ExitStatus::SUCCESS);
    let fn_sym = sess.state.intern_str("cold_zwc_fn");
    assert!(
        sess.state
            .core
            .functions
            .get(fn_sym)
            .expect("cold_zwc_fn registered")
            .is_lazy_unloaded()
    );

    let hot = concat!(
        "integer i=0\n",
        "while (( i < 64 )); do\n",
        "  if (( 0 )); then cold_zwc_fn; fi\n",
        "  (( i += 1 ))\n",
        "done\n",
    );
    assert_eq!(sess.eval_source(hot.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(
        sess.osr_compiled_count(),
        0,
        "OSR inliner must decline unloaded cold .zwc callee rather than decoding without interner"
    );
    assert!(
        sess.state
            .core
            .functions
            .get(fn_sym)
            .expect("cold_zwc_fn registered")
            .is_lazy_unloaded()
    );
    assert_eq!(
        sess.eval_source(b"integer j=0\nwhile (( j < 64 )); do (( j += 1 )); done\n"),
        ExitStatus::SUCCESS
    );
    assert!(sess.osr_compiled_count() >= 1);

    assert_eq!(
        sess.eval_source(b"w15_zwc_in=ok\ncold_zwc_fn\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(get_scalar(&sess, "w15_zwc_out").as_deref(), Some("zwc:ok"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p1_2_inproc_subshell_does_not_leak_child_symbols_into_parent_lazy_archive() {
    let dir = unique_tmp_dir("p2-subshell");
    let lib = dir.join("lib.zsh");
    std::fs::write(&lib, "lazy_fn() { w15_sub_out=\"ok:$w15_sub_secret\"; }\n")
        .expect("write lib.zsh");

    let mut compiler = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, false);
    compiler.set_disk_cache_enabled(true);
    let compile_cmd = format!("zcompile -U '{}'", lib.display());
    assert_eq!(
        compiler.eval_source(compile_cmd.as_bytes()),
        ExitStatus::SUCCESS
    );

    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, false);
    sess.set_disk_cache_enabled(true);
    let src_cmd = format!("source '{}'", lib.display());
    assert_eq!(sess.eval_source(src_cmd.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(
        sess.eval_source(b"zmodload zsh/parameter\n"),
        ExitStatus::SUCCESS
    );

    let fn_sym = sess.state.intern_str("lazy_fn");
    assert!(
        sess.state
            .core
            .functions
            .get(fn_sym)
            .expect("lazy_fn registered")
            .is_lazy_unloaded()
    );
    assert!(
        sess.state.core.interner.lookup(b"w15_sub_secret").is_none(),
        "secret symbol must not exist in parent interner before decode"
    );

    // Child subshells shift their own interner before decoding lazy_fn via whence & $functions.
    assert_eq!(
        sess.eval_source(b"( x=1; y=2; whence -f lazy_fn >/dev/null )\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        sess.eval_source(b"( z=3; w=4; : \"${functions[lazy_fn]}\" )\n"),
        ExitStatus::SUCCESS
    );

    assert!(
        sess.state
            .core
            .functions
            .get(fn_sym)
            .expect("lazy_fn registered")
            .is_lazy_unloaded(),
        "in-process subshell decode must not populate parent's OnceLock"
    );
    assert!(
        sess.state.core.interner.lookup(b"w15_sub_secret").is_none(),
        "in-process subshell must not leak symbols into parent interner"
    );

    // Deliberately shift parent's interner with unrelated symbols before invoking lazy_fn.
    assert_eq!(
        sess.eval_source(
            b"p_shift_a=1; p_shift_b=2; p_shift_c=3; w15_sub_secret=parent_val; lazy_fn\n"
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_scalar(&sess, "w15_sub_out").as_deref(),
        Some("ok:parent_val"),
        "parent must decode lazy_fn against its own interner without wrong-symbol aliasing"
    );

    // Also cover `FuncBody::Lazy(Arc<LazyHirArchive>)` (shared Arc handle).
    let (arc_archive, arc_root) =
        build_self_contained_assign_archive("w15_arc_out", "w15_arc_secret");
    let arc_sym = sess.state.intern_str("lazy_arc_fn");
    let sp = Span::new(SourceId(0), 0, 1);
    Arc::make_mut(&mut sess.state.core.functions).define_lazy(
        arc_sym,
        DialectId::Zsh,
        Arc::new(arc_archive),
        arc_root,
        None,
        sp,
        None,
        0,
        false,
        false,
        None,
    );
    assert_eq!(
        sess.eval_source(b"( s1=1; s2=2; whence -f lazy_arc_fn >/dev/null )\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        sess.eval_source(b"( s3=3; : \"${functions[lazy_arc_fn]}\" )\n"),
        ExitStatus::SUCCESS
    );
    assert!(
        sess.state
            .core
            .functions
            .get(arc_sym)
            .expect("lazy_arc_fn registered")
            .is_lazy_unloaded()
    );
    assert_eq!(
        sess.eval_source(b"p_s1=x; p_s2=y; w15_arc_secret=arc_ok; lazy_arc_fn\n"),
        ExitStatus::SUCCESS
    );
    assert_eq!(get_scalar(&sess, "w15_arc_out").as_deref(), Some("arc_ok"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p2_8_select_retries_on_eintr_and_dispatches_signal_trap() {
    let dir = unique_tmp_dir("p2-select-eintr");
    let ready = dir.join("ready");
    let script = format!(
        "trap 'print -r -- TRAP_USR1' USR1\n\
         print ready > '{}'\n\
         select item in alpha beta; do\n\
           print -r -- \"CHOSEN:$item\"\n\
           break\n\
         done\n",
        ready.display()
    );
    let mut child = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh");

    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ready.exists(), "child did not reach select prompt in time");
    std::thread::sleep(Duration::from_millis(50));

    let pid = child.id().to_string();
    let kill_rc = Command::new("kill")
        .args(["-USR1", &pid])
        .status()
        .expect("send SIGUSR1");
    assert!(kill_rc.success(), "kill -USR1 failed");
    std::thread::sleep(Duration::from_millis(80));

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"2\n");
        let _ = stdin.flush();
    }

    let out = child.wait_with_output().expect("wait for osh");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "select exited non-zero: status={:?} stdout={stdout:?} stderr={:?}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("TRAP_USR1"),
        "expected USR1 trap output during select, got {stdout:?}"
    );
    assert!(
        stdout.contains("CHOSEN:beta"),
        "select must not treat EINTR as EOF; expected CHOSEN:beta, got {stdout:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p1_2_zero_lazy_fork_logical_shares_func_table_arc() {
    let core = osh_state::CoreState::new(DialectId::Zsh, false);
    let child = core.fork_logical();
    assert!(
        Arc::ptr_eq(&core.functions, &child.functions),
        "fork_logical must share Arc<FuncTable> in O(1) when no self-contained lazy fns exist"
    );
}

#[test]
fn corrupt_lazy_function_format_and_export_report_error_without_empty_stub() {
    let dir = unique_tmp_dir("corrupt-lazy-diag");
    let zwc_path = dir.join("bad.zwc");
    let (bad_zsh, zsh_root) = build_self_contained_assign_archive("w15_bad_out", "w15_bad_in");
    let bad_zsh = bad_zsh.with_body_checksum(0xDEAD_BEEF_CAFE_BABE);

    let mut zsh = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    let fn_sym = zsh.state.intern_str("bad_fn");
    let sp = Span::new(SourceId(0), 0, 1);
    Arc::make_mut(&mut zsh.state.core.functions).define_lazy_inline(
        fn_sym,
        DialectId::Zsh,
        bad_zsh,
        zsh_root,
        None,
        sp,
        None,
        0,
        false,
        false,
        None,
    );

    let zcompile_cmd = format!("zcompile -c '{}' bad_fn", zwc_path.display());
    for cmd in [
        "functions bad_fn",
        "typeset -f bad_fn",
        "whence -f bad_fn",
        zcompile_cmd.as_str(),
    ] {
        let out_off = zsh.world.stdout_bytes().len();
        let err_off = zsh.world.stderr_bytes().len();
        assert_eq!(
            zsh.eval_source(cmd.as_bytes()),
            ExitStatus::FAILURE,
            "expected failure for `{cmd}`"
        );
        let stdout = String::from_utf8_lossy(&zsh.world.stdout_bytes()[out_off..]).into_owned();
        let stderr = String::from_utf8_lossy(&zsh.world.stderr_bytes()[err_off..]).into_owned();
        assert!(
            !stdout.contains("bad_fn ()"),
            "must not emit empty stub on stdout for `{cmd}`, got {stdout:?}"
        );
        assert!(
            stderr.contains("bad_fn") && stderr.contains("corrupt or invalid archived HIR payload"),
            "expected stderr diagnostic for `{cmd}`, got {stderr:?}"
        );
    }
    assert!(
        !zwc_path.exists(),
        "zcompile -c must abort without creating .zwc when lazy body fails to decode"
    );

    let (bad_bash, bash_root) = build_self_contained_assign_archive("w15_bbad_out", "w15_bbad_in");
    let bad_bash = bad_bash.with_body_checksum(0xDEAD_BEEF_CAFE_BABE);
    let mut bash = ShellSession::new_fast(MockWorld::new(), DialectId::Bash, false);
    let bfn_sym = bash.state.intern_str("bad_fn");
    Arc::make_mut(&mut bash.state.core.functions).define_lazy_inline(
        bfn_sym,
        DialectId::Bash,
        bad_bash,
        bash_root,
        None,
        sp,
        None,
        0,
        false,
        false,
        None,
    );

    for cmd in [
        "declare -f bad_fn",
        "declare -f",
        "type bad_fn",
        "export -f bad_fn",
        "declare -xf bad_fn",
    ] {
        let out_off = bash.world.stdout_bytes().len();
        let err_off = bash.world.stderr_bytes().len();
        assert_eq!(
            bash.eval_source(cmd.as_bytes()),
            ExitStatus::FAILURE,
            "expected failure for `{cmd}`"
        );
        let stdout = String::from_utf8_lossy(&bash.world.stdout_bytes()[out_off..]).into_owned();
        let stderr = String::from_utf8_lossy(&bash.world.stderr_bytes()[err_off..]).into_owned();
        assert!(
            !stdout.contains("bad_fn ()"),
            "must not emit empty stub on stdout for `{cmd}`, got {stdout:?}"
        );
        assert!(
            stderr.contains("bad_fn") && stderr.contains("corrupt or invalid archived HIR payload"),
            "expected stderr diagnostic for `{cmd}`, got {stderr:?}"
        );
    }
    assert!(
        !bash.state.core.scopes.is_exported_bash_func(bfn_sym),
        "failed export -f / declare -xf must not mark corrupt function exported"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
