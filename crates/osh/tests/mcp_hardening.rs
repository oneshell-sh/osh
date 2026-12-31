//! Integration tests for unified write-policy enforcement, `--max-response-bytes`,
//! concurrent `reset` barriers, and `--audit-log` JSONL output.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use osh::{JsonValue, parse_json};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn osh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_osh")
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("osh-mcp-hard-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::canonicalize(&dir).expect("canonicalize temp dir")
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

    fn read_line_raw(&mut self) -> String {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).expect("read");
        assert!(n > 0, "unexpected EOF from osh mcp");
        line
    }

    fn read_json(&mut self) -> JsonValue {
        loop {
            let line = self.read_line_raw();
            let val = parse_json(line.trim()).expect("valid json");
            if val.get("id").is_some() {
                return val;
            }
        }
    }

    fn notify(&mut self, method: &str) {
        self.send_raw(&format!(r#"{{"jsonrpc":"2.0","method":"{method}"}}"#));
    }

    fn send_tool(&mut self, name: &str, args_json: &str) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{args_json}}}}}"#
        ));
        id
    }

    fn request(&mut self, method: &str, params_json: &str) -> JsonValue {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params_json}}}"#
        ));
        self.read_json()
    }

    fn call_tool(&mut self, name: &str, args_json: &str) -> JsonValue {
        let id = self.send_tool(name, args_json);
        let resp = self.read_json();
        assert_eq!(resp.get("id").and_then(JsonValue::as_i64), Some(id));
        resp.get("result")
            .and_then(|r| r.get("structuredContent"))
            .cloned()
            .expect("structuredContent")
    }

    fn shutdown(mut self) -> i32 {
        drop(self.stdin.take());
        self.child.wait().expect("wait").code().unwrap_or(-1)
    }
}

