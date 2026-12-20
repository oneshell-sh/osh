#![forbid(unsafe_code)]

//! Wave 2 maturity and performance integration tests covering buffered seekable `read`,
//! Zsh spaced `{var}` redirection, `eval --`, Bash CLI `-O`/`+O`, and `complete`/`compopt`.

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
    let dir = std::env::temp_dir().join(format!("osh-wave2-{}-{nanos}", std::process::id()));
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
fn buffered_read_seekable_file_and_cursor_handoff() {
    let mut data = String::new();
    for i in 1..=250 {
        data.push_str(&format!("line-{i:03}  value-{i}\n"));
    }
    let path = temp_file("lines.txt", data.as_bytes());
    let path_s = path.to_str().expect("utf8 path");

    // Empty IFS fast path + external `cat` reading the exact remaining bytes after 5 reads.
    let script = format!(
        r#"n=0
while [ "$n" -lt 5 ] && IFS= read -r line; do
  printf '%s\n' "$line"
  n=$((n + 1))
done < "{path_s}"
"#
    );
    let out = run_osh(&["--dialect=posix", "-c", &script]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 5);
    assert!(stdout.starts_with("line-001  value-1\n"));

    // Mid-loop external `cat` inside a single redirected block must start exactly at line 6.
    let handoff = format!(
        r#"{{
  i=0
  while [ "$i" -lt 5 ]; do
    IFS= read -r line || exit 1
    i=$((i + 1))
  done
  printf 'after=%s\n' "$line"
  cat
}} < "{path_s}""#
    );
    let out = run_osh(&["--dialect=posix", "-c", &handoff]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    assert_eq!(lines.next(), Some("after=line-005  value-5"));
    assert_eq!(lines.next(), Some("line-006  value-6"));
    assert_eq!(lines.count(), 244);

    // Default IFS splitting across all 250 lines.
    let split = format!(
        r#"count=0
while read -r a b; do
  count=$((count + 1))
  last="$a:$b"
done < "{path_s}"
printf '%s %s\n' "$count" "$last""#
    );
    let out = run_osh(&["--dialect=posix", "-c", &split]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "250 line-250:value-250\n"
    );

    // Custom delimiter `-d :` and backslash continuation (non-`-r`).
    let custom = temp_file("custom.txt", b"alpha:be\\\nta:gamma\nnext");
    let custom_s = custom.to_str().expect("utf8 path");
    let out = run_osh(&[
        "--dialect=bash",
        "-c",
        &format!(
            r#"{{ read -d : a; read -d : b; read -d '' c; printf '<%s>|<%s>|<%s>\n' "$a" "$b" "$c"; }} < "{custom_s}""#
        ),
    ]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "<alpha>|<beta>|<gamma\nnext>\n"
    );

    remove_temp_file(&path);
    remove_temp_file(&custom);
}

