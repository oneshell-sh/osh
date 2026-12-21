//! Wave 28 regression & fault-injection suite for the unified transactional FD architecture:
//! - Reservation-backed allocation-free `SavedFdFrame` rollback under `EMFILE` + `orig_cloexec`.
//! - `MULTIOS` save-before-open, no FD leak, no cross-FD clobber, and `EMFILE` staging cleanup.
//! - Direct `Dup`, `BothOut` with closed stdout, `move_fd` (`3>&4-`), `exec {fd}>&-` empty/bad var
//!   (never closes STDIN), `exec {fd}>file` `FD_CLOEXEC` clearing, and `readonly` no-leak.
//! - `PrivateFdTable` isolation across `zpty`, `coproc` (with closed stdio & `>&p-`), `zsystem flock`,
//!   `print -u` / `read -u` / `[[ -t fd ]]`, `proc_subst` FD 3 non-collision, `NULLCMD` subshell
//!   isolation, closed-stderr `xtrace`, and `RESTRICTED` / `MULTIOS` fast-path gates.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd};
use osh_sys::MockWorld;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-w28-{tag}-{}-{}",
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
fn w28_multios_closed_fd_no_leak_and_no_cross_fd_clobber() {
    let dir = fresh_dir("multios");
    let d = dir.to_str().expect("utf8");
    let script = format!(
        r#"
: 3>{d}/a 3>{d}/b
print -r -- "LEAK3" >&3 2>/dev/null
local rc3_a=$?

python3 -c 'import os; os.write(3, b"M3\n"); os.write(4, b"M4\n")' 3>{d}/m3a 3>{d}/m3b 4>{d}/m4
local rc_both=$?
print -r -- "LEAK3B" >&3 2>/dev/null
local rc3_b=$?
print -r -- "LEAK4" >&4 2>/dev/null
local rc4_b=$?

print -r -- "rc3_a=$rc3_a|rc_both=$rc_both|rc3_b=$rc3_b|rc4_b=$rc4_b"
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "multios script failed: out={out:?} err={err:?}");
    assert_eq!(out, "rc3_a=1|rc_both=0|rc3_b=1|rc4_b=1\n");
    assert_eq!(std::fs::read_to_string(dir.join("m3a")).unwrap(), "M3\n");
    assert_eq!(std::fs::read_to_string(dir.join("m3b")).unwrap(), "M3\n");
    assert_eq!(std::fs::read_to_string(dir.join("m4")).unwrap(), "M4\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w28_multios_emfile_mid_staging_leaves_no_leaked_fds() {
    let mut world = MockWorld::new();
    // FDs 0,1,2 open; limit to 5 total FDs (0..5) so a 3-target multio exhausts EMFILE mid-staging.
    world.set_max_fds(Some(5));
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, false);
    let before: Vec<i32> = (0..5)
        .filter(|&n| sess.world.is_fd_cloexec(Fd::new(n).unwrap()).is_some())
        .collect();
    assert_eq!(before, vec![0, 1, 2]);

    let st = sess.eval_source(b": 3>/m1 3>/m2 3>/m3\n");
    assert_ne!(st, ExitStatus::SUCCESS, "EMFILE multio must fail cleanly");

    let after: Vec<i32> = (0..5)
        .filter(|&n| sess.world.is_fd_cloexec(Fd::new(n).unwrap()).is_some())
        .collect();
    assert_eq!(
        after, before,
        "EMFILE during multios staging leaked descriptors: before={before:?} after={after:?}"
    );
}