#[test]
fn write_policy_blocks_builtin_and_multios_bypasses() {
    let base = temp_dir("policy");
    let allowed = base.join("allowed");
    let outside = base.join("outside");
    std::fs::create_dir_all(&allowed).expect("mkdir allowed");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    let allowed_file = allowed.join("src.zsh");
    std::fs::write(&allowed_file, "echo hi\n").expect("write src");

    let mut drv = McpDriver::spawn(&[
        "zsh",
        "--cwd",
        allowed.to_str().expect("utf8"),
        "--allow-write-dir",
        allowed.to_str().expect("utf8"),
    ]);

    let out_dir = outside.to_str().expect("utf8");
    let allow_file = allowed_file.to_str().expect("utf8");
    let commands = [
        format!("zmodload zsh/system; sysopen -w -c -u fd '{out_dir}/sys.txt'"),
        format!("zmodload zsh/files; zf_mkdir '{out_dir}/sub'"),
        format!("zmodload zsh/files; zf_mv '{allow_file}' '{out_dir}/moved.zsh'"),
        format!("zmodload zsh/files; zf_ln -s x '{out_dir}/lnk'"),
        format!("zmodload zsh/files; zf_chmod 600 '{out_dir}'"),
        format!("zmodload zsh/db/gdbm; ztie -d db/gdbm -f '{out_dir}/db.gdbm' myhash"),
        format!("fc -W '{out_dir}/hist'"),
        format!("zcompile '{out_dir}/out.zwc' '{allow_file}'"),
        format!("zmodload zsh/system; zsystem flock '{out_dir}/lock'"),
        format!(
            "echo hi >'{allowed}/a' >'{out_dir}/b'",
            allowed = allowed.display()
        ),
    ];

    for cmd in commands {
        let sc = drv.call_tool(
            "exec",
            &format!(r#"{{"shell":"zsh","command":{}}}"#, json_escape(&cmd)),
        );
        assert_eq!(
            sc.get("ok").and_then(JsonValue::as_bool),
            Some(false),
            "expected denial for {cmd}: {sc:?}"
        );
        let stderr = sc.get("stderr").and_then(JsonValue::as_str).unwrap_or("");
        assert!(
            stderr.contains("policy denied"),
            "missing policy denied stderr for {cmd}: {sc:?}"
        );
    }

    let bash_hist = drv.call_tool(
        "exec",
        &format!(
            r#"{{"shell":"bash","command":{}}}"#,
            json_escape(&format!("history -w '{out_dir}/bash_hist'"))
        ),
    );
    assert_eq!(
        bash_hist.get("ok").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert!(
        bash_hist
            .get("stderr")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .contains("policy denied"),
        "expected bash history -w policy denial: {bash_hist:?}"
    );

    assert!(allowed_file.exists(), "src.zsh must not have been moved");
    assert!(!outside.join("sys.txt").exists());
    assert!(!outside.join("sub").exists());
    assert!(!outside.join("b").exists());
    assert_eq!(drv.shutdown(), 0);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn max_response_bytes_caps_large_stdout_line() {
    let mut drv = McpDriver::spawn(&["bash", "--max-response-bytes", "2000"]);
    let id = drv.send_tool(
        "exec",
        r#"{"shell":"bash","command":"head -c 1048576 /dev/zero | tr '\\0' 'x'"}"#,
    );
    let raw = drv.read_line_raw();
    assert!(raw.len() <= 2000, "raw line len {} > 2000", raw.len());
    let resp = parse_json(raw.trim()).expect("valid json");
    assert_eq!(resp.get("id").and_then(JsonValue::as_i64), Some(id));
    let sc = resp
        .get("result")
        .and_then(|r| r.get("structuredContent"))
        .expect("structuredContent");
    assert_eq!(
        sc.get("response_truncated").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        sc.get("stdout_truncated").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(drv.shutdown(), 0);
}

#[test]
fn concurrent_reset_requests_both_receive_responses() {
    let mut drv = McpDriver::spawn(&["bash"]);
    let id_exec = drv.send_tool(
        "exec",
        r#"{"shell":"bash","command":"sleep 0.3; echo done"}"#,
    );
    let id_reset_1 = drv.send_tool("reset", r#"{}"#);
    let id_reset_2 = drv.send_tool("reset", r#"{}"#);

    let mut seen = Vec::new();
    for _ in 0..3 {
        let resp = drv.read_json();
        let rid = resp.get("id").and_then(JsonValue::as_i64).expect("id");
        assert!(
            resp.get("result").is_some(),
            "expected result for {rid}: {resp:?}"
        );
        seen.push(rid);
    }
    seen.sort_unstable();
    let mut expected = vec![id_exec, id_reset_1, id_reset_2];
    expected.sort_unstable();
    assert_eq!(seen, expected);
    assert_eq!(drv.shutdown(), 0);
}

#[test]
fn audit_log_records_exec_and_bg_with_0600_mode() {
    let base = temp_dir("audit");
    let log_path = base.join("audit.jsonl");
    let mut drv = McpDriver::spawn(&["bash", "--audit-log", log_path.to_str().expect("utf8")]);

    let fg = drv.call_tool("exec", r#"{"shell":"bash","command":"echo audit-fg"}"#);
    assert_eq!(fg.get("ok").and_then(JsonValue::as_bool), Some(true));

    let bg = drv.call_tool(
        "exec",
        r#"{"shell":"bash","command":"echo audit-bg","background":true}"#,
    );
    assert_eq!(bg.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(drv.shutdown(), 0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&log_path)
            .expect("stat audit log")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "expected 0600 permissions, got {mode:o}");
    }

    let text = std::fs::read_to_string(&log_path).expect("read audit log");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 audit lines, got: {text:?}");
    let rec0 = parse_json(lines[0]).expect("line 0 json");
    let rec1 = parse_json(lines[1]).expect("line 1 json");
    assert_eq!(rec0.get("tool").and_then(JsonValue::as_str), Some("exec"));
    assert_eq!(rec0.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        rec1.get("tool").and_then(JsonValue::as_str),
        Some("exec_bg")
    );
    assert_eq!(rec1.get("ok").and_then(JsonValue::as_bool), Some(true));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn mapfile_enforces_exec_policy_write_and_delete() {
    let base = std::env::temp_dir().join(format!("osh-mapfile-pol-{}", std::process::id()));
    let allowed = base.join("allowed");
    let outside = base.join("outside");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&allowed).expect("mkdir allowed");
    std::fs::create_dir_all(&outside).expect("mkdir outside");
    let victim = outside.join("victim.txt");
    let target = outside.join("pwned.txt");
    let safe_file = allowed.join("ok.txt");
    std::fs::write(&victim, b"keep").expect("write victim");

    let mut drv_no_write = McpDriver::spawn(&["--no-external", "--no-write-redir", "--no-network"]);
    let write_cmd = format!(
        r#"{{"shell":"zsh","command":"zmodload zsh/mapfile; mapfile[{}]=BYPASSED"}}"#,
        target.display()
    );
    let wr = drv_no_write.call_tool("exec", &write_cmd);
    assert_eq!(wr.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert!(
        wr.get("policy_denied")
            .and_then(JsonValue::as_str)
            .is_some()
    );
    assert!(!target.exists(), "mapfile bypassed --no-write-redir");

    let del_cmd = format!(
        r#"{{"shell":"zsh","command":"zmodload zsh/mapfile; unset 'mapfile[{}]'"}}"#,
        victim.display()
    );
    let dr = drv_no_write.call_tool("exec", &del_cmd);
    assert_eq!(dr.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert!(
        dr.get("policy_denied")
            .and_then(JsonValue::as_str)
            .is_some()
    );
    assert!(victim.exists(), "mapfile unset bypassed --no-write-redir");
    assert_eq!(drv_no_write.shutdown(), 0);

    let mut drv_allow = McpDriver::spawn(&[
        "--no-external",
        "--allow-write-dir",
        allowed.to_str().expect("utf8"),
        "--no-network",
    ]);
    let wr_out = drv_allow.call_tool("exec", &write_cmd);
    assert_eq!(wr_out.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert!(!target.exists(), "mapfile wrote outside allow_write_dir");

    let dr_out = drv_allow.call_tool("exec", &del_cmd);
    assert_eq!(dr_out.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert!(victim.exists(), "mapfile deleted outside allow_write_dir");

    let ok_write = format!(
        r#"{{"shell":"zsh","command":"zmodload zsh/mapfile; mapfile[{}]=ok; unset 'mapfile[{}]'"}}"#,
        safe_file.display(),
        safe_file.display()
    );
    let ok_res = drv_allow.call_tool("exec", &ok_write);
    assert_eq!(ok_res.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert!(!safe_file.exists());
    assert_eq!(drv_allow.shutdown(), 0);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn inspect_flags_wrappers_dynamic_redirs_and_mapfile() {
    let mut drv = McpDriver::spawn(&[
        "--no-external",
        "--allow-write-dir",
        "/tmp/safe_dir",
        "--deny-cmd",
        "rm",
        "--no-network",
    ]);
    for (shell, cmd) in [
        ("bash", "command rm -rf /"),
        ("bash", "command command rm -rf /"),
        ("bash", "builtin command rm -rf /"),
        ("bash", "exec /bin/rm -rf /"),
        ("bash", "f=/etc/passwd; echo x > $f"),
        ("zsh", "zmodload zsh/mapfile; mapfile[/tmp/pwn]=hi"),
        ("zsh", r#"zmodload zsh/mapfile; unset \"mapfile[$f]\""#),
    ] {
        let args = format!(r#"{{"shell":"{shell}","command":"{cmd}"}}"#);
        let res = drv.call_tool("inspect", &args);
        let allowed = res
            .get("policy")
            .and_then(|p| p.get("allowed"))
            .and_then(JsonValue::as_bool);
        assert_eq!(allowed, Some(false), "inspect falsely allowed: {cmd}");
    }
    for (shell, cmd) in [("bash", "command -v rm"), ("bash", "exec 3>&1")] {
        let args = format!(r#"{{"shell":"{shell}","command":"{cmd}"}}"#);
        let res = drv.call_tool("inspect", &args);
        let allowed = res
            .get("policy")
            .and_then(|p| p.get("allowed"))
            .and_then(JsonValue::as_bool);
        assert_eq!(allowed, Some(true), "inspect falsely denied: {cmd}");
    }
    assert_eq!(drv.shutdown(), 0);
}

#[test]
fn pad_widths_fail_promptly_without_hanging() {
    for (dialect, script) in [
        ("bash", "printf '%999999999s' a"),
        ("bash", "printf '%*s' -999999999 a"),
        ("bash", "printf '%0999999999d' 1"),
        ("zsh", "x='a'; echo ${(l:999999999::x:)x}"),
        ("zsh", "x='a'; echo ${(r:999999999::x:)x}"),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_osh"))
            .args([dialect, "-c", script])
            .output()
            .expect("spawn osh");
        assert!(
            !out.status.success(),
            "expected non-zero exit for {dialect}: {script}"
        );
    }
}
