//! End-to-end tests for host-only `osh inspect`, `osh exec`, and `osh agent` commands.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use osh::{JsonValue, parse_json};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn osh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_osh")
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("osh-agent-test-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_osh(args: &[&str], stdin_bytes: Option<&[u8]>) -> (i32, String, String) {
    let mut cmd = Command::new(osh_bin());
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn osh");
    if let Some(data) = stdin_bytes {
        let mut sin = child.stdin.take().expect("stdin pipe");
        sin.write_all(data).expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait osh");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn parse_single_json(stdout: &str) -> JsonValue {
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected single-line JSON, got: {stdout:?}");
    parse_json(lines[0]).unwrap_or_else(|e| panic!("invalid JSON {e}: {}", lines[0]))
}

#[test]
fn inspect_dialects_features_policy_and_errors() {
    let (code, stdout, _) = run_osh(
        &[
            "inspect",
            "--dialect",
            "dash",
            "-c",
            "echo \"$(cat /dev/null)\" | tee /tmp/x &",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(
        v.get("schema").and_then(JsonValue::as_str),
        Some("osh.inspect.v1")
    );
    assert_eq!(
        v.get("engine").and_then(JsonValue::as_str),
        Some("osh-rust")
    );
    assert_eq!(v.get("dialect").and_then(JsonValue::as_str), Some("dash"));
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(true));
    let feats = v.get("features").expect("features");
    assert_eq!(
        feats.get("has_cmd_subst").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        feats.get("has_pipeline").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        feats.get("has_background").and_then(JsonValue::as_bool),
        Some(true)
    );

    // Read from stdin + zsh network module policy violation.
    let (code, stdout, _) = run_osh(
        &["inspect", "--dialect", "zsh", "--no-network"],
        Some(b"zmodload zsh/net/tcp\n"),
    );
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        v.get("policy")
            .and_then(|p| p.get("allowed"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        v.get("features")
            .and_then(|f| f.get("has_network_access"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    // Syntax error returns exit 1 with valid JSON.
    let (code, stdout, _) = run_osh(&["inspect", "--dialect", "sh", "-c", "if true; then"], None);
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(v.get("dialect").and_then(JsonValue::as_str), Some("sh"));
    assert!(v.get("error").and_then(JsonValue::as_str).is_some());

    // Conflicting -c and --file returns exit 2.
    let (code, _, stderr) = run_osh(&["inspect", "-c", "echo hi", "--file", "/no/such"], None);
    assert_eq!(code, 2);
    assert!(!stderr.is_empty());

    // Missing --file returns exit 2.
    let (code, _, stderr) = run_osh(&["inspect", "--file", "/no/such/osh-agent-file"], None);
    assert_eq!(code, 2);
    assert!(!stderr.is_empty());

    // --file works.
    let dir = temp_dir("inspect-file");
    let script = dir.join("s.sh");
    std::fs::write(&script, b"echo ok > out.txt\n").expect("write script");
    let (code, stdout, _) = run_osh(
        &[
            "inspect",
            "--no-write-redir",
            "--file",
            script.to_str().expect("utf8 path"),
        ],
        None,
    );
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    assert_eq!(
        v.get("policy")
            .and_then(|p| p.get("allowed"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exec_large_streams_truncation_cwd_and_env_diff() {
    let dir = temp_dir("exec-env");
    let dir_s = dir.to_str().expect("utf8 path");

    // >128 KiB simultaneous stdout + stderr must not deadlock.
    let script = r#"
i=0
while [ "$i" -lt 2000 ]; do
  echo "stdout-line-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789-abcdef"
  echo "stderr-line-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789-abcdef" >&2
  i=$((i + 1))
done
"#;
    let (code, stdout, _) = run_osh(&["exec", "--dialect", "bash", "-c", script], None);
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(
        v.get("schema").and_then(JsonValue::as_str),
        Some("osh.exec.v1")
    );
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(0));
    let out_len = v
        .get("stdout")
        .and_then(JsonValue::as_str)
        .expect("stdout")
        .len();
    let err_len = v
        .get("stderr")
        .and_then(JsonValue::as_str)
        .expect("stderr")
        .len();
    assert!(out_len > 128 * 1024, "stdout len {out_len} <= 128 KiB");
    assert!(err_len > 128 * 1024, "stderr len {err_len} <= 128 KiB");
    assert_eq!(
        v.get("stdout_truncated").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        v.get("stderr_truncated").and_then(JsonValue::as_bool),
        Some(false)
    );

    // Truncation ceiling works.
    let (code, stdout, _) = run_osh(
        &[
            "exec",
            "--max-output",
            "10",
            "-c",
            "printf '0123456789abcdef'; printf 'ABCDEFGH' >&2",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(
        v.get("stdout").and_then(JsonValue::as_str),
        Some("0123456789")
    );
    assert_eq!(
        v.get("stdout_truncated").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        v.get("stderr").and_then(JsonValue::as_str),
        Some("ABCDEFGH")
    );
    assert_eq!(
        v.get("stderr_truncated").and_then(JsonValue::as_bool),
        Some(false)
    );

    // cwd & env diff (excluding `_`).
    let (code, stdout, _) = run_osh(
        &[
            "exec",
            "--cwd",
            dir_s,
            "--no-jit",
            "-c",
            "export AGENT_ADDED=yes; unset HOME; cd /; exit 5",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(5));
    assert_eq!(
        v.get("exit_requested").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(v.get("cwd").and_then(JsonValue::as_str), Some("/"));
    assert_eq!(
        v.get("env_changed")
            .and_then(|m| m.get("AGENT_ADDED"))
            .and_then(JsonValue::as_str),
        Some("yes")
    );
    assert!(v.get("env_changed").and_then(|m| m.get("_")).is_none());
    let unset = match v.get("env_unset") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    assert!(unset.contains(&"HOME"));

    // Invalid cwd returns exit 2.
    let (code, _, _) = run_osh(
        &["exec", "--cwd", "/no/such/osh-dir", "-c", "echo hi"],
        None,
    );
    assert_eq!(code, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exec_enforces_static_and_dynamic_policies() {
    let dir = temp_dir("exec-policy");
    let blocked_file = dir.join("blocked.txt");
    let blocked_s = blocked_file.to_str().expect("utf8 path");

    // Static fast-fail: --deny-cmd.
    let (code, stdout, _) = run_osh(&["exec", "--deny-cmd", "true", "-c", "/bin/true"], None);
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(126));
    assert!(v.get("policy_denied").and_then(JsonValue::as_str).is_some());

    // Dynamic --no-external via variable expansion, while builtin + function still work.
    let (code, stdout, _) = run_osh(
        &[
            "exec",
            "--no-external",
            "-c",
            "f() { echo fn_ok; }; f; c=/bin/echo; $c nope",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(126));
    assert_eq!(v.get("stdout").and_then(JsonValue::as_str), Some("fn_ok\n"));
    assert!(v.get("policy_denied").and_then(JsonValue::as_str).is_some());

    // Dynamic --no-write-redir via eval must not create file.
    let cmd = format!("eval 'echo bad > {blocked_s}'");
    let (code, stdout, _) = run_osh(&["exec", "--no-write-redir", "-c", &cmd], None);
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert!(v.get("policy_denied").and_then(JsonValue::as_str).is_some());
    assert!(!blocked_file.exists(), "blocked file must not be created");

    // Dynamic --no-network via zsh zmodload.
    let (code, stdout, _) = run_osh(
        &[
            "exec",
            "--dialect",
            "zsh",
            "--no-network",
            "-c",
            "m=zsh/net/tcp; zmodload $m",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert!(v.get("policy_denied").and_then(JsonValue::as_str).is_some());

    // --allow-cmd allows specified basename, denies others.
    let (code, stdout, _) = run_osh(
        &["exec", "--allow-cmd", "true", "-c", "true; /bin/false"],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(126));

    // exec builtin denied under --no-external does not replace process.
    let (code, stdout, _) = run_osh(&["exec", "--no-external", "-c", "exec /bin/true"], None);
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(126));

    // Applet mode must reject host-only flags.
    let (code, _, _) = run_osh(&["bash", "--no-external", "-c", "echo hi"], None);
    assert_eq!(code, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_persistent_session_stdin_fd_isolation_and_recovery() {
    let dir = temp_dir("agent-proto");
    let dir_s = dir.to_str().expect("utf8 path");

    let mut child = Command::new(osh_bin())
        .args(["agent", "--dialect", "bash", "--cwd", dir_s])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh agent");

    let mut sin = child.stdin.take().expect("stdin");
    let sout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(sout);

    let mut send = |line: &str| -> JsonValue {
        writeln!(sin, "{line}").expect("write req");
        sin.flush().expect("flush req");
        let mut resp = String::new();
        reader.read_line(&mut resp).expect("read resp");
        parse_json(resp.trim()).unwrap_or_else(|e| panic!("bad agent JSON {e}: {resp:?}"))
    };

    // hello
    let r = send(r#"{"id":1,"op":"hello"}"#);
    assert_eq!(
        r.get("schema").and_then(JsonValue::as_str),
        Some("osh.agent.v1")
    );
    assert_eq!(r.get("id").and_then(JsonValue::as_i64), Some(1));
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        r.get("engine").and_then(JsonValue::as_str),
        Some("osh-rust")
    );

    // persistent state across turns: export + func + alias + cd
    let r = send(
        r#"{"id":2,"op":"exec","command":"export PERSIST_VAR=42; myfn() { echo hi:$PERSIST_VAR; }; alias myal='echo aliased'; cd /"}"#,
    );
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(r.get("cwd").and_then(JsonValue::as_str), Some("/"));
    assert_eq!(
        r.get("env_changed")
            .and_then(|m| m.get("PERSIST_VAR"))
            .and_then(JsonValue::as_str),
        Some("42")
    );

    // stdin payload + child FD isolation (cat reads only supplied stdin, not proto pipe).
    let r = send(r#"{"id":3,"op":"exec","command":"myfn; cat","stdin":"from-json\n"}"#);
    assert_eq!(
        r.get("stdout").and_then(JsonValue::as_str),
        Some("hi:42\nfrom-json\n")
    );

    // exit 7 must not kill agent server.
    let r = send(r#"{"id":4,"op":"exec","command":"exit 7"}"#);
    assert_eq!(r.get("exit_code").and_then(JsonValue::as_i64), Some(7));
    assert_eq!(
        r.get("exit_requested").and_then(JsonValue::as_bool),
        Some(true)
    );

    // state includes functions, aliases, env.
    let r = send(r#"{"id":5,"op":"state","include_env":true}"#);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(r.get("cwd").and_then(JsonValue::as_str), Some("/"));
    assert_eq!(
        r.get("env")
            .and_then(|m| m.get("PERSIST_VAR"))
            .and_then(JsonValue::as_str),
        Some("42")
    );
    assert!(
        r.get("env").and_then(|m| m.get("_")).is_none(),
        "state env must omit _"
    );
    let funcs = match r.get("functions") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    assert!(funcs.contains(&"myfn"));
    let aliases = match r.get("aliases") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    assert!(aliases.contains(&"myal"));

    // inspect op works over agent protocol.
    let r = send(r#"{"id":"insp","op":"inspect","command":"echo hi > out"}"#);
    assert_eq!(r.get("id").and_then(JsonValue::as_str), Some("insp"));
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        r.get("features")
            .and_then(|f| f.get("has_write_redir"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    // malformed JSON and unknown op recover cleanly.
    let r = send("{not json");
    assert_eq!(r.get("op").and_then(JsonValue::as_str), Some("error"));
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(false));

    let r = send(r#"{"id":6,"op":"bogus"}"#);
    assert_eq!(r.get("id").and_then(JsonValue::as_i64), Some(6));
    assert_eq!(r.get("op").and_then(JsonValue::as_str), Some("error"));
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(false));

    // reset restores initial cwd and clears session mutations.
    let r = send(r#"{"id":7,"op":"reset"}"#);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    let r = send(r#"{"id":8,"op":"state","include_env":true}"#);
    assert_eq!(
        r.get("env").and_then(|m| m.get("PERSIST_VAR")),
        None,
        "reset must clear exported PERSIST_VAR"
    );
    assert_eq!(
        r.get("functions").and_then(|f| match f {
            JsonValue::Array(a) => Some(a.len()),
            _ => None,
        }),
        Some(0)
    );

    // close exits 0 cleanly.
    let r = send(r#"{"id":9,"op":"close"}"#);
    assert_eq!(r.get("op").and_then(JsonValue::as_str), Some("close"));
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));

    drop(sin);
    let status = child.wait().expect("wait agent");
    assert_eq!(status.code(), Some(0));

    let _ = std::fs::remove_dir_all(&dir);
}
