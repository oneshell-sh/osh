//! End-to-end v2 tests for `osh inspect`, `osh exec`, and `osh agent`.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use osh::{JsonValue, parse_json};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn osh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_osh")
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("osh-agent-v2-{tag}-{}-{seq}", std::process::id()));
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

fn command_heads(v: &JsonValue) -> Vec<&str> {
    match v.get("commands") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(|c| c.get("head").and_then(JsonValue::as_str))
            .collect(),
        _ => Vec::new(),
    }
}

fn str_array(v: &JsonValue, key: &str) -> Vec<String> {
    match v.get(key) {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(JsonValue::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn pid_is_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    let Ok(stat) = std::fs::read_to_string(stat_path) else {
        return false;
    };
    if let Some(end) = stat.rfind(')') {
        let rest = stat[end + 1..].trim_start();
        if rest.starts_with('Z') {
            return false;
        }
    }
    true
}

#[test]
fn inspect_emits_commands_in_preorder() {
    let (code, stdout, _) = run_osh(&["inspect", "--dialect=bash", "-c", "echo $(ls -la)"], None);
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(command_heads(&v), vec!["echo", "ls"]);

    let (code, stdout, _) = run_osh(
        &["inspect", "--dialect=bash", "-c", "diff <(echo a) >(cat)"],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(command_heads(&v), vec!["diff", "echo", "cat"]);
}

#[test]
fn standardized_denial_messages_flag_forms_and_help() {
    for sub in ["inspect", "exec", "agent"] {
        for flag in ["--help", "-h"] {
            let (code, stdout, _) = run_osh(&[sub, flag], None);
            assert_eq!(code, 0, "{sub} {flag} should exit 0");
            assert!(stdout.contains("Usage: osh"), "{sub} {flag}: {stdout}");
        }
    }

    // Empty --flag= must exit 2.
    for bad in [
        &["inspect", "--dialect="][..],
        &["exec", "--cwd="][..],
        &["exec", "--max-output="][..],
        &["exec", "--timeout-ms="][..],
        &["exec", "--truncate="][..],
        &["exec", "--allow-cmd="][..],
        &["exec", "--deny-cmd="][..],
        &["exec", "--allow-write-dir="][..],
        &["exec", "--env="][..],
        &["exec", "--file="][..],
        &["exec", "--env", "NO_EQUALS"][..],
        &["exec", "--env", "=val"][..],
    ] {
        let (code, _, stderr) = run_osh(bad, None);
        assert_eq!(code, 2, "expected exit 2 for {bad:?}, stderr={stderr}");
    }

    let (code, stdout, _) = run_osh(&["inspect", "--no-external", "-c", "/bin/ls"], None);
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    let viols = str_array(v.get("policy").expect("policy"), "violations");
    assert!(
        viols
            .iter()
            .any(|s| s == "external commands disabled: /bin/ls"),
        "got {viols:?}"
    );

    let (code, stdout, _) = run_osh(&["inspect", "--deny-cmd=rm", "-c", "rm foo"], None);
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    let viols = str_array(v.get("policy").expect("policy"), "violations");
    assert!(
        viols.iter().any(|s| s == "command denied: rm"),
        "got {viols:?}"
    );

    let (code, stdout, _) = run_osh(&["inspect", "--allow-cmd=echo", "-c", "/bin/cat foo"], None);
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    let viols = str_array(v.get("policy").expect("policy"), "violations");
    assert!(
        viols.iter().any(|s| s == "command not allowed: /bin/cat"),
        "got {viols:?}"
    );

    let (code, stdout, _) = run_osh(
        &[
            "inspect",
            "--dialect=zsh",
            "--no-network",
            "-c",
            "zmodload zsh/net/tcp",
        ],
        None,
    );
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    let viols = str_array(v.get("policy").expect("policy"), "violations");
    assert!(
        viols
            .iter()
            .any(|s| s == "network module denied: zsh/net/tcp"),
        "got {viols:?}"
    );

    let (code, stdout, _) = run_osh(
        &[
            "exec",
            "--dialect=zsh",
            "--no-network",
            "-c",
            "m=zsh/net/tcp; zmodload $m",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(
        v.get("policy_denied").and_then(JsonValue::as_str),
        Some("network module denied: zsh/net/tcp")
    );
}

#[test]
fn timeout_aborts_tight_loop_and_kills_child_tree() {
    let start = Instant::now();
    let (code, stdout, _) = run_osh(
        &["exec", "--timeout-ms=150", "-c", "while true; do :; done"],
        None,
    );
    let elapsed = start.elapsed();
    assert_eq!(code, 0);
    assert!(elapsed < Duration::from_secs(2), "loop took {elapsed:?}");
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(v.get("timed_out").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(124));
    assert_eq!(
        v.get("error").and_then(JsonValue::as_str),
        Some("command timed out after 150ms")
    );

    // Child process + grandchild sleep 30 must be terminated without orphans.
    let dir = temp_dir("timeout-child");
    let pid_file = dir.join("child.pid");
    let pid_s = pid_file.to_str().expect("utf8");
    let cmd = format!("sh -c 'sleep 30 & echo $! > {pid_s}; wait'");
    let start = Instant::now();
    let (code, stdout, _) = run_osh(&["exec", "--timeout-ms", "200", "-c", &cmd], None);
    let elapsed = start.elapsed();
    assert_eq!(code, 0);
    assert!(elapsed < Duration::from_secs(2), "child took {elapsed:?}");
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("timed_out").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(124));

    if let Ok(raw) = std::fs::read_to_string(&pid_file)
        && let Ok(pid) = raw.trim().parse::<u32>()
    {
        for _ in 0..20 {
            if !pid_is_alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !pid_is_alive(pid),
            "orphan grandchild pid {pid} still alive"
        );
    }

    // Command substitution timeout.
    let start = Instant::now();
    let (code, stdout, _) = run_osh(&["exec", "--timeout-ms=150", "-c", "x=$(sleep 30)"], None);
    assert_eq!(code, 0);
    assert!(start.elapsed() < Duration::from_secs(2));
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("timed_out").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(v.get("exit_code").and_then(JsonValue::as_i64), Some(124));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn allow_write_dir_enforces_boundary_dotdot_and_symlink() {
    let dir = temp_dir("allow-write");
    let ws = dir.join("ws");
    let ws2 = dir.join("ws2");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&ws).expect("ws");
    std::fs::create_dir_all(&ws2).expect("ws2");
    std::fs::create_dir_all(&outside).expect("outside");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, ws.join("link_out")).expect("symlink");

    let ws_s = ws.to_str().expect("utf8");
    let ws2_s = ws2.to_str().expect("utf8");
    let outside_s = outside.to_str().expect("utf8");

    // Inside allowed dir succeeds.
    let (code, stdout, _) = run_osh(
        &[
            "exec",
            "--cwd",
            ws_s,
            "--allow-write-dir",
            ws_s,
            "-c",
            "echo ok > inside.txt",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(v.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        std::fs::read_to_string(ws.join("inside.txt")).expect("read inside"),
        "ok\n"
    );

    // Outside, prefix collision, dotdot escape, and symlink escape are all denied.
    for (label, target) in [
        ("outside", format!("{outside_s}/a.txt")),
        ("prefix", format!("{ws2_s}/b.txt")),
        ("dotdot", "../ws2/c.txt".to_owned()),
        ("symlink", "link_out/d.txt".to_owned()),
    ] {
        let cmd = format!("echo bad > '{target}'");
        let (code, stdout, _) = run_osh(
            &[
                "exec",
                "--cwd",
                ws_s,
                &format!("--allow-write-dir={ws_s}"),
                "-c",
                &cmd,
            ],
            None,
        );
        assert_eq!(code, 0, "{label}");
        let v = parse_single_json(&stdout);
        assert_eq!(
            v.get("ok").and_then(JsonValue::as_bool),
            Some(false),
            "{label}"
        );
        let denied = v
            .get("policy_denied")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        assert!(
            denied.starts_with("write outside allowed dirs:"),
            "{label}: got {denied:?}"
        );
    }
    assert!(!outside.join("a.txt").exists());
    assert!(!ws2.join("b.txt").exists());
    assert!(!ws2.join("c.txt").exists());
    assert!(!outside.join("d.txt").exists());

    // Static inspect also checks --allow-write-dir.
    let (code, stdout, _) = run_osh(
        &[
            "inspect",
            "--allow-write-dir",
            ws_s,
            "-c",
            &format!("echo bad > {outside_s}/static.txt"),
        ],
        None,
    );
    assert_eq!(code, 1);
    let v = parse_single_json(&stdout);
    let viols = str_array(v.get("policy").expect("policy"), "violations");
    assert!(
        viols
            .iter()
            .any(|s| s.starts_with("write outside allowed dirs:")),
        "got {viols:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clear_env_override_truncate_modes_and_spawn_audit() {
    let (code, stdout, _) = run_osh(
        &[
            "exec",
            "--clear-env",
            "--env",
            "FOO=bar",
            "--env=BAZ=qux",
            "-c",
            "printf '%s:%s:%s' \"$FOO\" \"$BAZ\" \"${PATH:-unset}\"",
        ],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(
        v.get("stdout").and_then(JsonValue::as_str),
        Some("bar:qux:unset")
    );

    // Truncation modes + exact byte counts.
    let payload = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let cmd = format!("printf '{payload}'; printf 'abcdefghijkl' >&2");
    let (code, stdout, _) = run_osh(
        &["exec", "--max-output=50", "--truncate=tail", "-c", &cmd],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    assert_eq!(
        v.get("stdout_bytes").and_then(JsonValue::as_u64),
        Some(payload.len() as u64)
    );
    assert_eq!(v.get("stderr_bytes").and_then(JsonValue::as_u64), Some(12));
    assert_eq!(
        v.get("stdout").and_then(JsonValue::as_str),
        Some(&payload[payload.len() - 50..])
    );

    let (code, stdout, _) = run_osh(
        &["exec", "--max-output=50", "--truncate=middle", "-c", &cmd],
        None,
    );
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    let mid = v.get("stdout").and_then(JsonValue::as_str).expect("stdout");
    assert!(mid.len() <= 50, "len={} text={mid:?}", mid.len());
    assert!(mid.contains("... [truncated "));
    assert!(mid.starts_with("0123"));
    assert!(mid.ends_with("6789"));

    // Spawn audit records resolved executable path.
    let (code, stdout, _) = run_osh(&["exec", "-c", "/bin/true"], None);
    assert_eq!(code, 0);
    let v = parse_single_json(&stdout);
    let spawned = str_array(&v, "spawned");
    assert!(
        spawned.iter().any(|p| p.ends_with("/true")),
        "expected resolved true path in {spawned:?}"
    );
}

#[test]
fn agent_snapshots_per_turn_overrides_and_fast_env_epoch() {
    let dir = temp_dir("agent-v2");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub");
    let dir_s = dir.to_str().expect("utf8");
    let sub_s = sub.to_str().expect("utf8");

    let mut child = Command::new(osh_bin())
        .args(["agent", "--dialect=bash", "--cwd", dir_s])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn osh agent");

    let mut sin = child.stdin.take().expect("stdin");
    let sout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(sout);
    let mut send = |line: &str| -> JsonValue {
        writeln!(sin, "{line}").expect("write");
        sin.flush().expect("flush");
        let mut resp = String::new();
        reader.read_line(&mut resp).expect("read");
        parse_json(resp.trim()).unwrap_or_else(|e| panic!("bad JSON {e}: {resp:?}"))
    };

    // hello lists v2 capabilities.
    let r = send(r#"{"id":1,"op":"hello"}"#);
    let caps = str_array(&r, "capabilities");
    for expected in ["timeout", "truncate", "snapshot", "audit"] {
        assert!(
            caps.iter().any(|c| c == expected),
            "missing {expected} in {caps:?}"
        );
    }

    // Mutate state and snapshot it.
    let r = send(r#"{"id":2,"op":"exec","command":"export KEEP=v1; f() { echo snap_fn; }"}"#);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    let r = send(r#"{"id":3,"op":"snapshot","name":"base"}"#);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(r.get("snapshot_count").and_then(JsonValue::as_u64), Some(1));

    let r = send(r#"{"id":4,"op":"snapshots"}"#);
    assert_eq!(str_array(&r, "snapshots"), vec!["base"]);

    // No env change turn returns empty diff.
    let r = send(r#"{"id":5,"op":"exec","command":"echo quiet"}"#);
    assert_eq!(r.get("stdout").and_then(JsonValue::as_str), Some("quiet\n"));
    assert_eq!(
        r.get("env_unset").and_then(|v| match v {
            JsonValue::Array(a) => Some(a.len()),
            _ => None,
        }),
        Some(0)
    );
    assert_eq!(
        r.get("env_changed").and_then(|v| match v {
            JsonValue::Object(m) => Some(m.len()),
            _ => None,
        }),
        Some(0)
    );

    // Per-turn env override is temporary and cwd/timeout_ms/truncate overrides apply.
    let req = format!(
        r#"{{"id":6,"op":"exec","cwd":"{sub_s}","env":{{"TEMP_ENV":"only_here"}},"command":"printf '%s|%s' \"$TEMP_ENV\" \"$(pwd)\""}}"#
    );
    let r = send(&req);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    let out = r.get("stdout").and_then(JsonValue::as_str).expect("stdout");
    assert!(out.starts_with("only_here|"), "got {out:?}");
    let r = send(r#"{"id":7,"op":"exec","command":"printf '%s' \"${TEMP_ENV:-gone}\""}"#);
    assert_eq!(r.get("stdout").and_then(JsonValue::as_str), Some("gone"));

    // Per-turn timeout_ms and truncate.
    let r = send(r#"{"id":8,"op":"exec","timeout_ms":120,"command":"while true; do :; done"}"#);
    assert_eq!(r.get("timed_out").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(r.get("exit_code").and_then(JsonValue::as_i64), Some(124));

    let r = send(
        r#"{"id":9,"op":"exec","max_output":8,"truncate":"tail","command":"printf '0123456789ABCDEF'"}"#,
    );
    assert_eq!(
        r.get("stdout").and_then(JsonValue::as_str),
        Some("89ABCDEF")
    );
    assert_eq!(r.get("stdout_bytes").and_then(JsonValue::as_u64), Some(16));

    // Mutate and restore snapshot.
    let _ = send(r#"{"id":10,"op":"exec","command":"export KEEP=v2; unset -f f; cd /"}"#);
    let r = send(r#"{"id":11,"op":"restore","name":"base"}"#);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    let r = send(r#"{"id":12,"op":"exec","command":"printf '%s:' \"$KEEP\"; f"}"#);
    assert_eq!(
        r.get("stdout").and_then(JsonValue::as_str),
        Some("v1:snap_fn\n")
    );

    let r = send(r#"{"id":13,"op":"restore","name":"missing"}"#);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert_eq!(
        r.get("error").and_then(JsonValue::as_str),
        Some("unknown snapshot: missing")
    );

    // reset clears snapshots.
    let r = send(r#"{"id":14,"op":"reset"}"#);
    assert_eq!(r.get("ok").and_then(JsonValue::as_bool), Some(true));
    let r = send(r#"{"id":15,"op":"snapshots"}"#);
    assert!(str_array(&r, "snapshots").is_empty());

    let _ = send(r#"{"id":16,"op":"close"}"#);
    drop(sin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}
