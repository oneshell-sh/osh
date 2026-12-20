#[allow(dead_code, reason = "shared test harness helpers")]
mod common;

use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::Arc;

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, SmallBytes, SourceId, Span, Symbol};
use osh_hir::{
    HirUnit, LazyHirArchive, ListOp, Stmt, StmtId, SymbolRemapper, encode_hir_unit_aligned,
};
use osh_sys::{MockWorld, UnixWorld};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
const BASH_BIN: &str = if cfg!(target_os = "macos") {
    "/opt/homebrew/bin/bash"
} else {
    "/usr/bin/bash"
};

fn run_bash(script: &str) -> (Vec<u8>, i32) {
    let out = Command::new(BASH_BIN)
        .args(["--norc", "--noprofile", "-c", script])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run /usr/bin/bash");
    (out.stdout, out.status.code().unwrap_or(-1))
}

fn run_osh_bash(script: &str) -> (Vec<u8>, i32) {
    let out = Command::new(OSH_BIN)
        .args(["--dialect", "bash", "-c", script])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run osh --dialect bash");
    (out.stdout, out.status.code().unwrap_or(-1))
}

#[test]
fn finding1_write_only_histfile_not_truncated_by_first_precmd_fc_write() {
    let dir = std::env::temp_dir().join(format!("osh-w13-hist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let hist_path = dir.join("histfile");
    let seed = b"echo keep_me_1\necho keep_me_2\n";
    std::fs::write(&hist_path, seed).expect("seed histfile");
    // Write-only (0200): O_RDONLY fails with EACCES, while O_WRONLY|O_TRUNC would succeed and
    // erase the file if `fc -W` ignored `startup_read_failed`.
    std::fs::set_permissions(&hist_path, std::fs::Permissions::from_mode(0o200))
        .expect("chmod 0200");

    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, true);
    let setup = format!(
        "HISTFILE='{}'\nHISTSIZE=100\nSAVEHIST=0\nprecmd() {{\n  if (( ! _did )); then\n    _did=1\n    fc -W\n    FC_RC=$?\n  fi\n}}\n",
        hist_path.display()
    );
    assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);

    // Run the interactive ZLE loop with non-TTY EOF stdin: precmd runs before prompt #1 read_line
    // returns EOF, exercising the exact first-prompt `fc -W` path on a real UnixWorld.
    let _ = sess.run_interactive_zle();

    let fc_rc_sym = sess.state.intern_str("FC_RC");
    let fc_rc = sess
        .state
        .scopes
        .get(fc_rc_sym, sess.state.policy.scope_mode)
        .and_then(|s| s.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '));
    assert_eq!(
        fc_rc.as_ref().map(SmallBytes::as_bytes),
        Some(b"1".as_slice()),
        "fc -W must fail instead of truncating an unreadable HISTFILE"
    );

    // Restore read permission and confirm every original byte survived untouched.
    std::fs::set_permissions(&hist_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod 0600");
    let after = std::fs::read(&hist_path).expect("read histfile back");
    assert_eq!(
        after.as_slice(),
        seed,
        "write-only HISTFILE must not be truncated by first-prompt precmd fc -W"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn finding2_in_loop_funcnest_mutation_blocks_bypass_of_inlined_calls() {
    let script = concat!(
        "f() { (( acc += 1 )); }\n",
        "integer i=0 acc=0\n",
        "FUNCNEST=5\n",
        "while (( i < 200 )); do\n",
        "  if (( i == 40 )); then FUNCNEST=0; fi\n",
        "  f\n",
        "  (( i += 1 ))\n",
        "done\n",
        "print -r -- \"acc=$acc\"\n",
    );
    let (_, z_err, _) = common::run_cmd(common::ZSH_BIN, &["-fc", script]);
    let (o_out, o_err, o_rc) = common::run_cmd(OSH_BIN, &["-fc", script]);
    let (nojit_out, nojit_err, nojit_rc) = common::run_cmd(OSH_BIN, &["--no-jit", "-fc", script]);

    assert_eq!(o_out, b"acc=40\n", "f must not execute once FUNCNEST=0");
    assert_eq!(o_out, nojit_out, "JIT must match --no-jit stdout");
    assert_eq!(o_rc, nojit_rc, "JIT must match --no-jit rc");
    assert!(
        String::from_utf8_lossy(&o_err).contains("maximum nested function level reached")
            && String::from_utf8_lossy(&nojit_err)
                .contains("maximum nested function level reached")
            && String::from_utf8_lossy(&z_err).contains("maximum nested function level reached"),
        "all runs must hit FUNCNEST limit: osh={o_err:?} nojit={nojit_err:?} zsh={z_err:?}"
    );
}

#[test]
fn finding3_loop_backedge_does_not_leak_previous_body_status_into_inlined_bare_return() {
    let while_script = concat!(
        "f() { return; }\n",
        "g() { return 7; }\n",
        "integer i=0 hits=0\n",
        "while (( i < 200 )); do\n",
        "  f || (( hits += 1 ))\n",
        "  (( i += 1 ))\n",
        "  g\n",
        "done\n",
        "print -r -- \"$hits|$?\"\n",
    );
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    assert_eq!(
        sess.eval_source(while_script.as_bytes()),
        ExitStatus::SUCCESS
    );
    assert!(
        sess.osr_compiled_count() >= 1,
        "expected native OSR compilation for while loop with inlined bare return"
    );
    assert_eq!(sess.world.stdout_bytes(), b"0|7\n");

    let (z_out, _, z_rc) = common::run_cmd(common::ZSH_BIN, &["-fc", while_script]);
    let (o_out, _, o_rc) = common::run_cmd(OSH_BIN, &["-fc", while_script]);
    let (n_out, _, n_rc) = common::run_cmd(OSH_BIN, &["--no-jit", "-fc", while_script]);
    assert_eq!((o_out, o_rc), (z_out, z_rc));
    assert_eq!(n_out, b"0|7\n");
    assert_eq!(n_rc, 0);

    // Also verify `until` (body entry sees status 1 from failed condition) and `for ((;;))`
    // (body entry sees previous body status 7 after iter 1) match Zsh 5.9.2 with JIT on & off.
    let until_cfor_script = concat!(
        "f() { return; }\n",
        "g() { return 7; }\n",
        "integer i=0 uhits=0\n",
        "until (( i >= 60 )); do\n",
        "  f || (( uhits += 1 ))\n",
        "  (( i += 1 ))\n",
        "  g\n",
        "done\n",
        "print -r -- \"until:$uhits|$?\"\n",
        "integer chits=0\n",
        "for (( j=0; j<60; j++ )); do\n",
        "  f || (( chits += 1 ))\n",
        "  g\n",
        "done\n",
        "print -r -- \"cfor:$chits|$?\"\n",
    );
    let (z_out2, _, z_rc2) = common::run_cmd(common::ZSH_BIN, &["-fc", until_cfor_script]);
    let (o_out2, _, o_rc2) = common::run_cmd(OSH_BIN, &["-fc", until_cfor_script]);
    let (n_out2, _, n_rc2) = common::run_cmd(OSH_BIN, &["--no-jit", "-fc", until_cfor_script]);
    assert_eq!((o_out2, o_rc2), (z_out2.clone(), z_rc2));
    assert_eq!((n_out2, n_rc2), (z_out2, z_rc2));
}

#[test]
fn finding4_functions_assoc_expansion_propagates_deferred_lazy_hir_verify_error() {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);

    // Build a HirUnit that passes rkyv::access + root/dialect header validation, but fails
    // deferred `verify_hir()` because its root statement references an out-of-bounds `StmtId(99)`.
    let mut bad_unit = HirUnit::new(DialectId::Zsh);
    let sp = Span::new(SourceId(0), 0, 0);
    let root = bad_unit.alloc_stmt(
        Stmt::List {
            first: StmtId(0),
            op: ListOp::Seq,
            second: StmtId(99),
        },
        sp,
    );
    bad_unit.set_root(root);

    let (aligned, _has_source) = encode_hir_unit_aligned(&bad_unit, &mut SymbolRemapper::new());
    let len = aligned.len();
    let sym_map: Arc<[Symbol]> = Arc::from(Vec::<Symbol>::new());
    let archive = LazyHirArchive::new(
        Arc::new(aligned),
        0,
        len,
        SourceId(0),
        DialectId::Zsh,
        [root],
        sym_map,
        None,
    )
    .expect("construct aligned lazy archive");
    assert!(
        archive.validate_archived_header().is_ok(),
        "header validation succeeds before deferred verify_hir()"
    );
    assert!(
        archive.try_get().is_err(),
        "deferred try_get() must fail verify_hir() on OOB StmtId(99)"
    );

    let bad_sym = sess.state.intern_str("bad_lazy_fn");
    Arc::make_mut(&mut sess.state.functions).define_lazy(
        bad_sym,
        DialectId::Zsh,
        Arc::new(archive),
        root,
        None,
        sp,
        None,
        0,
        false,
        false,
        None,
    );

    // Enable `zsh/parameter` (`functions` special associative array).
    assert_eq!(
        sess.eval_source(b"zmodload zsh/parameter\n"),
        ExitStatus::SUCCESS
    );

    // Keyed `$functions[bad_lazy_fn]` must fail instead of returning an empty body.
    let rc_key = sess.eval_source(b"print -r -- \"VAL=${functions[bad_lazy_fn]}\"\n");
    assert_ne!(
        rc_key,
        ExitStatus::SUCCESS,
        "keyed $functions[bad_lazy_fn] must propagate lazy verify error"
    );
    assert!(
        String::from_utf8_lossy(sess.world.stderr_bytes())
            .contains("corrupt lazy function bytecode"),
        "stderr should report corrupt lazy function bytecode, got {:?}",
        String::from_utf8_lossy(sess.world.stderr_bytes())
    );

    // Whole-table `${(kv)functions}` must also propagate the error.
    let rc_all = sess.eval_source(b"print -r -- \"${(kv)functions}\"\n");
    assert_ne!(
        rc_all,
        ExitStatus::SUCCESS,
        "whole-table $functions expansion must propagate lazy verify error"
    );
}

#[test]
fn finding5_mapfile_and_readarray_preserve_target_on_invalid_fd() {
    let cases = [
        "a=(old1 old2); mapfile -u 99 a 2>/dev/null; echo \"rc=$? a=${a[*]}\"",
        "a=(old1 old2); readarray -u 99 a 2>/dev/null; echo \"rc=$? a=${a[*]}\"",
        "a=(old1 old2); mapfile -n 0 -u 99 a 2>/dev/null; echo \"rc=$? a=${a[*]}\"",
        "a=(old1 old2); mapfile a </dev/null; echo \"rc=$? len=${#a[@]}\"",
        "a=(old1 old2); mapfile -n 0 a </dev/null; echo \"rc=$? len=${#a[@]}\"",
    ];
    for script in cases {
        let (b_out, b_rc) = run_bash(script);
        let (o_out, o_rc) = run_osh_bash(script);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "mismatch for `{script}`:\n  osh=({o_rc}, {:?})\n  bash=({b_rc}, {:?})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }
}

#[test]
fn finding_hist_identity_blocks_aliases_links_and_histfile_switch_until_read_succeeds() {
    let dir = std::env::temp_dir().join(format!("osh-w14-hist-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let hist_a = dir.join("hist_a");
    let hist_b = dir.join("hist_b");
    let hist_dot = dir.join(".").join("hist_a");
    let hist_sym = dir.join("hist_sym");
    let hist_hard = dir.join("hist_hard");
    let seed = b"echo important_history_1\necho important_history_2\n";
    std::fs::write(&hist_a, seed).expect("seed hist_a");
    std::os::unix::fs::symlink(&hist_a, &hist_sym).expect("symlink hist_sym");
    std::fs::hard_link(&hist_a, &hist_hard).expect("hardlink hist_hard");
    std::fs::set_permissions(&hist_a, std::fs::Permissions::from_mode(0o200)).expect("chmod 0200");

    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, true);
    let setup = format!(
        "HISTFILE='{a}'\nHISTSIZE=100\nSAVEHIST=0\nprecmd() {{\n  if (( ! _did )); then\n    _did=1\n    fc -l >/dev/null 2>&1\n    fc -W '{dot}' 2>/dev/null; RC_DOT=$?\n    fc -W '{sym}' 2>/dev/null; RC_SYM=$?\n    fc -W '{hard}' 2>/dev/null; RC_HARD=$?\n    HISTFILE='{b}'\n    fc -l >/dev/null 2>&1\n    fc -W '{a}' 2>/dev/null; RC_AFTER_SWITCH=$?\n    fc -W '{dot}' 2>/dev/null; RC_AFTER_SWITCH_DOT=$?\n  fi\n}}\n",
        a = hist_a.display(),
        b = hist_b.display(),
        dot = hist_dot.display(),
        sym = hist_sym.display(),
        hard = hist_hard.display(),
    );
    assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
    let _ = sess.run_interactive_zle();

    for var in [
        "RC_DOT",
        "RC_SYM",
        "RC_HARD",
        "RC_AFTER_SWITCH",
        "RC_AFTER_SWITCH_DOT",
    ] {
        let sym = sess.state.intern_str(var);
        let val = sess
            .state
            .scopes
            .get(sym, sess.state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' '));
        assert_eq!(
            val.as_ref().map(SmallBytes::as_bytes),
            Some(b"1".as_slice()),
            "{var} must fail instead of truncating protected hist_a"
        );
    }

    // Restore read permission, confirm original bytes survived every alias/link/switch attack,
    // then verify explicit `fc -R` clears protection so subsequent `fc -W` succeeds.
    std::fs::set_permissions(&hist_a, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    assert_eq!(std::fs::read(&hist_a).expect("read hist_a"), seed);

    let recover = format!("fc -R '{a}' && fc -W '{a}'\n", a = hist_a.display(),);
    assert_eq!(sess.eval_source(recover.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(std::fs::read(&hist_a).expect("read recovered hist_a"), seed);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn finding_cfor_first_entry_and_subsequent_status_parity_across_bash_and_zsh() {
    let script = concat!(
        "false; for ((;;)); do echo \"c1:$?\"; break; done\n",
        "false; for (( i=0; i<1; i++ )); do echo \"c2:$?\"; done\n",
        "false; for (( ; 1; )); do echo \"c3:$?\"; break; done\n",
        "false; for (( i=0; i<0; i++ )); do echo x; done; echo \"c4:$?\"\n",
        "for (( i=0; i<2; i++ )); do echo \"c5:$?\"; (exit 7); done; echo \"c5end:$?\"\n",
    );

    let (b_out, b_rc) = run_bash(script);
    let (ob_out, ob_rc) = run_osh_bash(script);
    assert_eq!(
        (ob_out, ob_rc),
        (b_out, b_rc),
        "osh --dialect bash CFor must match /usr/bin/bash"
    );

    let (z_out, _, z_rc) = common::run_cmd(common::ZSH_BIN, &["-fc", script]);
    let (oz_out, _, oz_rc) = common::run_cmd(OSH_BIN, &["-fc", script]);
    let (oz_nojit_out, _, oz_nojit_rc) = common::run_cmd(OSH_BIN, &["--no-jit", "-fc", script]);
    assert_eq!(
        (oz_out, oz_rc),
        (z_out.clone(), z_rc),
        "osh zsh CFor must match /usr/bin/zsh"
    );
    assert_eq!(
        (oz_nojit_out, oz_nojit_rc),
        (z_out, z_rc),
        "osh --no-jit zsh CFor must match /usr/bin/zsh"
    );
}

#[test]
fn finding_mapfile_readonly_destination_preserves_entire_stdin_stream() {
    let cases = [
        "readonly -a a=(old); mapfile a 2>/dev/null; rc=$?; read -r x; echo \"ro:$rc:${a[*]}:$x\"",
        "readonly -a tgt=(old); declare -n ref=tgt; mapfile ref 2>/dev/null; rc=$?; read -r x; echo \"roref:$rc:${tgt[*]}:$x\"",
    ];
    for script in cases {
        let bash_out = Command::new(BASH_BIN)
            .args(["--norc", "--noprofile", "-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(b"hello\n");
                }
                child.wait_with_output()
            })
            .expect("run bash piped mapfile");
        let osh_out = Command::new(OSH_BIN)
            .args(["--dialect", "bash", "-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(b"hello\n");
                }
                child.wait_with_output()
            })
            .expect("run osh piped mapfile");
        assert_eq!(
            (osh_out.stdout.clone(), osh_out.status.code()),
            (bash_out.stdout.clone(), bash_out.status.code()),
            "piped readonly mapfile mismatch for `{script}`:\n  osh={:?}\n  bash={:?}",
            String::from_utf8_lossy(&osh_out.stdout),
            String::from_utf8_lossy(&bash_out.stdout),
        );
    }
}

#[test]
fn wave15_bash_declare_readonly_array_single_eval_scope_and_redirs() {
    let cases = [
        "i=0; declare -ra a=(foo) b=$((++i)); echo \"$i:${a[0]}:$b\"",
        "declare -ra c=(bar) d=\"${c[0]}\"; echo \"${c[0]}:$d\"",
        "declare -a c=(bar) d=\"${c[0]}\"; echo \"${c[0]}:$d\"",
        "i=0; X=$((++i)) declare -ra a=(foo) b=$((++i)); echo \"$i:${a[0]}:$b\"",
        "f() { readonly a=(inner); }; f; echo \"global_ro:${a[0]}\"",
        "f() { declare -r b=(inner); }; f; echo \"local_decl:${b[0]-unset}\"",
        "declare -ra -- e=(ok) f=2; echo \"${e[0]}:$f\"",
        "declare -ra g=(baz) >/nonexistent_dir_osh_w15/x 2>/dev/null; rc=$?; g=mutable; echo \"redir:$rc:$g\"",
    ];
    for script in cases {
        let (b_out, b_rc) = run_bash(script);
        let (o_out, o_rc) = run_osh_bash(script);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash declare/readonly array mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }
}

#[test]
fn wave15_histfile_hardlink_fc_read_clears_original_path_and_no_append_exit() {
    let dir = std::env::temp_dir().join(format!("osh-w15-hardlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let hist_a = dir.join("hist_a");
    let hist_b = dir.join("hist_b");
    std::fs::write(&hist_a, b"echo seed_entry\n").expect("seed hist_a");
    std::fs::hard_link(&hist_a, &hist_b).expect("hardlink hist_b -> hist_a");
    std::fs::set_permissions(&hist_a, std::fs::Permissions::from_mode(0o200))
        .expect("chmod 0200 hist_a");

    // Drive the real interactive ZLE loop (`UnixWorld`, non-TTY EOF stdin -> runs `precmd` then
    // exits via `hist_tracker.on_exit`):
    // 1. `fc -W` triggers deferred startup load on write-only `hist_a` (0200) -> protects
    //    `(dev, ino)` and sets `startup_read_failed = true` without polluting path-only fallback.
    // 2. `chmod 0600` + `fc -R hist_b` (hardlink to same inode) recovers & clears both inode
    //    protection and `startup_read_failed`.
    // 3. `fc -W hist_a` (original path) must now succeed (rc=0).
    // 4. `print -s` adds a new session history entry; exiting under `NO_APPEND_HISTORY` must
    //    persist it to `hist_a`.
    let mut sess = ShellSession::new_fast(UnixWorld::new(), DialectId::Zsh, true);
    let setup = format!(
        "HISTFILE='{a}'\n\
         HISTSIZE=100\n\
         SAVEHIST=100\n\
         setopt NO_APPEND_HISTORY\n\
         precmd() {{\n\
           if (( ! _did )); then\n\
             _did=1\n\
             fc -W 2>/dev/null\n\
             PRE_RC=$?\n\
             print -s 'echo local_before_recovery'\n\
             /bin/chmod 0600 '{a}'\n\
             fc -R '{b}'\n\
             READ_RC=$?\n\
             fc -W '{a}'\n\
             WRITE_RC=$?\n\
             print -s 'echo recovered_exit_entry'\n\
           fi\n\
         }}\n",
        a = hist_a.display(),
        b = hist_b.display(),
    );
    assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
    let _ = sess.run_interactive_zle();

    let get_var = |sess: &mut ShellSession<UnixWorld>, name: &str| {
        let sym = sess.state.intern_str(name);
        sess.state
            .scopes
            .get(sym, sess.state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' ').as_bytes().to_vec())
    };
    assert_eq!(
        get_var(&mut sess, "PRE_RC").as_deref(),
        Some(b"1".as_slice()),
        "fc -W before hardlink recovery must fail"
    );
    assert_eq!(
        get_var(&mut sess, "READ_RC").as_deref(),
        Some(b"0".as_slice()),
        "fc -R via hardlink must succeed after chmod 0600"
    );
    assert_eq!(
        get_var(&mut sess, "WRITE_RC").as_deref(),
        Some(b"0".as_slice()),
        "fc -W via original path must succeed after hardlink fc -R cleared inode protection"
    );

    let after = std::fs::read_to_string(&hist_a).expect("read hist_a after exit");
    assert!(
        after.contains("echo recovered_exit_entry"),
        "NO_APPEND_HISTORY exit must persist new history after hardlink fc -R recovery; got:\n{after}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wave15_mapfile_assoc_array_target_preserves_entire_stdin_stream() {
    let cases = [
        "declare -A a=([k]=old); mapfile a 2>/dev/null; rc=$?; read -r x; echo \"assoc:$rc:${a[k]}:$x\"",
        "declare -A a=([k]=old); declare -n ref=a; mapfile ref 2>/dev/null; rc=$?; read -r x; echo \"assocref:$rc:${a[k]}:$x\"",
        "declare -A empty; mapfile empty 2>/dev/null; rc=$?; read -r x; echo \"emptyassoc:$rc:$x\"",
    ];
    for script in cases {
        let run_piped = |bin: &str, args: &[&str]| {
            Command::new(bin)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(b"hello\n");
                    }
                    child.wait_with_output()
                })
                .expect("run piped mapfile assoc test")
        };
        let bash_out = run_piped(BASH_BIN, &["--norc", "--noprofile", "-c", script]);
        let osh_out = run_piped(OSH_BIN, &["--dialect", "bash", "-c", script]);
        assert_eq!(
            (osh_out.stdout.clone(), osh_out.status.code()),
            (bash_out.stdout.clone(), bash_out.status.code()),
            "piped assoc mapfile mismatch for `{script}`:\n  osh={:?}\n  bash={:?}",
            String::from_utf8_lossy(&osh_out.stdout),
            String::from_utf8_lossy(&bash_out.stdout),
        );
    }
}

#[test]
fn wave16_push_redirs_failure_honors_errexit_err_trap_and_suppression() {
    let cases = [
        "set -e; declare -ra a=(x) </nonexistent_osh_w16 2>/dev/null; echo continued",
        "set -e; { echo hi; } >/nonexistent_osh_w16/x 2>/dev/null; echo continued",
        "trap 'echo err_hit:$?' ERR; { echo hi; } >/nonexistent_osh_w16/x 2>/dev/null; echo after:$?",
        "set -e; if { echo hi; } >/nonexistent_osh_w16/x 2>/dev/null; then echo then; else echo else:$?; fi; echo ok",
        "set -e; { echo hi; } >/nonexistent_osh_w16/x 2>/dev/null || echo recovered:$?",
        "{ echo hi; } >/nonexistent_osh_w16/x 2>/dev/null; echo ordinary:$?",
    ];
    for script in cases {
        let (b_out, b_rc) = run_bash(script);
        let (o_out, o_rc) = run_osh_bash(script);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash PushRedirs err handling mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }

    // Also verify Zsh dialect (`setopt ERR_EXIT` + `ZERR` trap + suppressed `if`/`||`).
    let zsh_cases = [
        "setopt ERR_EXIT; { echo hi; } >/nonexistent_osh_w16/x 2>/dev/null; echo continued",
        "trap 'echo zerr:$?' ZERR; { echo hi; } >/nonexistent_osh_w16/x 2>/dev/null; echo after:$?",
        "setopt ERR_EXIT; { echo hi; } >/nonexistent_osh_w16/x 2>/dev/null || echo recovered:$?",
    ];
    for script in zsh_cases {
        let (z_out, _, z_rc) = common::run_cmd(common::ZSH_BIN, &["-fc", script]);
        let (oz_out, _, oz_rc) = common::run_cmd(OSH_BIN, &["-fc", script]);
        assert_eq!(
            (oz_out.clone(), oz_rc),
            (z_out.clone(), z_rc),
            "zsh PushRedirs err handling mismatch for `{script}`:\n  osh={:?} ({oz_rc})\n  zsh={:?} ({z_rc})",
            String::from_utf8_lossy(&oz_out),
            String::from_utf8_lossy(&z_out),
        );
    }
}

#[test]
fn wave16_bash_prefix_only_and_interleaved_array_declarations() {
    let dir = std::env::temp_dir().join(format!("osh-w16-decl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let redir_out = dir.join("redir.out");

    let redir_case = format!(
        "SECRET=topsecret; X=ok declare a=(hello) >'{p}'; echo \"sz=$(wc -c <'{p}' | tr -d ' '):a=${{a[0]}}:X=${{X-unset}}\"",
        p = redir_out.display(),
    );
    let cases = [
        // Finding #3: prefix-only array declarations must NOT dump shell variables to stdout or redirections.
        "SECRET=topsecret; out=$(X=ok declare a=(hello)); echo \"len=${#out}:X=${X-unset}\"",
        "SECRET=topsecret; out=$(X=ok declare -a a=(hello)); echo \"len=${#out}:X=${X-unset}\"",
        "SECRET=topsecret; out=$(X=ok declare -ra a=(hello)); echo \"len=${#out}:X=${X-unset}\"",
        &redir_case,
        // Finding #4: scalar-first, interleaved, and prefix+array side effects must match Bash order.
        "i=0; declare -a b=$((++i)) a=($((++i))); echo \"$b ${a[0]}\"",
        "i=0; declare -ra b=$((++i)) a=($((++i))) c=$((++i)); echo \"$b:${a[0]}:$c\"",
        "i=0; declare -ra b=$((++i)) a=($((++i))) c=$((++i)); (b=x 2>/dev/null); rb=$?; (a=(x) 2>/dev/null); ra=$?; (c=x 2>/dev/null); rc=$?; echo \"ro=$rb,$ra,$rc\"",
        "i=0; X=$((++i)) declare -a a=($((++i))); echo \"$i:${a[0]}:${X-unset}\"",
        "i=0; X=$((++i)) declare -ra a=($((++i))); echo \"$i:${a[0]}:${X-unset}\"",
        "i=0; X=$((++i)) declare -a b=$((++i)) a=($((++i))); echo \"$i:$b:${a[0]}:${X-unset}\"",
        "f() { X=ok readonly a=(hello); }; f; echo \"fn_ro:${a[0]}:${X-unset}\"",
    ];
    for script in cases {
        let (b_out, b_rc) = run_bash(script);
        let (o_out, o_rc) = run_osh_bash(script);
        assert_eq!(
            (o_out.clone(), o_rc),
            (b_out.clone(), b_rc),
            "bash prefix/interleaved decl mismatch for `{script}`:\n  osh={:?} ({o_rc})\n  bash={:?} ({b_rc})",
            String::from_utf8_lossy(&o_out),
            String::from_utf8_lossy(&b_out),
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
