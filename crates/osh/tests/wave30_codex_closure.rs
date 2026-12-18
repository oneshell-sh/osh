//! Wave 30 architectural closure tests covering all 4 findings from Codex re-audit:
//! 1. Non-relocatable POSIX `FlockLock` fails closed (`EBUSY`) on colliding redirection,
//!    preserving uninterrupted kernel mutual exclusion against competing processes.
//! 2. `ActiveProcSub` registry on `ShellState` closes live `/dev/fd/N` writers inside `coproc`
//!    and `zpty` helper forks even after ownership transfers into a function's `SavedFdFrame`
//!    (preventing `f() { coproc cat; }; f >(cat)` deadlock).
//! 3. Pre-fork `fstat_fd` identity capture + fail-closed `ActiveProcSub` cleanup +
//!    deterministic `commit_permanent` invalidation under fault injection.
//! 4. Two-phase reservation (`pending_targets` vs `restore_reservations`) when an outer
//!    `=(...)` `TempDirAnchor` already occupies an inner command's explicit target FD 10.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes};
use osh_sys::{MockWorld, OpenFlags, OsWorld};
use osh_vm::{ForkChildPolicy, SavedFdFrame, prepare_forked_child_fds};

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
        .args(["-fc", script])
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
    std::fs::write(&lock, "").expect("touch lock");
    let l = lock.to_str().expect("utf8");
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
# Redirecting onto the anonymous POSIX lock FD MUST fail closed (EBUSY) and NEVER drop the lock.
eval ": $pfd>{d}/should_fail" 2>/dev/null
local rc_temp=$?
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
print -r -- "pfd=${{+pfd}}|temp=$rc_temp|exec=$rc_exec|lock=$competitor"
"#
    );
    let (ok, out, err) = run_osh_bounded(&script, Duration::from_secs(5));
    assert!(ok, "flock pin script failed: out={out:?} err={err:?}");
    assert_eq!(out, "pfd=1|temp=1|exec=1|lock=HELD\n");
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
fn w30_proc_subst_fstat_fault_fails_closed_at_creation_and_cleanup() {
    // 1. Creation failure when `fstat_fd` fails: must fail cleanly with zero leaked FDs.
    let mut world = MockWorld::new();
    world.set_fail_fstat(true);
    let before = world.open_fd_count();
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, false);
    let st = sess.eval_source(b"print -r -- <(echo hi)\n");
    assert_ne!(
        st,
        ExitStatus::SUCCESS,
        "fstat failure must abort proc_subst"
    );
    assert_eq!(
        sess.world.open_fd_count(),
        before,
        "fstat failure during proc_subst creation leaked pipe FDs"
    );

    // 2. Cleanup fail-closed under `fail_fstat`: an ActiveProcSub registered on FD 10 must NOT
    //    close FD 10 if `fstat_fd` fails during cleanup (no blind close without positive match!).
    let mut state = osh_state::ShellState::new(DialectId::Zsh, false);
    let mut w2 = MockWorld::new();
    let (pr, pw) = w2.pipe_cloexec().expect("pipe");
    let fd10 = w2
        .dup_high_cloexec(pr, Fd::new(10).unwrap())
        .expect("dup 10");
    w2.close_fd(pr).unwrap();
    w2.close_fd(pw).unwrap();
    let meta = w2.fstat_fd(fd10).expect("pipe fstat");
    let id = state
        .private_fds
        .register_proc_sub(fd10, meta.dev, meta.ino);

    // Replace FD 10 with a regular file AND inject `fail_fstat = true`:
    let path = NulFreeBytes::new(b"/perm_user_file".to_vec()).unwrap();
    let ufd = w2
        .open_fd(&path, OpenFlags::WRITE_CREATE, 0o600)
        .expect("open user file");
    w2.dup2(ufd, fd10).expect("replace fd10");
    w2.close_fd(ufd).unwrap();
    w2.set_fail_fstat(true);

    // 1) Even WITHOUT `commit_permanent` invalidation, draining ActiveProcSub under `fail_fstat`
    //    must fail closed and leave user-replaced FD 10 OPEN (never close without positive match!).
    prepare_forked_child_fds(&mut state, &mut w2, ForkChildPolicy::HELPER);
    assert!(
        w2.is_fd_cloexec(fd10).is_some(),
        "fail-closed cleanup must not close FD 10 when fstat_fd fails"
    );
    assert!(state.private_fds.take_proc_sub(id).is_none());

    // 2) Re-register and verify `commit_permanent` deterministically invalidates ownership too.
    let mut frame = SavedFdFrame::new();
    let id2 = state
        .private_fds
        .register_proc_sub(fd10, meta.dev, meta.ino);
    frame.save_fd(&mut state, &mut w2, fd10).expect("save fd10");
    frame.commit_permanent(&mut state, &mut w2);
    assert!(
        state.private_fds.take_proc_sub(id2).is_none(),
        "commit_permanent must deterministically invalidate ActiveProcSub on replaced FD"
    );
    w2.set_fail_fstat(false);
    assert!(
        w2.is_fd_cloexec(fd10).is_some(),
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
