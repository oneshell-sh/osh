//! Wave 29 architectural root-cause regression suite covering all 4 global invariants:
//! - RC-1: `PrivateFdKind::MultioStage` + pre-expansion command target reservations +
//!   ownership-aware `proc_sub` cleanup (mixed high-FD MULTIOS `>a >b 11>c`, `exec 10< <(...)`,
//!   and `cat <(...) 10>out`).
//! - RC-2: Pre-fork parent FD lifting (`coproc`, `zpty`, `proc_subst`) under tight FD limits
//!   with reserved closed slots (fails BEFORE `fork_subshell()` with zero orphaned child!).
//! - RC-3: Real POSIX `fcntl(F_SETLK)` for `zsystem flock` (cross-process shared/exclusive
//!   contention, unlock via `exec {lfd}>&-`, same-process re-entrancy) + strict `get_cloexec`
//!   error rollback.
//! - RC-4: Zero-recursion explicit heap-stack `osh_hir::verify_hir` on deeply nested decoded
//!   HIR chains (20,000 nested `Stmt::List` nodes without native stack overflow).

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, Interner, SourceId, Span, SyntaxOptions};
use osh_hir::{HirUnit, ListOp, Stmt, verify_hir};
use osh_sys::{FdIo, MockWorld};
use osh_vm::{
    CachedChunkRef, FileStamp, SavedFdFrame, compile_hir, decode_bytecode_bundle,
    encode_bytecode_bundle,
};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-w29-{tag}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_osh(script: &str) -> (bool, String, String) {
    let out = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run osh");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn w29_rc1_mixed_multios_high_fd_single_redir_no_collision_or_leak() {
    let dir = fresh_dir("multios-hi");
    let d = dir.to_str().expect("utf8");
    // Exact Codex #1 counterexample: `print x >a >b 11>c` with FDs 10..12 initially closed,
    // plus multi-target `10>m1 10>m2 11>s11 12>s12`.
    let script = format!(
        r#"
print -r -- "MULTI_X" >{d}/a >{d}/b 11>{d}/c
print -r -- "LEAK11" >&11 2>/dev/null
local rc11=$?

python3 -c 'import os; os.write(10, b"TEN\n"); os.write(11, b"ELEVEN\n"); os.write(12, b"TWELVE\n")' \
  10>{d}/m10a 10>{d}/m10b 11>{d}/s11 12>{d}/s12
local rc_mix=$?
print -r -- "L10" >&10 2>/dev/null; local r10=$?
print -r -- "L11" >&11 2>/dev/null; local r11=$?
print -r -- "L12" >&12 2>/dev/null; local r12=$?
print -r -- "rc11=$rc11|mix=$rc_mix|r10=$r10|r11=$r11|r12=$r12"
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "mixed high-FD multios failed: out={out:?} err={err:?}");
    assert_eq!(out, "rc11=1|mix=0|r10=1|r11=1|r12=1\n");
    assert_eq!(std::fs::read_to_string(dir.join("a")).unwrap(), "MULTI_X\n");
    assert_eq!(std::fs::read_to_string(dir.join("b")).unwrap(), "MULTI_X\n");
    assert_eq!(std::fs::read_to_string(dir.join("c")).unwrap(), "");
    assert_eq!(std::fs::read_to_string(dir.join("m10a")).unwrap(), "TEN\n");
    assert_eq!(std::fs::read_to_string(dir.join("m10b")).unwrap(), "TEN\n");
    assert_eq!(
        std::fs::read_to_string(dir.join("s11")).unwrap(),
        "ELEVEN\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("s12")).unwrap(),
        "TWELVE\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w29_rc1_proc_subst_never_collides_with_exec_fd10_or_command_fd10() {
    let dir = fresh_dir("psub-fd10");
    let d = dir.to_str().expect("utf8");
    // Exact Codex #2 counterexamples:
    // 1. `exec 10< <(print hello)` with FD 10 initially closed -> permanent FD 10 stays open.
    // 2. Ordinary command `cat <(print world) 10>out` -> `<(...)` does not collide with `10>out`.
    let script = format!(
        r#"
exec 10< <(print -r -- "HELLO_EXEC10")
local rc_exec=$?
local got_exec=""
read -r -u 10 got_exec
local rc_read=$?
exec 10>&-

local got_cmd=$(python3 -c 'import os,sys; os.write(10, b"FD10_OUT\n"); print(open(sys.argv[1]).read().strip())' <(print -r -- "HELLO_CMD10") 10>{d}/fd10.out)
print -r -- "L10" >&10 2>/dev/null
local rc_after10=$?

print -r -- "exec=$rc_exec|read=$rc_read|got=$got_exec|cmd=$got_cmd|after10=$rc_after10"
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "proc_subst fd10 failed: out={out:?} err={err:?}");
    assert_eq!(
        out,
        "exec=0|read=0|got=HELLO_EXEC10|cmd=HELLO_CMD10|after10=1\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("fd10.out")).unwrap(),
        "FD10_OUT\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w29_rc2_coproc_under_reserved_fd_limit_aborts_before_fork_with_no_orphan() {
    let dir = fresh_dir("coproc-prefork");
    let marker = dir.join("side_effect");
    let m = marker.to_str().expect("utf8");
    // Exact Codex #4 counterexample: RLIMIT_NOFILE=7 with closed FDs 3..=6 reserved by an
    // enclosing redirection frame -> both pipes can be created (4 FDs = 3,4,5,6), but no
    // unreserved protected slot exists for parent endpoints; coproc MUST fail BEFORE fork so
    // the body never creates `side_effect` and leaves zero orphaned children!
    let script = format!(
        r#"
python3 -c '
import os, resource, subprocess, sys
def set_lim():
    resource.setrlimit(resource.RLIMIT_NOFILE, (7, 7))
cmd = [sys.argv[1], "zsh", "-fc", "f() {{ coproc {{ print -r -- RAN >{m}; }}; }}; f 3>&- 4>&- 5>&- 6>&-"]
p = subprocess.run(cmd, preexec_fn=set_lim, capture_output=True, text=True)
print(f"rc={{p.returncode}}")
' {OSH_BIN}
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "coproc prefork harness failed: out={out:?} err={err:?}");
    assert_ne!(out.trim(), "rc=0", "coproc must fail under reserved EMFILE");
    // Give any hypothetical leaked orphan a brief moment, then assert marker was never created.
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        !marker.exists(),
        "coproc spawned an orphaned child despite endpoint slot failure!"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w29_rc3_zsystem_flock_cross_process_upgrade_and_user_close_semantics() {
    let dir = fresh_dir("flock-posix");
    let lock = dir.join("f.lock");
    std::fs::write(&lock, "").expect("touch lock");
    let l = lock.to_str().expect("utf8");

    // Exact Codex #3 counterexamples:
    // 1. Another process holds POSIX shared lock (F_RDLCK). This shell acquires shared (-r)
    //    then tries exclusive (-e -t 0): MUST fail (rc=2), NEVER falsely succeed!
    // 2. Closing a published FD via ordinary `exec {lfd}>&-` releases the kernel lock so an
    //    independent process can immediately acquire an exclusive lock.
    // 3. Same-process re-entrant exclusive lock still works natively via POSIX fcntl.
    let script = format!(
        r#"
zmodload zsh/system
python3 -c 'import fcntl, sys, time
f = open(sys.argv[1], "r+")
fcntl.lockf(f, fcntl.LOCK_SH)
print("READY", flush=True)
time.sleep(1.5)' {l} | {{
  local ready=""
  read -r ready
  local l1="" l2=""
  zsystem flock -r -t 0 -f l1 {l}
  local rc_sh=$?
  zsystem flock -e -t 0 -f l2 {l}
  local rc_ex=$?
  (( rc_sh == 0 )) && zsystem flock -u "$l1"
  (( rc_ex == 0 )) && zsystem flock -u "$l2"
  print -r -- "sh=$rc_sh|ex_contended=$rc_ex"
}}

local u1=""
zsystem flock -e -t 0 -f u1 {l}
local rc_u1=$?
local rc_other_while_held=$(python3 -c 'import fcntl, sys
f = open(sys.argv[1], "r+")
try:
    fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    print(0)
except BlockingIOError:
    print(1)' {l})
eval 'exec {{u1}}>&-'
local rc_other_after_close=$(python3 -c 'import fcntl, sys
f = open(sys.argv[1], "r+")
try:
    fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    print(0)
except BlockingIOError:
    print(1)' {l})

zsystem flock -e -t 0 {l}
local rc_re1=$?
zsystem flock -e -t 0 {l}
local rc_re2=$?

print -r -- "u1=$rc_u1|held=$rc_other_while_held|released=$rc_other_after_close|re1=$rc_re1|re2=$rc_re2"
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "flock contention test failed: out={out:?} err={err:?}");
    assert_eq!(
        out,
        "sh=0|ex_contended=2\nu1=0|held=1|released=0|re1=0|re2=0\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w29_rc3_save_fd_propagates_get_cloexec_error_without_leak_or_flag_loss() {
    let mut state = osh_state::ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let fd3 = world
        .dup_high_cloexec(Fd::STDOUT, Fd::new(3).unwrap())
        .expect("dup fd3");
    assert_eq!(world.is_fd_cloexec(fd3), Some(true));
    let before = world.open_fd_count();

    world.set_fail_get_cloexec(true);
    let mut frame = SavedFdFrame::new();
    let res = frame.save_fd(&mut state, &mut world, fd3);
    assert!(res.is_err(), "save_fd must fail when get_cloexec fails");
    world.set_fail_get_cloexec(false);

    assert!(frame.is_empty());
    assert_eq!(world.open_fd_count(), before, "backup FD leaked on error");
    assert!(
        !state.core.private_fds.is_reserved(fd3),
        "reservation leaked"
    );
    assert!(state.core.private_fds.is_empty(), "private handle leaked");
    assert_eq!(world.is_fd_cloexec(fd3), Some(true));
}

#[test]
fn w29_rc4_deeply_nested_hir_verifies_and_decodes_without_stack_overflow() {
    // Build a 20,000-deep acyclic `Stmt::List` chain on a tiny 2 MiB thread stack —
    // recursive `verify_hir` would overflow the native stack; iterative heap-stack DFS succeeds.
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let span = Span::new(SourceId(0), 0, 1);
            let mut unit = HirUnit::new(DialectId::Zsh);
            let leaf = unit.alloc_stmt(Stmt::Empty, span);
            let mut cur = leaf;
            for _ in 0..20_000 {
                cur = unit.alloc_stmt(
                    Stmt::List {
                        first: leaf,
                        second: cur,
                        op: ListOp::Seq,
                    },
                    span,
                );
            }
            unit.set_root(cur);
            verify_hir(&unit).expect("20,000-deep acyclic HIR must verify iteratively");

            // Also verify round-trip through bytecode cache encoding + decoding validation.
            let mut interner = Interner::new();
            let mut valid_unit = HirUnit::new(DialectId::Zsh);
            let r = valid_unit.alloc_stmt(Stmt::Empty, span);
            valid_unit.set_root(r);
            let mut chunk = (*compile_hir(Arc::new(valid_unit)).expect("compile valid")).clone();
            chunk.unit = Arc::new(unit);
            let stamp = FileStamp {
                dev: 1,
                ino: 1,
                size: 1,
                mtime_sec: 1,
                mtime_nsec: 0,
                content_hash: 0,
            };
            let entry = CachedChunkRef {
                start_byte: 0,
                end_byte: 1,
                syntax_opts: SyntaxOptions::for_dialect(DialectId::Zsh, false),
                alias_fingerprint: 0,
                disabled_reswords_fp: 0,
                chunk: &chunk,
            };
            let bytes = encode_bytecode_bundle(stamp, &[entry], &interner);
            let decoded =
                decode_bytecode_bundle(&bytes, Some(stamp), b":", SourceId(0), &mut interner)
                    .expect("deep bundle must decode");
            assert_eq!(decoded.1.len(), 1);
        })
        .expect("spawn bounded-stack thread");
    handle
        .join()
        .expect("iterative verify_hir must not overflow a 2 MiB thread stack");

    // Sanity check ShellSession unused import guard is not needed — also smoke test session.
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    assert_eq!(sess.eval_source(b":\n"), ExitStatus::SUCCESS);
}