#[test]
fn read_non_seekable_pipe_stdin() {
    let mut child = osh()
        .args([
            "--dialect=posix",
            "-c",
            r#"while IFS= read -r line; do printf '[%s]\n' "$line"; done"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().expect("piped stdin");
        stdin.write_all(b"one\ntwo\nthree\n").expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait osh");
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[one]\n[two]\n[three]\n"
    );
}

#[test]
fn zsh_spaced_var_alloc_redir_matches_dialect_rules() {
    let out = run_osh(&[
        "-fc",
        r#"exec {_fd} </dev/null; print "ok=$_fd"; exec {_fd}>&-; echo {a} >/dev/null; print "out=$a""#,
    ]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "stdout={stdout:?}");
    let fd1: i32 = lines[0]
        .strip_prefix("ok=")
        .expect("ok=")
        .parse()
        .expect("numeric fd");
    assert!(fd1 >= 10, "expected allocated fd >= 10, got {fd1}");
    // Matches Zsh 5.9.2: `echo {a} >/dev/null` allocates `a` without redirecting stdout.
    assert_eq!(lines[1], "");
    let fd2: i32 = lines[2]
        .strip_prefix("out=")
        .expect("out=")
        .parse()
        .expect("numeric fd");
    assert!(fd2 >= 10, "expected allocated fd >= 10, got {fd2}");

    let bash_out = run_osh(&["--dialect=bash", "-c", "exec {_fd} </dev/null"]);
    assert!(
        !bash_out.status.success(),
        "bash must reject spaced {{_fd}} </dev/null"
    );
}

#[test]
fn eval_option_terminator_and_bash_cli_shopt_flag() {
    for dialect in ["zsh", "posix", "bash"] {
        let out = run_osh(&[
            "--dialect",
            dialect,
            "-c",
            "eval -- 'x=ok'; eval --; echo $x",
        ]);
        assert!(
            out.status.success(),
            "dialect={dialect} stderr={:?}",
            out.stderr
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    let zsh_dash = run_osh(&["-fc", "eval - 'y=zsh'; eval -; print $y"]);
    assert!(zsh_dash.status.success(), "stderr={:?}", zsh_dash.stderr);
    assert_eq!(String::from_utf8_lossy(&zsh_dash.stdout), "zsh\n");

    let ok_shopt = run_osh(&[
        "--dialect=bash",
        "-O",
        "extglob",
        "+O",
        "nocaseglob",
        "-c",
        "shopt -q extglob && ! shopt -q nocaseglob && echo shopt_ok",
    ]);
    assert!(ok_shopt.status.success(), "stderr={:?}", ok_shopt.stderr);
    assert_eq!(String::from_utf8_lossy(&ok_shopt.stdout), "shopt_ok\n");

    let bad_shopt = run_osh(&["--dialect=bash", "-O", "not_a_real_shopt", "-c", ":"]);
    assert_eq!(bad_shopt.status.code(), Some(2));
}

#[test]
fn bash_complete_and_compopt_round_trip() {
    let script = r#"
complete -A stopped -P '"%' -S '"' bg
complete -F _my_fn -o default -o bashdefault foo bar
complete -D -F _def_fn
complete -p
compopt -o nospace foo
complete -p foo
compopt +o default foo
complete -p foo
complete -r bg
complete -p bg; echo "missing_rc=$?"
compopt -o invalid_opt foo; echo "bad_opt_rc=$?"
"#;
    let out = run_osh(&["--dialect=bash", "-c", script]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("complete -o bashdefault -o default -F _my_fn foo\n"));
    assert!(stdout.contains("complete -o bashdefault -o default -F _my_fn bar\n"));
    assert!(stdout.contains("complete -A stopped -P '\"%' -S '\"' bg\n"));
    assert!(stdout.contains("complete -F _def_fn -D\n"));
    assert!(stdout.contains("complete -o bashdefault -o default -o nospace -F _my_fn foo\n"));
    assert!(stdout.contains("complete -o bashdefault -o nospace -F _my_fn foo\n"));
    assert!(stdout.contains("missing_rc=1\n"));
    assert!(stdout.contains("bad_opt_rc=2\n"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("complete: bg: no completion specification"));
    assert!(stderr.contains("compopt: invalid_opt: invalid option name"));
}

#[test]
fn real_bash_completion_parses_and_sources_cleanly() {
    let bc = Path::new("/usr/share/bash-completion/bash_completion");
    if !bc.exists() {
        return;
    }
    let parse_out = run_osh(&[
        "--dialect=bash",
        "-O",
        "extglob",
        "-n",
        "/usr/share/bash-completion/bash_completion",
    ]);
    assert!(
        parse_out.status.success(),
        "parse stderr={}",
        String::from_utf8_lossy(&parse_out.stderr)
    );
    assert!(
        parse_out.stderr.is_empty(),
        "parse stderr={}",
        String::from_utf8_lossy(&parse_out.stderr)
    );

    let src_out = run_osh(&[
        "--dialect=bash",
        "-c",
        "source /usr/share/bash-completion/bash_completion",
    ]);
    assert!(
        src_out.status.success(),
        "source stderr={}",
        String::from_utf8_lossy(&src_out.stderr)
    );
    assert!(
        src_out.stderr.is_empty(),
        "source stderr={}",
        String::from_utf8_lossy(&src_out.stderr)
    );
}

#[test]
fn zsh_prompt_m_prefers_host_env_var() {
    let out = osh()
        .env("HOST", "fakehost.example")
        .args(["-fc", r#"print -P "%m %M""#])
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute osh");
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "fakehost fakehost.example\n"
    );
}

#[test]
fn bash_enable_ps_lists_only_special_builtins() {
    let out = run_osh(&["--dialect=bash", "-c", "enable -ps"]);
    assert!(out.status.success(), "stderr={:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("enable eval\n"), "stdout={stdout:?}");
    assert!(!stdout.contains("enable complete\n"), "stdout={stdout:?}");
    assert!(!stdout.contains("enable echo\n"), "stdout={stdout:?}");
}
