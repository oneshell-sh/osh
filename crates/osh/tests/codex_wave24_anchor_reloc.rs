//! Wave 24 regression test: explicit user redirections (e.g. `10>out`) targeting an FD
//! occupied by a live `=(...)` directory anchor must relocate the internal anchor first,
//! preserving child access to the redirected user FD, closing the relocated anchor in forked
//! `zpty` / large-heredoc children, and cleaning up parent tempfiles cleanly.

#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "osh-w24-{tag}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn wave24_explicit_fd10_redir_relocates_temp_dirfd_for_zpty_and_heredoc() {
    let dir = fresh_dir("fd10-reloc");
    let out_dir = fresh_dir("fd10-out");
    let d = dir.to_str().expect("utf8");
    let out_zpty = out_dir.join("zpty_fd10.txt");
    let out_hd = out_dir.join("hd_fd10.txt");
    let oz = out_zpty.to_str().expect("utf8");
    let oh = out_hd.to_str().expect("utf8");

    // 1. zpty child launched inside `f =(print -n ARG_Z) 10>out`:
    //    FD 10 is the first anchor slot; redirecting 10>out must relocate the anchor,
    //    keep user's FD 10 open in the zpty child, close the relocated anchor, and unlink on return.
    let zpty_script = format!(
        r#"
zmodload zsh/zpty
TMPPREFIX={d}/zp
f() {{
  local phits=0 p
  for p in /proc/self/fd/*(N); do
    [[ "$p" -ef {d} ]] && (( phits++ ))
  done
  print -r -- "PARENT_FD10" >&10
  zpty pcheck eval 'n=0; for p in /proc/self/fd/*(N); do [[ "$p" -ef {d} ]] && (( n++ )); done; print -r -- "CHILD_FD10" >&10; print -r -- "ZPTY_HITS=$n"'
  local out="" line=""
  while zpty -r pcheck line; do out+="$line"; done
  zpty -d pcheck
  local payload=$(<"$1")
  print -r -- "parent=$phits|${{out//$'\r'/}}|payload=$payload"
}}
f =(print -n ARG_Z) 10>{oz}
"#
    );
    let res = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &zpty_script])
        .output()
        .expect("run osh zpty");
    assert!(
        res.status.success(),
        "zpty fd10 failed: stderr={}",
        String::from_utf8_lossy(&res.stderr)
    );
    let s = String::from_utf8_lossy(&res.stdout);
    assert!(
        s.contains("parent=1|") && s.contains("ZPTY_HITS=0") && s.contains("payload=ARG_Z"),
        "unexpected zpty fd10 output: {s:?} (stderr={})",
        String::from_utf8_lossy(&res.stderr)
    );
    let zpty_file = std::fs::read_to_string(&out_zpty).expect("read zpty fd10 file");
    assert!(
        zpty_file.contains("PARENT_FD10") && zpty_file.contains("CHILD_FD10"),
        "redirected user FD 10 lost child or parent output: {zpty_file:?}"
    );

    // 2. Large (>64 KiB) heredoc writer launched alongside `10>out`:
    //    Must close the relocated anchor (0 hits on temp dir) and preserve user's FD 10.
    let big_line = "Y".repeat(256);
    let mut big_heredoc = String::with_capacity(140 * 1024);
    for _ in 0..520 {
        big_heredoc.push_str(&big_line);
        big_heredoc.push('\n');
    }
    let hd_script = format!(
        r#"
TMPPREFIX={d}/hd
g() {{
  local phits=0 p
  for p in /proc/self/fd/*(N); do
    [[ "$p" -ef {d} ]] && (( phits++ ))
  done
  print -r -- "HD_FD10_OK" >&10
  local mypid=$$ found=0 writer_hits=-1 cpid statline cppid
  for p in /proc/[0-9]*(N); do
    cpid=${{p#/proc/}}
    [[ $cpid == $mypid ]] && continue
    [[ -r $p/stat ]] || continue
    read -r statline < $p/stat 2>/dev/null || continue
    statline=${{statline##*\) }}
    cppid=${{${{=statline}}[2]}}
    if [[ $cppid == $mypid ]]; then
      found=1
      writer_hits=0
      for fdpath in $p/fd/*(N); do
        [[ "$fdpath" -ef {d} ]] && (( writer_hits++ ))
      done
      break
    fi
  done
  local bytes=$(wc -c)
  local payload=$(<"$1")
  print -r -- "parent=$phits|found=$found|writer_hits=$writer_hits|bytes=${{bytes//[[:space:]]/}}|payload=$payload"
}}
g =(print -n ARG_H) 10>{oh} <<'BIGEOF'
{big_heredoc}BIGEOF
"#
    );
    let hd_file = out_dir.join("hd.zsh");
    std::fs::write(&hd_file, &hd_script).expect("write hd.zsh");
    let hres = Command::new(OSH_BIN)
        .args(["zsh", "-f", hd_file.to_str().expect("utf8")])
        .output()
        .expect("run osh hd");
    assert!(
        hres.status.success(),
        "heredoc fd10 failed: stderr={}",
        String::from_utf8_lossy(&hres.stderr)
    );
    let hs = String::from_utf8_lossy(&hres.stdout);
    assert!(
        hs.contains("parent=1|found=1|writer_hits=0|") && hs.contains("|payload=ARG_H"),
        "unexpected heredoc fd10 output: {hs:?} (stderr={})",
        String::from_utf8_lossy(&hres.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&out_hd).expect("read hd fd10 file"),
        "HD_FD10_OK\n"
    );

    let remaining: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        remaining.is_empty(),
        "parent tempfiles leaked after FD 10 relocation: {remaining:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn wave25_consecutive_close_var_alloc_and_multios_pipe_reuse() {
    let dir = fresh_dir("w25-all");
    let work = fresh_dir("w25-work");
    let d = dir.to_str().expect("utf8");
    let w = work.to_str().expect("utf8");
    std::fs::write(work.join("in1"), "ALPHA\n").expect("write in1");
    std::fs::write(work.join("in2"), "BETA\n").expect("write in2");

    // 1a. Reverse-order consecutive close (`: 11>&- 10>&-`) in a FRESH shell with anchor at FD 10:
    //     `11>&-` records `{ target: 11, saved: None }`; `10>&-` relocates anchor 10 -> 11;
    //     `SavedFdFrame::restore` for entry 0 (`target = 11`) MUST relocate anchor 11 -> 12
    //     instead of closing it.
    let consec_rev_script = format!(
        r#"
TMPPREFIX={d}/ccrev
find_anchor() {{
  local p
  for p in /proc/self/fd/*(N); do
    if [[ "$p" -ef {d} ]]; then REPLY=${{p##*/}}; return 0; fi
  done
  REPLY=""
  return 1
}}
outer() {{
  find_anchor; local a0=$REPLY
  : 11>&- 10>&-
  find_anchor; local a1=$REPLY
  print -r -- "a0=$a0|a1=$a1|PAYLOAD=$(<"$1")"
}}
outer =(print -n REV_OK)
"#
    );
    let r1a = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &consec_rev_script])
        .output()
        .expect("run reverse consecutive close");
    let s1a = String::from_utf8_lossy(&r1a.stdout);
    assert!(
        r1a.status.success() && s1a == "a0=10|a1=12|PAYLOAD=REV_OK\n",
        "consec_rev failed: out={s1a:?} err={:?}",
        String::from_utf8_lossy(&r1a.stderr)
    );

    // 1b. Forward-order consecutive close (`: 10>&- 11>&-`) in its own fresh shell.
    let consec_fwd_script = format!(
        r#"
TMPPREFIX={d}/ccfwd
outer() {{
  : 10>&- 11>&-
  print -r -- "PAYLOAD=$(<"$1")"
}}
outer =(print -n FWD_OK)
"#
    );
    let r1b = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &consec_fwd_script])
        .output()
        .expect("run forward consecutive close");
    assert!(
        r1b.status.success() && String::from_utf8_lossy(&r1b.stdout) == "PAYLOAD=FWD_OK\n",
        "consec_fwd failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r1b.stdout),
        String::from_utf8_lossy(&r1b.stderr)
    );

    // 2. Variable-based redirections (`exec {fd}>&-`, `exec {copy}>&$afd`, and `setopt noclobber`
    //    `fstat_fd` guard on `exec {fd}>file` when `$fd` equals the live anchor FD) in the SAME
    //    shell without `2>/dev/null` reusing FD 10.
    let var_script = format!(
        r#"
TMPPREFIX={d}/va
find_anchor_fd() {{
  local p
  for p in /proc/self/fd/*(N); do
    if [[ "$p" -ef {d} ]]; then
      REPLY=${{p##*/}}
      return 0
    fi
  done
  REPLY=""
  return 1
}}
check_va() {{
  local fd="" copy=""
  find_anchor_fd
  fd=$REPLY
  eval 'exec {{fd}}>&-'
  local rc_close=$?
  find_anchor_fd
  local afd2=$REPLY
  eval "exec {{copy}}>&$afd2"
  local rc_dup=$?
  setopt noclobber
  find_anchor_fd
  local nc_fd=$REPLY
  eval 'exec {{nc_fd}}>{w}/nc_out'
  local rc_nc_anchor=$?
  print -r -- "NC_ANCHOR_OK" >&$nc_fd
  # Positive control: clobbering a parameter that holds a REAL open user FD must still fail.
  eval 'exec {{nc_fd}}>{w}/nc_should_fail'
  local rc_nc_real=$?
  eval 'exec {{nc_fd}}>&-'
  unsetopt noclobber
  local phits=0 p
  for p in /proc/self/fd/*(N); do
    [[ "$p" -ef {d} ]] && (( phits++ ))
  done
  local chits=$(n=0; for p in /proc/self/fd/*(N); do [[ "$p" -ef {d} ]] && (( n++ )); done; print -r -- "$n")
  print -r -- "afd1=$fd|afd2=$afd2|close=$rc_close|dup=$rc_dup|nc_a=$rc_nc_anchor|nc_r=$rc_nc_real|phits=$phits|chits=$chits|copy=$copy|payload=$(<"$1")"
}}
check_va =(print -n VARALLOC_OK)
"#
    );
    let r2 = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &var_script])
        .output()
        .expect("run var_alloc");
    assert!(
        r2.status.success(),
        "var_alloc script failed: err={:?}",
        String::from_utf8_lossy(&r2.stderr)
    );
    let s2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        s2.contains("|close=1|dup=1|nc_a=0|nc_r=1|phits=1|chits=0|copy=|payload=VARALLOC_OK")
            && !s2.contains("afd1=|")
            && !s2.contains("afd2=|"),
        "unexpected var_alloc output: {s2:?} (stderr={:?})",
        String::from_utf8_lossy(&r2.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("nc_out")).expect("read nc_out"),
        "NC_ANCHOR_OK\n"
    );
    assert!(
        !work.join("nc_should_fail").exists(),
        "noclobber real-FD positive control unexpectedly created nc_should_fail"
    );

    // 3a. MULTIOS input (`pipe_r == target_fd == 10`) verified across an EXTERNAL `exec`
    //     (portable `python3` raw FD 10 read, avoiding POSIX/dash single-digit `<&10` limits)
    //     to prove FD_CLOEXEC was cleared.
    //     FDs 0..=7 open -> `in1`=8, `in2`=9, anchor=10 -> relocate 10->11 -> `pipe2` gets (10, 12).
    let multio_in_script = format!(
        r#"
TMPPREFIX={d}/mi
exec 3</dev/null 4</dev/null 5</dev/null 6</dev/null 7</dev/null
read_mi() {{
  local data=$(python3 -c 'import os,sys; chunks=[];
while True:
  b=os.read(10,4096)
  if not b: break
  chunks.append(b)
sys.stdout.buffer.write(b"".join(chunks))')
  print -r -- "DATA=${{data//$'\n'/,}}|PAYLOAD=$(<"$1")"
}}
read_mi =(print -n MI_OK) 10<{w}/in1 10<{w}/in2
"#
    );
    let r3 = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &multio_in_script])
        .output()
        .expect("run multio in");
    assert!(
        r3.status.success()
            && String::from_utf8_lossy(&r3.stdout) == "DATA=ALPHA,BETA|PAYLOAD=MI_OK\n",
        "multio_in failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r3.stdout),
        String::from_utf8_lossy(&r3.stderr)
    );

    // 3b. MULTIOS output (`pipe_w == target_fd == 10`) verified across an EXTERNAL `exec`
    //     (portable `python3` raw FD 10 write) to prove BOTH the `pipe_w == target_fd` guard AND
    //     FD_CLOEXEC clearing.
    //     FDs 0..=6 open -> `out1`=7, `out2`=8, anchor=10 -> relocate 10->11 -> `pipe2` gets (9, 10).
    let multio_out_script = format!(
        r#"
TMPPREFIX={d}/mo
exec 3</dev/null 4</dev/null 5</dev/null 6</dev/null
write_mo() {{
  python3 -c 'import os; os.write(10, b"MO_EXT_DATA\n")'
  local ext_rc=$?
  print -r -- "RC=$ext_rc|PAYLOAD=$(<"$1")"
}}
write_mo =(print -n MO_OK) 10>{w}/out1 10>{w}/out2
"#
    );
    let r4 = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &multio_out_script])
        .output()
        .expect("run multio out");
    assert!(
        r4.status.success() && String::from_utf8_lossy(&r4.stdout) == "RC=0|PAYLOAD=MO_OK\n",
        "multio_out failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r4.stdout),
        String::from_utf8_lossy(&r4.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("out1")).expect("read out1"),
        "MO_EXT_DATA\n"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("out2")).expect("read out2"),
        "MO_EXT_DATA\n"
    );

    let remaining: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        remaining.is_empty(),
        "parent tempfiles leaked across wave25 FD collision cases: {remaining:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn wave26_saved_backup_private_fd_protection_and_direct_open_cloexec() {
    let dir = fresh_dir("w26-priv");
    let work = fresh_dir("w26-work");
    let d = dir.to_str().expect("utf8");
    let w = work.to_str().expect("utf8");

    // 1. Codex Wave 25 High #1 exact counterexample:
    //    `outer =(print -n OUTER_ARG)` holds anchor at FD 10; `inner >out` saves stdout at FD 11;
    //    inside `inner`, `exec 11>&-` must relocate the SavedBackup (11 -> 12) instead of closing
    //    it, then `: 10>&-` relocates anchor 10 -> 11; on `inner` return, stdout MUST restore from
    //    12 (not dup2+close anchor 11), preserving both outer stdout and tempfile cleanup.
    let nested_script = format!(
        r#"
TMPPREFIX={d}/nested
inner() {{
  exec 11>&-
  : 10>&-
  print -r -- "INNER_FILE_OK"
}}
outer() {{
  inner >{w}/inner.out
  print -r -- "OUTER_STDOUT_OK|PAYLOAD=$(<"$1")"
}}
outer =(print -n OUTER_ARG)
"#
    );
    let r1 = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &nested_script])
        .output()
        .expect("run nested saved backup collision");
    assert!(
        r1.status.success()
            && String::from_utf8_lossy(&r1.stdout) == "OUTER_STDOUT_OK|PAYLOAD=OUTER_ARG\n",
        "nested SavedBackup collision failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("inner.out")).expect("read inner.out"),
        "INNER_FILE_OK\n"
    );

    // 2. Same-frame SavedBackup collision (`: 10>tmp1 11>tmp2`) AND `exec 10>new1 11>new2`
    //    (`commit_permanent`): saving FD 10 onto FD 11 must NOT let `11>tmp2` / `11>new2`
    //    clobber or close FD 10's backup or leak FD 10 onto FD 11 after restoration.
    let same_frame_script = format!(
        r#"
exec 10>{w}/orig10
print -r -- "BEFORE" >&10
: 10>{w}/tmp1 11>{w}/tmp2
print -r -- "AFTER" >&10
print -r -- "LEAK11" >&11 2>/dev/null
local rc11=$?
exec 10>{w}/new10 11>{w}/new11
print -r -- "NEW10" >&10
print -r -- "NEW11" >&11
local rc_new11=$?
print -r -- "rc11=$rc11|rc_new11=$rc_new11"
"#
    );
    let r2 = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &same_frame_script])
        .output()
        .expect("run same-frame saved backup");
    assert!(
        r2.status.success() && String::from_utf8_lossy(&r2.stdout) == "rc11=1|rc_new11=0\n",
        "same-frame SavedBackup failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("orig10")).expect("read orig10"),
        "BEFORE\nAFTER\n"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("new10")).expect("read new10"),
        "NEW10\n"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("new11")).expect("read new11"),
        "NEW11\n"
    );

    // 3. Direct `opened == target_fd` (`3>out` when FD 3 is free): must clear FD_CLOEXEC for
    //    external commands AND close FD 3 on restore (no leaked open FD 3 after command).
    let direct_fd3_script = format!(
        r#"
python3 -c 'import os; os.write(3, b"DIRECT_FD3\n")' 3>{w}/fd3.out
local rc_ext=$?
print -r -- "LEAK3" >&3 2>/dev/null
local rc_after=$?
print -r -- "ext=$rc_ext|after=$rc_after"
"#
    );
    let r3 = Command::new(OSH_BIN)
        .args(["zsh", "-fc", &direct_fd3_script])
        .output()
        .expect("run direct fd3");
    assert!(
        r3.status.success() && String::from_utf8_lossy(&r3.stdout) == "ext=0|after=1\n",
        "direct fd3 failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r3.stdout),
        String::from_utf8_lossy(&r3.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("fd3.out")).expect("read fd3.out"),
        "DIRECT_FD3\n"
    );

    let remaining: Vec<_> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        remaining.is_empty(),
        "parent tempfiles leaked in wave26_saved_backup test: {remaining:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&work);
}
