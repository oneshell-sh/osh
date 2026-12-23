//! Wave 30 & Wave 31 architectural closure tests:
//! 1. Non-relocatable POSIX `FlockLock` fails closed (`EBUSY`) BEFORE opening/truncating any file
//!    on colliding redirections (single, same-inode, hardlink, existing output, MULTIOS),
//!    preserving uninterrupted kernel mutual exclusion and file contents.
//! 2. `ActiveProcSub` registry on `ShellState` closes live `/dev/fd/N` writers inside `coproc`
//!    and `zpty` helper forks even after ownership transfers into a function's `SavedFdFrame`.
//! 3. Deterministic `OriginalBinding::Open` proc_sub parking (zero `fstat` identity guessing):
//!    nested `{ exec N>/dev/null; } N>/dev/null` and `{ coproc cat; } N>/dev/null` preserve the
//!    outer proc_sub cleanly, while unguarded `exec N>file` permanently transfers FD ownership.
//! 4. `exec cmd <(...)` and `exec fn <(...)` keep process-substitution FDs alive through `exec`.
//! 5. Two-phase reservation (`pending_targets` vs `restore_reservations`) when an outer
//!    `=(...)` `TempDirAnchor` already occupies an inner command's explicit target FD 10.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use osh_core::{DialectId, Fd, NulFreeBytes};
use osh_state::{ForkChildPolicy, prepare_forked_child_fds};
use osh_sys::{FdIo, MockWorld, OpenFlags};
use osh_vm::SavedFdFrame;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-w30-{tag}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_osh_bounded(script: &str, timeout: Duration) -> (bool, String, String) {
    let mut child = Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh");
    let start = Instant::now();
    loop {
        if let Some(_status) = child.try_wait().expect("try_wait") {
            let out = child.wait_with_output().expect("collect output");
            return (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            );
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let out = child.wait_with_output().expect("reap killed child");
            panic!(
                "osh timed out after {:?} (deadlock!): stdout={:?} stderr={:?}",
                timeout,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn w30_flock_relocation_fails_closed_and_preserves_mutual_exclusion() {
    let dir = fresh_dir("flock-pin");
    let lock = dir.join("pinned.lock");
    let hardlink = dir.join("pinned.hardlink");
    let existing = dir.join("existing.txt");
    let existing2 = dir.join("existing2.txt");
    std::fs::write(&lock, "").expect("touch lock");
    std::fs::hard_link(&lock, &hardlink).expect("hardlink lock");
    std::fs::write(&existing, "KEEP_ME\n").expect("write existing");
    std::fs::write(&existing2, "KEEP_ME_2\n").expect("write existing2");
    let l = lock.to_str().expect("utf8");
    let hl = hardlink.to_str().expect("utf8");
    let ex = existing.to_str().expect("utf8");
    let ex2 = existing2.to_str().expect("utf8");
    let d = dir.to_str().expect("utf8");

    let script = format!(
        r#"
zmodload zsh/system
zsystem flock -e -t 0 {l}
local pfd="" p
for p in /proc/$$/fd/*(N); do
  if [[ "$p" -ef {l} ]]; then
    pfd=${{p##*/}}
    break
  fi
done
# All colliding redirections (same-file, hardlink, existing output, MULTIOS, exec) MUST fail
# closed BEFORE opening/truncating any file so POSIX F_SETLK is never dropped and files stay intact.
eval ": $pfd<{l}" 2>/dev/null
local rc_same=$?
eval ": $pfd<{hl}" 2>/dev/null
local rc_hl=$?
eval ": $pfd>{ex}" 2>/dev/null
local rc_ex=$?
eval ": $pfd>{ex} $pfd>{ex2}" 2>/dev/null
local rc_multios=$?
eval "exec $pfd>{d}/should_fail_exec" 2>/dev/null
local rc_exec=$?
# Verify a competing process STILL cannot acquire an exclusive lock on {l}.
local competitor=$(python3 -c 'import fcntl, sys
f = open(sys.argv[1], "r+")
try:
    fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    print("STOLEN")
except BlockingIOError:
    print("HELD")' {l})
print -r -- "pfd=${{+pfd}}|same=$rc_same|hl=$rc_hl|ex=$rc_ex|multios=$rc_multios|exec=$rc_exec|lock=$competitor"
"#
    );
    let (ok, out, err) = run_osh_bounded(&script, Duration::from_secs(5));
    assert!(ok, "flock pin script failed: out={out:?} err={err:?}");
    assert_eq!(out, "pfd=1|same=1|hl=1|ex=1|multios=1|exec=1|lock=HELD\n");
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "KEEP_ME\n");
    assert_eq!(std::fs::read_to_string(&existing2).unwrap(), "KEEP_ME_2\n");
    assert!(
        !dir.join("should_fail_exec").exists(),
        "rejected exec redirection must not create target file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w30_function_proc_subst_with_coproc_and_zpty_never_deadlocks() {
    let dir = fresh_dir("psub-helper");
    let d = dir.to_str().expect("utf8");

    // Exact Codex #2 deadlock counterexample: function receives `>(cat >out)` (transferred into
    // function's `SavedFdFrame`) and spawns a `coproc cat` AND a `zpty` child inside the function.
    // Both helper forks MUST close the inherited `ActiveProcSub` writer FD so `>(cat)` sees EOF
    // as soon as the function returns (zero deadlock!).
    let script = format!(
        r#"
zmodload zsh/zpty
f_coproc() {{
  coproc cat
  print -p -- "COP_PAYLOAD"
  local line=""
  read -p line
  print -r -- "FROM_F:$line" >"$1"
}}
f_coproc >(cat >{d}/cop_psub.out)

f_zpty() {{
  zpty zp_w30 eval 'read l; print -r -- "ZP:$l"'
  zpty -w zp_w30 "HELLO"
  local zl=""
  zpty -r zp_w30 zl
  zpty -d zp_w30
  zl=${{zl//$'\r'/}}
  zl=${{zl//$'\n'/}}
  print -r -- "FROM_Z:$zl" >"$1"
}}
f_zpty >(cat >{d}/zpty_psub.out)
print -r -- "DONE"
"#
    );
    let (ok, out, err) = run_osh_bounded(&script, Duration::from_secs(5));
    assert!(
        ok,
        "helper proc_subst script failed: out={out:?} err={err:?}"
    );
    assert_eq!(out, "DONE\n");
    assert_eq!(
        std::fs::read_to_string(dir.join("cop_psub.out")).unwrap(),
        "FROM_F:COP_PAYLOAD\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("zpty_psub.out")).unwrap(),
        "FROM_Z:ZP:HELLO\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w31_exec_command_keeps_proc_subst_args_alive() {
    let dir = fresh_dir("exec-psub");
    let d = dir.to_str().expect("utf8");

    let (ok1, out1, err1) = run_osh_bounded(
        "exec cat <(print -r -- EXEC_PSUB_OK)",
        Duration::from_secs(5),
    );
    assert!(ok1, "exec cat <(...) failed: out={out1:?} err={err1:?}");
    assert_eq!(out1, "EXEC_PSUB_OK\n");

    let script_out =
        format!(r#"exec /bin/sh -c 'printf "%s\n" EXEC_OUT_OK >"$1"' _ >(cat >{d}/exec_out.txt)"#);
    let (ok2, out2, err2) = run_osh_bounded(&script_out, Duration::from_secs(5));
    assert!(ok2, "exec sh >(...) failed: out={out2:?} err={err2:?}");
    assert_eq!(out2, "");
    assert_eq!(
        std::fs::read_to_string(dir.join("exec_out.txt")).unwrap(),
        "EXEC_OUT_OK\n"
    );

    let (ok3, out3, err3) = run_osh_bounded(
        "myfn() { cat \"$1\"; }; exec myfn <(print -r -- FN_PSUB_OK)",
        Duration::from_secs(5),
    );
    assert!(ok3, "exec fn <(...) failed: out={out3:?} err={err3:?}");
    assert_eq!(out3, "FN_PSUB_OK\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w31_nested_permanent_exec_inside_temp_frame_preserves_outer_proc_sub() {
    let dir = fresh_dir("nested-psub");
    let d = dir.to_str().expect("utf8");

    let script = format!(
        r#"
f_nested() {{
  local n=${{1#/dev/fd/}}
  eval "{{ exec $n>/dev/null; }} $n>/dev/null"
  print -r -- "AFTER_NESTED" >"$1"
}}
f_nested >(cat >{d}/nested.out)

f_nested_coproc() {{
  local n=${{1#/dev/fd/}}
  eval "{{ coproc cat; print -p -- HI; read -p _l; }} $n>/dev/null"
  print -r -- "AFTER_NESTED_COPROC" >"$1"
}}
f_nested_coproc >(cat >{d}/nested_coproc.out)

saved_n=""
g_perm() {{
  local n=${{1#/dev/fd/}}
  saved_n=$n
  eval "exec $n>{d}/perm.out"
  print -r -- "IN_G" >&$n
}}
g_perm <(print -r -- IGNORED)
print -r -- "AFTER_G" >&$saved_n
eval "exec $saved_n>&-"
print -r -- "ALL_OK"
"#
    );
    let (ok, out, err) = run_osh_bounded(&script, Duration::from_secs(5));
    assert!(ok, "nested proc_sub script failed: out={out:?} err={err:?}");
    assert_eq!(out, "ALL_OK\n");
    assert_eq!(
        std::fs::read_to_string(dir.join("nested.out")).unwrap(),
        "AFTER_NESTED\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("nested_coproc.out")).unwrap(),
        "AFTER_NESTED_COPROC\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("perm.out")).unwrap(),
        "IN_G\nAFTER_G\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w31_deterministic_proc_sub_binding_ownership() {
    let mut state = osh_state::ShellState::new(DialectId::Zsh, false);
    let mut w = MockWorld::new();
    let (pr, pw) = w.pipe_cloexec().expect("pipe");
    let fd10 = w
        .dup_high_cloexec(pr, Fd::new(10).unwrap())
        .expect("dup 10");
    w.close_fd(pr).unwrap();
    w.close_fd(pw).unwrap();

    // 1) Outer temp frame parks ActiveProcSub; inner permanent exec replaces FD 10 without
    //    clobbering outer frame's parked binding; outer restore brings ActiveProcSub back.
    let id1 = state.core.private_fds.register_proc_sub(fd10);
    let mut outer = SavedFdFrame::new();
    outer.save_fd(&mut state, &mut w, fd10).expect("outer save");
    assert!(
        state.core.private_fds.take_proc_sub(id1).is_none(),
        "active proc_sub must be parked inside outer SavedFdFrame"
    );

    let mut inner = SavedFdFrame::new();
    inner.save_fd(&mut state, &mut w, fd10).expect("inner save");
    let path = NulFreeBytes::new(b"/perm_user_file".to_vec()).unwrap();
    let ufd = w
        .open_fd(&path, OpenFlags::WRITE_CREATE, 0o600)
        .expect("open user file");
    w.dup2(ufd, fd10).expect("inner replace fd10");
    w.close_fd(ufd).unwrap();
    inner.commit_permanent(&mut state, &mut w);

    outer.restore(&mut state, &mut w).expect("outer restore");

    // Even under `fail_fstat = true`, helper fork cleanup works deterministically without fstat.
    w.set_fail_fstat(true);
    prepare_forked_child_fds(&mut state, &mut w, ForkChildPolicy::HELPER);
    w.set_fail_fstat(false);
    assert!(
        w.is_fd_cloexec(fd10).is_none(),
        "helper fork must close restored ActiveProcSub without relying on fstat"
    );
    assert!(state.core.private_fds.take_proc_sub(id1).is_none());

    // 2) Unguarded permanent replacement drops ActiveProcSub ownership cleanly while keeping
    //    the replacement user FD open.
    let ufd2 = w
        .open_fd(&path, OpenFlags::WRITE_CREATE, 0o600)
        .expect("open user file 2");
    w.dup2(ufd2, fd10).expect("install fd10");
    w.close_fd(ufd2).unwrap();
    let id2 = state.core.private_fds.register_proc_sub(fd10);
    let mut perm = SavedFdFrame::new();
    perm.save_fd(&mut state, &mut w, fd10).expect("save fd10");
    perm.commit_permanent(&mut state, &mut w);
    assert!(
        state.core.private_fds.take_proc_sub(id2).is_none(),
        "commit_permanent must drop ActiveProcSub parked in its own frame"
    );
    assert!(
        w.is_fd_cloexec(fd10).is_some(),
        "user replacement FD 10 must remain open"
    );
}

#[test]
fn w30_two_phase_reservation_with_occupied_outer_anchor_and_proc_subst() {
    let dir = fresh_dir("two-phase");
    let tmp = fresh_dir("two-phase-tmp");
    let d = dir.to_str().expect("utf8");
    let t = tmp.to_str().expect("utf8");

    // Outer `=(...)` places TempDirAnchor on FD 10; inner command has BOTH `<(...)` AND explicit
    // `10>out`. Pending target mark on 10 must steer `<(...)` onto 11 while anchor stays on 10,
    // then `save_fd(10)` relocates anchor 10 -> 12 and restores cleanly with zero tempfile leaks.
    let script = format!(
        r#"
TMPPREFIX={t}/tp
outer() {{
  local res=$(python3 -c 'import os,sys; os.write(10, b"OUT10\n"); print(open(sys.argv[1]).read().strip())' <(print -r -- "PS_DATA") 10>{d}/out10)
  print -r -- "LEAK10" >&10 2>/dev/null
  local rc10=$?
  print -r -- "res=$res|rc10=$rc10|tmp=$(<"$1")"
}}
outer =(print -n "ANCHOR_OK")
"#
    );
    let (ok, out, err) = run_osh_bounded(&script, Duration::from_secs(5));
    assert!(ok, "two-phase script failed: out={out:?} err={err:?}");
    assert_eq!(out, "res=PS_DATA|rc10=1|tmp=ANCHOR_OK\n");
    assert_eq!(
        std::fs::read_to_string(dir.join("out10")).unwrap(),
        "OUT10\n"
    );
    let remaining: Vec<_> = std::fs::read_dir(&tmp)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(remaining.is_empty(), "tempfiles leaked: {remaining:?}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&tmp);
}
