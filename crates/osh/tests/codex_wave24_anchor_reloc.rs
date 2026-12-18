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
