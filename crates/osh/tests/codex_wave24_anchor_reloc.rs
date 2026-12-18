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
        .args(["-fc", &zpty_script])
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
        .args(["-f", hd_file.to_str().expect("utf8")])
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

    // 1. Consecutive `10>&- 11>&-` inside a function holding an outer `=(...)` anchor:
    //    SavedFdFrame::restore must never close the relocated anchor before parent cleanup.
    let consec_script = format!(
        r#"
TMPPREFIX={d}/cc
outer() {{
  : 10>&- 11>&-
  : 11>&- 10>&-
  print -r -- "PAYLOAD=$(<"$1")"
}}
outer =(print -n CONSEC_OK)
"#
    );
    let r1 = Command::new(OSH_BIN)
        .args(["-fc", &consec_script])
        .output()
        .expect("run consecutive close");
    assert!(
        r1.status.success() && String::from_utf8_lossy(&r1.stdout) == "PAYLOAD=CONSEC_OK\n",
        "consec failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );

    // 2. Variable-based redirections (`exec {fd}>&-` and `exec {copy}>&$afd`) in the SAME shell
    //    (targeting the exact live anchor FD without `2>/dev/null` reusing FD 10 for saved stderr!)
    //    must treat the anchor FD as closed (EBADF), never close/leak it, keep child forks at 0
    //    anchor hits, and let parent unlink cleanly.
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
  local phits=0 p
  for p in /proc/self/fd/*(N); do
    [[ "$p" -ef {d} ]] && (( phits++ ))
  done
  local chits=$(n=0; for p in /proc/self/fd/*(N); do [[ "$p" -ef {d} ]] && (( n++ )); done; print -r -- "$n")
  print -r -- "afd1=$fd|afd2=$afd2|close=$rc_close|dup=$rc_dup|phits=$phits|chits=$chits|copy=$copy|payload=$(<"$1")"
}}
check_va =(print -n VARALLOC_OK)
"#
    );
    let r2 = Command::new(OSH_BIN)
        .args(["-fc", &var_script])
        .output()
        .expect("run var_alloc");
    assert!(
        r2.status.success(),
        "var_alloc script failed: err={:?}",
        String::from_utf8_lossy(&r2.stderr)
    );
    let s2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        s2.contains("|close=1|dup=1|phits=1|chits=0|copy=|payload=VARALLOC_OK")
            && !s2.contains("afd1=|")
            && !s2.contains("afd2=|"),
        "unexpected var_alloc output: {s2:?} (stderr={:?})",
        String::from_utf8_lossy(&r2.stderr)
    );

    // 3. MULTIOS input (`pipe_r == target_fd`) and output (`pipe_w == target_fd`) when FDs 3..=9
    //    are occupied and relocating FD 10 frees FD 10 for `pipe_cloexec()`.
    let multio_in_script = format!(
        r#"
TMPPREFIX={d}/mi
exec 3</dev/null 4</dev/null 5</dev/null 6</dev/null 7</dev/null 8</dev/null 9</dev/null
read_mi() {{
  local data=$(cat <&10)
  print -r -- "DATA=${{data//$'\n'/,}}|PAYLOAD=$(<"$1")"
}}
read_mi =(print -n MI_OK) 10<{w}/in1 10<{w}/in2
"#
    );
    let r3 = Command::new(OSH_BIN)
        .args(["-fc", &multio_in_script])
        .output()
        .expect("run multio in");
    assert!(
        r3.status.success()
            && String::from_utf8_lossy(&r3.stdout) == "DATA=ALPHA,BETA|PAYLOAD=MI_OK\n",
        "multio_in failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r3.stdout),
        String::from_utf8_lossy(&r3.stderr)
    );

    // For output multios with FDs 3..=8 occupied (FD 9 free), `pipe_cloexec()` allocates
    // `pipe_r = 9, pipe_w = 10 == target_fd` right after FD 10 is relocated!
    let multio_out_script = format!(
        r#"
TMPPREFIX={d}/mo
exec 3</dev/null 4</dev/null 5</dev/null 6</dev/null 7</dev/null 8</dev/null
write_mo() {{
  print -r -- "MO_DATA" >&10
  print -r -- "PAYLOAD=$(<"$1")"
}}
write_mo =(print -n MO_OK) 10>{w}/out1 10>{w}/out2
"#
    );
    let r4 = Command::new(OSH_BIN)
        .args(["-fc", &multio_out_script])
        .output()
        .expect("run multio out");
    assert!(
        r4.status.success() && String::from_utf8_lossy(&r4.stdout) == "PAYLOAD=MO_OK\n",
        "multio_out failed: out={:?} err={:?}",
        String::from_utf8_lossy(&r4.stdout),
        String::from_utf8_lossy(&r4.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("out1")).expect("read out1"),
        "MO_DATA\n"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("out2")).expect("read out2"),
        "MO_DATA\n"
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
