#![forbid(unsafe_code)]

//! Wave 3 integration tests covering persistent per-FD seekable buffered `read`,
//! `TempEnv` recycling, and scoped `OPTIND` `getopts` cursor semantics.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn osh() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_osh"));
    cmd.env("OSH_NO_CACHE", "1");
    cmd
}

fn run_osh(args: &[&str]) -> Output {
    osh()
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute osh")
}

fn temp_file(name: &str, contents: &[u8]) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-wave3-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(name);
    fs::write(&path, contents).expect("write temp file");
    path
}

fn remove_temp_file(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn getopts_recursive_local_optind_matches_bash() {
    let script = r#"
f() {
    typeset OPTIND=1
    typeset opt
    while getopts ":abcxyz" opt; do
        echo "opt: $opt"
        if [[ $opt = y ]]; then f -abc; fi
    done
}
f -xyz
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "opt: x\nopt: y\nopt: a\nopt: b\nopt: c\nopt: z\n"
    );
}

#[test]
fn getopts_same_scope_optind_reset_mid_word() {
    let script = r#"
set -- -xy
getopts "xy" a; echo "1:$a:$OPTIND"
OPTIND=1
getopts "xy" a; echo "2:$a:$OPTIND"
getopts "xy" a; echo "3:$a:$OPTIND"
"#;
    for dialect in ["bash", "posix", "zsh"] {
        let out = run_osh(&["--dialect", dialect, "-c", script]);
        assert!(
            out.status.success(),
            "dialect={dialect} stderr={:?}",
            out.stderr
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("1:x:1\n2:x:1\n3:y:"),
            "dialect={dialect} stdout={stdout:?}"
        );
    }
}

#[test]
fn buffered_read_interleaves_with_cat_dup2_and_pipe() {
    let mut data = String::new();
    for i in 1..=400 {
        data.push_str(&format!("row-{i:03} val-{i}\n"));
    }
    let path = temp_file("rows.txt", data.as_bytes());
    let path_s = path.to_str().expect("utf8 path");

    // 1. Read 3 lines via buffered read, then hand fd off to external `cat`.
    let script = format!(
        r#"{{
  IFS= read -r l1
  IFS= read -r l2
  IFS= read -r l3
  printf '%s|%s|%s\n' "$l1" "$l2" "$l3"
  cat
}} < "{path_s}""#
    );
    let out = run_osh(&["--dialect=posix", "-c", &script]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    assert_eq!(
        lines.next(),
        Some("row-001 val-1|row-002 val-2|row-003 val-3")
    );
    assert_eq!(lines.next(), Some("row-004 val-4"));
    assert_eq!(lines.count(), 396);

    // 2. Non-raw read with line continuations across buffered chunks and dup fd.
    let cont = format!(
        r#"exec 3< "{path_s}"
IFS= read -r -u 3 first
exec 4<&3
IFS= read -r -u 4 second
exec 3<&- 4<&-
printf '%s|%s\n' "$first" "$second""#
    );
    let out = run_osh(&["-fc", &cont]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "row-001 val-1|row-002 val-2\n"
    );

    // 3. Pipe stdin (non-seekable) still works cleanly.
    let mut child = osh()
        .args([
            "--dialect=posix",
            "-c",
            r#"n=0; while IFS= read -r line; do n=$((n+1)); last="$line"; done; printf '%s:%s\n' "$n" "$last""#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh");
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(b"p1\np2\np3\n")
            .expect("write");
    }
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "3:p3\n");

    remove_temp_file(&path);
}

#[test]
fn child_buffered_read_flushes_inherited_stdin_offset_on_exit() {
    let osh_bin = env!("CARGO_BIN_EXE_osh");
    let child_script = temp_file(
        "child.sh",
        b"IFS= read -r line\nprintf 'child=%s\\n' \"$line\"\n",
    );
    let parent_content = format!(
        "echo before\nOSH_NO_CACHE=1 \"{osh_bin}\" --dialect=bash \"{}\"\nfor_child_line\necho after\n",
        child_script.to_str().expect("utf8 path")
    );
    let parent_script = temp_file("parent.sh", parent_content.as_bytes());
    let file = fs::File::open(&parent_script).expect("open parent script");
    let out = osh()
        .args(["--dialect=bash"])
        .stdin(Stdio::from(file))
        .output()
        .expect("run parent osh");
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "before\nchild=for_child_line\nafter\n"
    );
    remove_temp_file(&child_script);
    remove_temp_file(&parent_script);
}
