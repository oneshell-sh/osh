//! End-to-end tests for native multi-shell `osh mcp` and removed legacy host CLI commands.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use osh::{JsonValue, parse_json};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn osh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_osh")
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("osh-mcp-e2e-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::canonicalize(&dir).expect("canonicalize temp dir")
}

fn run_osh(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(osh_bin())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run osh");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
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
    if let Some(end) = stat.rfind(')')
        && stat[end + 1..].trim_start().starts_with('Z')
    {
        return false;
    }
    true
}

struct McpDriver {
    child: Child,
    stdin: Option<ChildStdin>,
    reader: BufReader<ChildStdout>,
    next_id: i64,
}

impl McpDriver {
    fn spawn(extra_args: &[&str]) -> Self {
        let mut child = Command::new(osh_bin())
            .arg("mcp")
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn osh mcp");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout");
        let mut drv = Self {
            child,
            stdin,
            reader: BufReader::new(stdout),
            next_id: 1,
        };
        let init = drv.request(
            "initialize",
            r#"{"protocolVersion":"2025-03-26","capabilities":{}}"#,
        );
        assert!(init.get("result").is_some(), "init failed: {init:?}");
        drv.notify("notifications/initialized");
        drv
    }

    fn send_raw(&mut self, line: &str) {
        let sin = self.stdin.as_mut().expect("stdin open");
        writeln!(sin, "{line}").expect("write");
        sin.flush().expect("flush");
    }

    fn notify(&mut self, method: &str) {
        self.send_raw(&format!(r#"{{"jsonrpc":"2.0","method":"{method}"}}"#));
    }

    fn read_next_json(&mut self) -> JsonValue {
        let mut resp = String::new();
        let n = self.reader.read_line(&mut resp).expect("read");
        assert!(n > 0, "unexpected EOF reading MCP output");
        parse_json(resp.trim()).unwrap_or_else(|e| panic!("bad JSON {e}: {resp:?}"))
    }

    fn send_request_async(&mut self, method: &str, params_json: &str) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let line =
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params_json}}}"#);
        self.send_raw(&line);
        id
    }

    fn send_call_async(&mut self, name: &str, args_json: &str) -> i64 {
        let params = format!(r#"{{"name":"{name}","arguments":{args_json}}}"#);
        self.send_request_async("tools/call", &params)
    }

    fn request(&mut self, method: &str, params_json: &str) -> JsonValue {
        let id = self.send_request_async(method, params_json);
        let v = self.read_next_json();
        assert_eq!(v.get("id").and_then(JsonValue::as_i64), Some(id));
        v
    }

    fn call_raw(&mut self, name: &str, args_json: &str) -> (bool, JsonValue) {
        let params = format!(r#"{{"name":"{name}","arguments":{args_json}}}"#);
        let resp = self.request("tools/call", &params);
        let result = resp.get("result").expect("tool result");
        let is_err = result
            .get("isError")
            .and_then(JsonValue::as_bool)
            .expect("isError");
        let sc = result
            .get("structuredContent")
            .expect("structuredContent")
            .clone();
        assert!(sc.get("schema").is_none(), "residue schema in {sc:?}");
        assert!(sc.get("id").is_none(), "residue id in {sc:?}");
        assert!(sc.get("op").is_none(), "residue op in {sc:?}");
        (is_err, sc)
    }

    fn close(mut self) -> i32 {
        drop(self.stdin.take());
        self.child.wait().expect("wait").code().unwrap_or(-1)
    }
}

#[test]
fn cli_surface_removed_commands_help_and_applet_purity() {
    // Removed legacy top-level commands exit 2.
    for removed in ["inspect", "exec", "agent"] {
        let (code, _, stderr) = run_osh(&[removed]);
        assert_eq!(code, 2, "osh {removed} should exit 2");
        assert!(!stderr.is_empty(), "expected error message for {removed}");
    }

    // osh help lists mcp and omits inspect/exec/agent.
    let (code, help_out, _) = run_osh(&["help"]);
    assert_eq!(code, 0);
    assert!(help_out.contains("mcp"), "help missing mcp: {help_out}");
    for removed in ["  inspect ", "  exec ", "  agent "] {
        assert!(!help_out.contains(removed), "help still lists {removed}");
    }

    // Both `osh mcp --help` and `osh mcp bash --help` exit 0.
    for args in [&["mcp", "--help"][..], &["mcp", "bash", "--help"]] {
        let (code, stdout, _) = run_osh(args);
        assert_eq!(code, 0, "{args:?} failed");
        assert!(stdout.contains("Usage: osh mcp"), "{stdout}");
    }

    // Removed --dialect message.
    let (code, _, stderr) = run_osh(&["mcp", "--dialect", "bash"]);
    assert_eq!(code, 2);
    assert!(
        stderr.contains("--dialect is removed; pass 'shell' per MCP tool call or optionally as 'osh mcp <shell> ...'"),
        "stderr={stderr}"
    );

    // Invalid flags and applet purity.
    for bad in [
        &["mcp", "-c", "echo hi"][..],
        &["mcp", "--file", "/tmp/a.sh"],
        &["mcp", "fish"],
        &["mcp", "bash", "zsh"],
        &["mcp", "--max-output=-1"],
        &["mcp", "--timeout-ms=-1"],
        &["mcp", "--truncate=bogus"],
        &["mcp", "--env=NOEQ"],
        &["mcp", "--cwd=/nonexistent/osh-mcp-cwd"],
        &["mcp", "--unknown"],
        &["bash", "--no-external", "-c", "echo hi"],
    ] {
        let (code, _, _) = run_osh(bad);
        assert_eq!(code, 2, "expected exit 2 for {bad:?}");
    }
}

#[test]
fn multi_shell_isolation_cwd_snapshots_and_reset() {
    let dir = temp_dir("multi-shell");
    let sub_bash = dir.join("b");
    let sub_zsh = dir.join("z");
    std::fs::create_dir_all(&sub_bash).expect("mkdir b");
    std::fs::create_dir_all(&sub_zsh).expect("mkdir z");
    let dir_s = dir.to_str().expect("utf8");
    let sb_s = sub_bash.to_str().expect("utf8");
    let sz_s = sub_zsh.to_str().expect("utf8");

    let mut drv = McpDriver::spawn(&["--cwd", dir_s, "--clear-env", "--env=PATH=/usr/bin:/bin"]);

    // Default bash + lazy zsh (1-indexed arrays, $ZSH_VERSION), sh, dash.
    let (err, sc) = drv.call_raw(
        "exec",
        &format!(r#"{{"command":"export TAG=bash; fn() {{ echo bfn; }}; cd {sb_s}"}}"#),
    );
    assert!(!err && sc.get("shell").and_then(JsonValue::as_str) == Some("bash"));

    let (err, sc) = drv.call_raw(
        "exec",
        &format!(
            r#"{{"shell":"zsh","command":"export TAG=zsh; fn() {{ print -r -- zfn; }}; a=(x y); print -r -- \"${{a[1]}}:${{ZSH_VERSION:+z}}\"; cd {sz_s}"}}"#
        ),
    );
    assert!(!err);
    assert_eq!(sc.get("stdout").and_then(JsonValue::as_str), Some("x:z\n"));

    let (err, _) = drv.call_raw("exec", r#"{"shell":"sh","command":"export TAG=sh"}"#);
    assert!(!err);
    let (err, _) = drv.call_raw("exec", r#"{"shell":"dash","command":"export TAG=dash"}"#);
    assert!(!err);

    // Cross-slot switch keeps each slot's vars, funcs, and cwd isolated.
    for (shell, want) in [
        ("bash", format!("bash:bfn:{sb_s}\n")),
        ("zsh", format!("zsh:zfn:{sz_s}\n")),
        ("sh", format!("sh:{dir_s}\n")),
        ("dash", format!("dash:{dir_s}\n")),
    ] {
        let cmd = if matches!(shell, "bash" | "zsh") {
            "echo $TAG:$(fn):$(pwd)"
        } else {
            "echo $TAG:$(pwd)"
        };
        let (err, sc) = drv.call_raw(
            "exec",
            &format!(r#"{{"shell":"{shell}","command":"{cmd}"}}"#),
        );
        assert!(!err);
        assert_eq!(
            sc.get("stdout").and_then(JsonValue::as_str),
            Some(want.as_str())
        );
    }

    // Snapshots are isolated per shell.
    let (err, _) = drv.call_raw("snapshot", r#"{"shell":"zsh","name":"zcp"}"#);
    assert!(!err);
    let (err, sc) = drv.call_raw("snapshots", r#"{"shell":"bash"}"#);
    assert!(!err && str_array(&sc, "snapshots").is_empty());
    let (err, sc) = drv.call_raw("snapshots", r#"{"shell":"zsh"}"#);
    assert!(!err && str_array(&sc, "snapshots") == vec!["zcp"]);

    // Single-shell reset affects only zsh.
    let (err, sc) = drv.call_raw("reset", r#"{"shell":"zsh"}"#);
    assert!(!err && sc.get("shell").and_then(JsonValue::as_str) == Some("zsh"));
    assert_eq!(sc.get("cwd").and_then(JsonValue::as_str), Some(dir_s));
    let (err, sc) = drv.call_raw(
        "exec",
        r#"{"shell":"zsh","command":"echo ${TAG:-gone}:$(pwd)"}"#,
    );
    assert!(!err);
    assert_eq!(
        sc.get("stdout").and_then(JsonValue::as_str),
        Some(format!("gone:{dir_s}\n").as_str())
    );
    let (err, sc) = drv.call_raw("exec", r#"{"command":"echo $TAG"}"#);
    assert!(!err && sc.get("stdout").and_then(JsonValue::as_str) == Some("bash\n"));

    // Full reset({}) resets all shells back to initial_cwd.
    let (err, sc) = drv.call_raw("reset", r#"{}"#);
    assert!(!err && sc.get("shell").and_then(JsonValue::as_str) == Some("bash"));
    let (err, sc) = drv.call_raw("exec", r#"{"command":"echo ${TAG:-gone}:$(pwd)"}"#);
    assert!(!err);
    assert_eq!(
        sc.get("stdout").and_then(JsonValue::as_str),
        Some(format!("gone:{dir_s}\n").as_str())
    );
    assert_eq!(drv.close(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn large_streams_truncation_env_and_spawn_audit() {
    let mut drv = McpDriver::spawn(&["--clear-env", "--env=FOO=bar", "--env=PATH=/usr/bin:/bin"]);

    // >128 KiB simultaneous stdout + stderr must not deadlock.
    let big = "i=0; while [ $i -lt 2000 ]; do echo stdout-line-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789-abcdef; echo stderr-line-0123456789-abcdefghijklmnopqrstuvwxyz-0123456789-abcdef >&2; i=$((i+1)); done";
    let (err, sc) = drv.call_raw("exec", &format!(r#"{{"command":{}}}"#, json_escape(big)));
    assert!(!err);
    assert!(
        sc.get("stdout")
            .and_then(JsonValue::as_str)
            .expect("out")
            .len()
            > 128 * 1024
    );
    assert!(
        sc.get("stderr")
            .and_then(JsonValue::as_str)
            .expect("err")
            .len()
            > 128 * 1024
    );

    // head / tail / middle truncation + byte counts.
    let payload = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let cmd = format!("printf '{payload}'");
    for (mode, check) in [("head", "head"), ("tail", "tail"), ("middle", "middle")] {
        let (err, sc) = drv.call_raw(
            "exec",
            &format!(
                r#"{{"command":{},"max_output":50,"truncate":"{mode}"}}"#,
                json_escape(&cmd)
            ),
        );
        assert!(!err);
        assert_eq!(
            sc.get("stdout_bytes").and_then(JsonValue::as_u64),
            Some(payload.len() as u64)
        );
        assert_eq!(
            sc.get("stdout_truncated").and_then(JsonValue::as_bool),
            Some(true)
        );
        let txt = sc
            .get("stdout")
            .and_then(JsonValue::as_str)
            .expect("stdout");
        match check {
            "head" => assert_eq!(txt, &payload[..50]),
            "tail" => assert_eq!(txt, &payload[payload.len() - 50..]),
            _ => assert!(txt.len() <= 50 && txt.contains("... [truncated ")),
        }
    }

    // --clear-env, --env, and spawned audit.
    let (err, sc) = drv.call_raw(
        "exec",
        r#"{"command":"printf '%s:%s' \"$FOO\" \"${HOME:-unset}\"; /bin/true"}"#,
    );
    assert!(!err);
    assert_eq!(
        sc.get("stdout").and_then(JsonValue::as_str),
        Some("bar:unset")
    );
    let spawned = str_array(&sc, "spawned");
    assert!(
        spawned.iter().any(|p| p.ends_with("/true")),
        "spawned={spawned:?}"
    );

    assert_eq!(drv.close(), 0);
}

#[test]
fn policies_and_allow_write_dir_boundaries() {
    let dir = temp_dir("policies");
    let ws = dir.join("ws");
    let ws2 = dir.join("ws2");
    let out = dir.join("outside");
    std::fs::create_dir_all(&ws).expect("ws");
    std::fs::create_dir_all(&ws2).expect("ws2");
    std::fs::create_dir_all(&out).expect("out");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&out, ws.join("link_out")).expect("symlink");
    let ws_s = ws.to_str().expect("utf8");
    let ws2_s = ws2.to_str().expect("utf8");
    let out_s = out.to_str().expect("utf8");

    // --no-external, --no-write-redir, --no-network.
    let mut strict = McpDriver::spawn(&["--no-external", "--no-write-redir", "--no-network"]);
    let (err, sc) = strict.call_raw("exec", r#"{"command":"c=/bin/echo; $c nope"}"#);
    assert!(err && sc.get("exit_code").and_then(JsonValue::as_i64) == Some(126));
    let (err, sc) = strict.call_raw("exec", r#"{"command":"eval 'echo x > /tmp/never'"}"#);
    assert!(
        err && sc
            .get("policy_denied")
            .and_then(JsonValue::as_str)
            .is_some()
    );
    let (err, sc) = strict.call_raw(
        "exec",
        r#"{"shell":"zsh","command":"m=zsh/net/tcp; zmodload $m"}"#,
    );
    assert!(
        err && sc.get("policy_denied").and_then(JsonValue::as_str)
            == Some("network module denied: zsh/net/tcp")
    );
    assert_eq!(strict.close(), 0);

    // --allow-cmd / --deny-cmd.
    let mut cmd_pol = McpDriver::spawn(&["--allow-cmd=true", "--deny-cmd=rm"]);
    let (err, _) = cmd_pol.call_raw("inspect", r#"{"command":"rm foo"}"#);
    assert!(err);
    let (err, sc) = cmd_pol.call_raw("exec", r#"{"command":"true; /bin/false"}"#);
    assert!(err && sc.get("exit_code").and_then(JsonValue::as_i64) == Some(126));
    assert_eq!(cmd_pol.close(), 0);

    // --allow-write-dir: inside allowed; outside, prefix, dotdot, symlink denied.
    let mut wd = McpDriver::spawn(&["--cwd", ws_s, "--allow-write-dir", ws_s]);
    let (err, _) = wd.call_raw("exec", r#"{"command":"echo ok > inside.txt"}"#);
    assert!(!err && std::fs::read_to_string(ws.join("inside.txt")).expect("read") == "ok\n");
    for target in [
        format!("{out_s}/a.txt"),
        format!("{ws2_s}/b.txt"),
        "../ws2/c.txt".to_owned(),
        "link_out/d.txt".to_owned(),
    ] {
        let cmd = format!("echo bad > '{target}'");
        let (err, sc) = wd.call_raw("exec", &format!(r#"{{"command":{}}}"#, json_escape(&cmd)));
        assert!(err, "expected deny for {target}");
        let denied = sc
            .get("policy_denied")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        assert!(
            denied.starts_with("write outside allowed dirs:"),
            "{target}: {denied:?}"
        );
    }
    assert_eq!(wd.close(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn timeouts_abort_loop_cmdsubst_and_grandchild() {
    let dir = temp_dir("timeouts");
    let pid_file = dir.join("child.pid");
    let pid_s = pid_file.to_str().expect("utf8");
    let mut drv = McpDriver::spawn(&[]);

    // Tight loop.
    let t0 = Instant::now();
    let (err, sc) = drv.call_raw(
        "exec",
        r#"{"command":"while true; do :; done","timeout_ms":150}"#,
    );
    assert!(err && t0.elapsed() < Duration::from_secs(2));
    assert_eq!(sc.get("timed_out").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(sc.get("exit_code").and_then(JsonValue::as_i64), Some(124));

    // Command substitution.
    let t0 = Instant::now();
    let (err, sc) = drv.call_raw("exec", r#"{"command":"x=$(sleep 30)","timeout_ms":150}"#);
    assert!(err && t0.elapsed() < Duration::from_secs(2));
    assert_eq!(sc.get("timed_out").and_then(JsonValue::as_bool), Some(true));

    // Orphan grandchild kill.
    let cmd = format!("sh -c 'sleep 30 & echo $! > {pid_s}; wait'");
    let (err, sc) = drv.call_raw(
        "exec",
        &format!(r#"{{"command":{},"timeout_ms":200}}"#, json_escape(&cmd)),
    );
    assert!(err && sc.get("timed_out").and_then(JsonValue::as_bool) == Some(true));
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

    assert_eq!(drv.close(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

fn exact_child_pids(parent_pid: u32) -> Vec<u32> {
    let mut children = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return children;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some(end) = stat.rfind(')') {
            let mut fields = stat[end + 2..].split_whitespace();
            let _state = fields.next();
            if let Some(ppid_str) = fields.next()
                && ppid_str.parse::<u32>().ok() == Some(parent_pid)
            {
                children.push(pid);
            }
        }
    }
    children
}

#[test]
fn reactor_non_blocking_concurrency_cancel_progress_crash_and_bg_jobs() {
    // 1. Lazy spawn + control-plane non-blocking + multi-shell out-of-order concurrency.
    let mut drv = McpDriver::spawn(&[]);
    let (err, _) = drv.call_raw("inspect", r#"{"command":"echo hi"}"#);
    assert!(!err);
    assert!(
        exact_child_pids(drv.child.id()).is_empty(),
        "inspect must not spawn a worker"
    );

    let slow_id = drv.send_call_async(
        "exec",
        r#"{"shell":"bash","command":"sleep 0.6; echo slow"}"#,
    );
    let t0 = Instant::now();
    let ping_id = drv.send_request_async("ping", "{}");
    let insp_id = drv.send_call_async("inspect", r#"{"command":"echo fast"}"#);
    let fast_zsh_id = drv.send_call_async("exec", r#"{"shell":"zsh","command":"echo zsh-fast"}"#);

    let mut seen = Vec::new();
    for _ in 0..4 {
        let msg = drv.read_next_json();
        let id = msg.get("id").and_then(JsonValue::as_i64).expect("id");
        if id == ping_id || id == insp_id || id == fast_zsh_id {
            assert!(
                t0.elapsed() < Duration::from_millis(450),
                "control-plane or zsh blocked behind bash sleep: id={id} elapsed={:?}",
                t0.elapsed()
            );
        }
        seen.push(id);
    }
    assert_eq!(seen[3], slow_id, "bash slow should finish last: {seen:?}");
    assert!(seen[..3].contains(&ping_id));
    assert!(seen[..3].contains(&insp_id));
    assert!(seen[..3].contains(&fast_zsh_id));

    // 2. notifications/progress ticks and notifications/cancelled preserving state + no orphan.
    let dir = temp_dir("cancel");
    let pid_file = dir.join("sleep.pid");
    let pid_s = pid_file.to_str().expect("utf8");
    let (err, _) = drv.call_raw("exec", r#"{"command":"export KEEP=alive"}"#);
    assert!(!err);

    let prog_id = drv.send_request_async(
        "tools/call",
        r#"{"name":"exec","arguments":{"command":"sleep 0.35; echo done"},"_meta":{"progressToken":"p1"}}"#,
    );
    let mut progress_count = 0usize;
    loop {
        let msg = drv.read_next_json();
        if msg.get("method").and_then(JsonValue::as_str) == Some("notifications/progress") {
            let p = msg.get("params").expect("params");
            assert_eq!(
                p.get("progressToken").and_then(JsonValue::as_str),
                Some("p1")
            );
            progress_count += 1;
            continue;
        }
        assert_eq!(msg.get("id").and_then(JsonValue::as_i64), Some(prog_id));
        break;
    }
    assert!(progress_count >= 1, "expected progress notifications");

    let cancel_cmd = format!("sh -c 'sleep 30 & echo $! > {pid_s}; wait'");
    let cancel_id = drv.send_call_async(
        "exec",
        &format!(r#"{{"command":{}}}"#, json_escape(&cancel_cmd)),
    );
    for _ in 0..40 {
        if pid_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    drv.send_raw(&format!(
        r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{cancel_id}}}}}"#
    ));
    let follow_id = drv.send_call_async("exec", r#"{"command":"echo $KEEP"}"#);
    let follow = drv.read_next_json();
    assert_eq!(
        follow.get("id").and_then(JsonValue::as_i64),
        Some(follow_id),
        "cancelled request must emit no response, got {follow:?}"
    );
    assert_eq!(
        follow
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("stdout"))
            .and_then(JsonValue::as_str),
        Some("alive\n")
    );
    if let Ok(raw) = std::fs::read_to_string(&pid_file)
        && let Ok(pid) = raw.trim().parse::<u32>()
    {
        for _ in 0..20 {
            if !pid_is_alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!pid_is_alive(pid), "orphan pid {pid} survived cancel");
    }

    // 3. Background job inheriting live slot state + incremental output + wait_ms + kill.
    let (err, _) = drv.call_raw("exec", r#"{"command":"export BG_VAR=inherited"}"#);
    assert!(!err);
    let (err, bg) = drv.call_raw(
        "exec",
        r#"{"command":"echo $BG_VAR; sleep 0.2; echo later","background":true}"#,
    );
    assert!(!err);
    let job_id = bg
        .get("job_id")
        .and_then(JsonValue::as_u64)
        .expect("job_id");
    assert_eq!(
        bg.get("status").and_then(JsonValue::as_str),
        Some("running")
    );

    let (err, list) = drv.call_raw("job", r#"{"action":"list"}"#);
    assert!(!err && list.get("jobs").is_some());

    let (err, out1) = drv.call_raw(
        "job",
        &format!(r#"{{"action":"output","job_id":{job_id},"stdout_offset":0,"wait_ms":1000}}"#),
    );
    assert!(!err);
    let off1 = out1
        .get("stdout_offset")
        .and_then(JsonValue::as_u64)
        .expect("off1");
    let mut combined = out1
        .get("stdout")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    let (err, st) = drv.call_raw(
        "job",
        &format!(r#"{{"action":"status","job_id":{job_id},"wait_ms":2000}}"#),
    );
    assert!(!err && st.get("status").and_then(JsonValue::as_str) == Some("exited"));
    assert_eq!(st.get("exit_code").and_then(JsonValue::as_i64), Some(0));
    let (err, out2) = drv.call_raw(
        "job",
        &format!(r#"{{"action":"output","job_id":{job_id},"stdout_offset":{off1}}}"#),
    );
    assert!(!err);
    combined.push_str(out2.get("stdout").and_then(JsonValue::as_str).unwrap_or(""));
    assert_eq!(combined, "inherited\nlater\n");

    let (err, bg2) = drv.call_raw("exec", r#"{"command":"sleep 30","background":true}"#);
    assert!(!err);
    let job2 = bg2.get("job_id").and_then(JsonValue::as_u64).expect("job2");
    let job2_pid = bg2.get("pid").and_then(JsonValue::as_u64).expect("pid") as u32;
    let (err, killed) = drv.call_raw("job", &format!(r#"{{"action":"kill","job_id":{job2}}}"#));
    assert!(!err && killed.get("status").and_then(JsonValue::as_str) == Some("killed"));
    for _ in 0..20 {
        if !pid_is_alive(job2_pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !pid_is_alive(job2_pid),
        "killed bg job {job2_pid} still alive"
    );

    // 4. Worker crash fault isolation & respawn without affecting other slots.
    let (err, _) = drv.call_raw("exec", r#"{"shell":"zsh","command":"export ZSAFE=yes"}"#);
    assert!(!err);
    let crash_id = drv.send_call_async("exec", r#"{"shell":"bash","command":"kill -9 $$"}"#);
    let crash_resp = drv.read_next_json();
    assert_eq!(
        crash_resp.get("id").and_then(JsonValue::as_i64),
        Some(crash_id)
    );
    let crash_res = crash_resp.get("result").expect("result");
    assert_eq!(
        crash_res.get("isError").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        crash_res
            .get("structuredContent")
            .and_then(|s| s.get("error"))
            .and_then(JsonValue::as_str),
        Some("shell worker terminated unexpectedly")
    );
    // zsh unaffected; bash respawns cleanly.
    let (err, z) = drv.call_raw("exec", r#"{"shell":"zsh","command":"echo $ZSAFE"}"#);
    assert!(!err && z.get("stdout").and_then(JsonValue::as_str) == Some("yes\n"));
    let (err, b) = drv.call_raw("exec", r#"{"shell":"bash","command":"echo respawned"}"#);
    assert!(!err && b.get("stdout").and_then(JsonValue::as_str) == Some("respawned\n"));

    assert_eq!(drv.close(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