#[test]
fn w28_dup_both_out_move_fd_and_var_redir_semantics() {
    let dir = fresh_dir("redirs");
    let d = dir.to_str().expect("utf8");
    let script = format!(
        r#"
# 1. Closed target dup `: 10>&1` must close 10 on restore; `exec 10>&1` persists for children.
: 10>&1
print -r -- "NO10" >&10 2>/dev/null
local rc_closed10=$?
exec 10>{d}/exec10
python3 -c 'import os; os.write(10, b"EXEC10_OK\n")'
local rc_ext10=$?
exec 10>&-

# 2. `exec 1>&-; /bin/echo hi &>out` with originally closed stdout.
(
  exec 1>&-
  /bin/echo BOTH_OUT_OK &>{d}/both.out
)
local rc_both=$?

# 3. `: 3>&4-` saves FD 4 before closing it and restores FD 4 open afterwards.
exec 4>{d}/fd4.out
print -r -- "BEFORE4" >&4
: 3>&4-
print -r -- "AFTER4" >&4
local rc_after4=$?
exec 4>&-

# 4. Empty or non-numeric `{{fd}}>&-` must NEVER close STDIN (FD 0).
local empty_fd=""
local bad_fd="notanumber"
exec {{empty_fd}}>&- 2>/dev/null
local rc_empty=$?
exec {{bad_fd}}>&- 2>/dev/null
local rc_bad=$?
local stdin_val=""
read -r stdin_val <<< "STDIN_ALIVE"

# 5. `exec {{v}}>file` clears FD_CLOEXEC so external child inherits it; readonly var does not leak.
local v=""
exec {{v}}>{d}/var_child.out
python3 -c "import os; os.write($v, b'VAR_CHILD_OK\n')"
local rc_vchild=$?
exec {{v}}>&-

local fds_before=$(ls /proc/self/fd | wc -l)
readonly ro_fd=99
exec {{ro_fd}}>{d}/ro_should_not_leak 2>/dev/null
local rc_ro=$?
local fds_after=$(ls /proc/self/fd | wc -l)
local leak=$(( fds_after - fds_before ))

print -r -- "c10=$rc_closed10|e10=$rc_ext10|both=$rc_both|a4=$rc_after4|emp=$rc_empty|bad=$rc_bad|in=$stdin_val|vc=$rc_vchild|ro=$rc_ro|leak=$leak"
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "redir script failed: out={out:?} err={err:?}");
    assert_eq!(
        out,
        "c10=1|e10=0|both=0|a4=0|emp=1|bad=1|in=STDIN_ALIVE|vc=0|ro=1|leak=0\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("exec10")).unwrap(),
        "EXEC10_OK\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("both.out")).unwrap(),
        "BOTH_OUT_OK\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("fd4.out")).unwrap(),
        "BEFORE4\nAFTER4\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("var_child.out")).unwrap(),
        "VAR_CHILD_OK\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w28_private_fd_isolation_for_zpty_coproc_and_flock() {
    let dir = fresh_dir("priv");
    let d = dir.to_str().expect("utf8");
    let script = format!(
        r#"
zmodload zsh/zpty
zmodload zsh/system

# 1. zpty master FD is registered private: user builtins & [[ -t ]] treat it as closed.
zpty zp_iso eval 'read line; print -r -- "GOT:$line"'
local mfd="" p
for p in /proc/$$/fd/*(N); do
  local target=$(readlink "$p" 2>/dev/null)
  if [[ "$target" == /dev/ptmx ]]; then
    mfd=${{p##*/}}
    break
  fi
done
print -u"$mfd" -- "BAD" 2>/dev/null
local rc_print=$?
[[ -t "$mfd" ]]
local rc_tty=$?
eval "exec $mfd>&-"
zpty -w zp_iso "HELLO"
local zline=""
zpty -r zp_iso zline
zpty -d zp_iso
zline=${{zline//$'\r'/}}
zline=${{zline//$'\n'/}}

# 2. coproc with closed stdin/stdout works via pipe_above_stdio and closes cleanly.
local cop_out=$(
  exec 3>&1
  exec 0<&- 1>&-
  coproc cat
  print -p -- "COPROC_OK"
  local line=""
  read -p line
  coproc exit
  print -u3 -- "$line"
)

# 3. zsystem flock without `-f` stores a private lock FD hidden from user builtins;
#    with `-f lfd` it exposes a user FD that `zsystem flock -u $lfd` unlocks cleanly.
touch {d}/lockfile_priv {d}/lockfile_user
zsystem flock {d}/lockfile_priv
local rc_pflock=$?
local pfd=""
for p in /proc/self/fd/*(N); do
  if [[ "$p" -ef {d}/lockfile_priv ]]; then
    pfd=${{p##*/}}
    break
  fi
done
print -u"$pfd" -- "NO" 2>/dev/null
local rc_pflock_u=$?

local lfd=""
zsystem flock -f lfd {d}/lockfile_user
local rc_flock=$?
zsystem flock -u "$lfd"
local rc_unlock=$?

print -r -- "mfd=${{+mfd}}|p=$rc_print|t=$rc_tty|z=$zline|cop=$cop_out|pf=$rc_pflock|pfd=${{+pfd}}|pfu=$rc_pflock_u|flk=$rc_flock|unl=$rc_unlock"
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "private fd isolation failed: out={out:?} err={err:?}");
    assert_eq!(
        out,
        "mfd=1|p=1|t=1|z=GOT:HELLO|cop=COPROC_OK|pf=0|pfd=1|pfu=1|flk=0|unl=0\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w28_readonly_var_in_sysopen_and_zsystem_flock_leaks_zero_fds() {
    let mut world = MockWorld::new();
    world.add_file("/lock_ro", b"");
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, false);
    let before: Vec<i32> = (0..32)
        .filter(|&n| sess.world.is_fd_cloexec(Fd::new(n).unwrap()).is_some())
        .collect();

    let st1 = sess
        .eval_source(b"zmodload zsh/system\nreadonly ro_lfd=1\nzsystem flock -f ro_lfd /lock_ro\n");
    assert_ne!(st1, ExitStatus::SUCCESS);
    let after1: Vec<i32> = (0..32)
        .filter(|&n| sess.world.is_fd_cloexec(Fd::new(n).unwrap()).is_some())
        .collect();
    assert_eq!(
        after1, before,
        "zsystem flock leaked FD on readonly var error"
    );

    let st2 = sess.eval_source(b"readonly ro_sfd=1\nsysopen -r -u ro_sfd /lock_ro\n");
    assert_ne!(st2, ExitStatus::SUCCESS);
    let after2: Vec<i32> = (0..32)
        .filter(|&n| sess.world.is_fd_cloexec(Fd::new(n).unwrap()).is_some())
        .collect();
    assert_eq!(after2, before, "sysopen leaked FD on readonly var error");
}

#[test]
fn w28_nullcmd_subshell_proc_subst_xtrace_and_fast_path_gates() {
    let dir = fresh_dir("misc");
    let d = dir.to_str().expect("utf8");
    let script = format!(
        r#"
# 1. NULLCMD function inside `( >out )` subshell must NOT mutate parent CWD or variables.
local orig_pwd=$PWD
local mutated=no
my_null() {{ cd /; mutated=yes; print -r -- "NULL_OUT"; }}
NULLCMD=my_null
( >{d}/null.out )
local pwd_same=no
[[ $PWD == $orig_pwd ]] && pwd_same=yes

# 2. Process substitution `<(...)` lifted >= 10 does not collide with explicit `3>out`.
local ps_out=$(cat <(print -r -- "PS_OK") 3>{d}/ps3.out)

# 3. Closed stderr during `set -x` eval uses TraceSink::Closed cleanly without error.
local xt_out=$(
  set -x
  eval 'print -r -- "XTRACE_OK"' 2>&-
)

# 4. `cmd_subst_fast` honors MULTIOS fan-out (`$(echo hi >a >b)`).
local mo_cs=$(echo "FAST_MO" >{d}/cs_a >{d}/cs_b)

# 5. `cmd_subst_fast` honors RESTRICTED option (blocks `>` redirection in `$(...)`).
local r_rc=$(
  setopt RESTRICTED
  x=$(echo blocked >{d}/restricted.out 2>/dev/null)
  print -r -- "$?"
)

print -r -- "pwd=$pwd_same|mut=$mutated|ps=$ps_out|xt=$xt_out|rrc=$r_rc|rexists=$([[ -e {d}/restricted.out ]] && echo yes || echo no)"
"#
    );
    let (ok, out, err) = run_osh(&script);
    assert!(ok, "misc script failed: out={out:?} err={err:?}");
    assert_eq!(
        out,
        "pwd=yes|mut=no|ps=PS_OK|xt=XTRACE_OK|rrc=1|rexists=no\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("null.out")).unwrap(),
        "NULL_OUT\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("cs_a")).unwrap(),
        "FAST_MO\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("cs_b")).unwrap(),
        "FAST_MO\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
