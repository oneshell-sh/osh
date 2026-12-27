use super::*;
use crate::agent_exec::runtime::ShellSlot;
use crate::agent_exec::{DEFAULT_MAX_OUTPUT, TruncateMode};
use crate::agent_json::{JsonValue, parse_json};
use osh_core::DialectId;
use osh_state::ExecPolicy;

fn test_cfg(policy: ExecPolicy) -> AgentSessionConfig {
    AgentSessionConfig {
        dialect: DialectId::Bash,
        shell: "bash".to_owned(),
        cwd: None,
        max_output: DEFAULT_MAX_OUTPUT,
        timeout_ms: 0,
        truncate: TruncateMode::Head,
        jit_enabled: false,
        clear_env: true,
        env_overrides: vec![("PATH".into(), "/usr/bin:/bin".into())],
        policy,
    }
}

fn send(runtime: &mut AgentRuntime<'_>, line: &[u8]) -> Option<JsonValue> {
    let mut payload = JsonWriter::with_capacity(256);
    let mut out = JsonWriter::with_capacity(256);
    if !handle_mcp_bytes(runtime, line, &mut payload, &mut out) {
        return None;
    }
    let text = std::str::from_utf8(out.as_bytes()).expect("valid utf8");
    Some(parse_json(text).expect("valid jsonrpc response"))
}

fn err_code(val: &JsonValue) -> Option<i64> {
    val.get("error")
        .and_then(|e| e.get("code"))
        .and_then(JsonValue::as_i64)
}

fn sc_of(val: &JsonValue) -> &JsonValue {
    val.get("result")
        .and_then(|r| r.get("structuredContent"))
        .expect("structuredContent")
}

fn assert_clean_payload(sc: &JsonValue) {
    assert!(sc.get("schema").is_none(), "unexpected schema in {sc:?}");
    assert!(sc.get("id").is_none(), "unexpected id in {sc:?}");
    assert!(sc.get("op").is_none(), "unexpected op in {sc:?}");
}

#[test]
fn handshake_ids_notifications_and_all_seven_tools() {
    let cfg = test_cfg(ExecPolicy::default());
    let mut rt = AgentRuntime::open_headless(&cfg).expect("open headless");

    assert!(send(&mut rt, b"").is_none());
    assert!(send(&mut rt, b"   \t ").is_none());
    assert!(
        send(
            &mut rt,
            br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        )
        .is_none()
    );
    assert!(
        send(
            &mut rt,
            br#"{"jsonrpc":"2.0","method":"notifications/x","params":123}"#
        )
        .is_none()
    );

    let init = send(
        &mut rt,
        br#"{"params":{"capabilities":{},"protocolVersion":"2024-11-05","clientInfo":{"name":"t"}},"id":1,"method":"initialize","jsonrpc":"2.0"}"#,
    )
    .expect("init");
    assert_eq!(
        init.get("result")
            .and_then(|r| r.get("protocolVersion"))
            .and_then(JsonValue::as_str),
        Some("2024-11-05")
    );

    let init_fallback = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
    )
    .expect("init fallback");
    assert_eq!(
        init_fallback
            .get("result")
            .and_then(|r| r.get("protocolVersion"))
            .and_then(JsonValue::as_str),
        Some("2025-03-26")
    );

    let init_null_ver = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":null}}"#,
    )
    .expect("init null ver");
    assert_eq!(
        init_null_ver
            .get("result")
            .and_then(|r| r.get("protocolVersion"))
            .and_then(JsonValue::as_str),
        Some("2025-03-26")
    );

    let init_bad_ver = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":9}}"#,
    )
    .expect("init bad ver");
    assert_eq!(err_code(&init_bad_ver), Some(-32602));

    for (raw, want_id) in [
        (
            br#"{"jsonrpc":"2.0","id":0,"method":"ping"}"#.as_slice(),
            JsonValue::Int(0),
        ),
        (
            br#"{"jsonrpc":"2.0","id":"","method":"ping"}"#.as_slice(),
            JsonValue::Str(String::new()),
        ),
        (
            br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#.as_slice(),
            JsonValue::Null,
        ),
        (
            br#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#.as_slice(),
            JsonValue::Bool(true),
        ),
        (
            br#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#.as_slice(),
            JsonValue::Float(1.5),
        ),
    ] {
        let pong = send(&mut rt, raw).expect("pong");
        assert_eq!(pong.get("id"), Some(&want_id));
        assert!(pong.get("result").and_then(JsonValue::as_object).is_some());
    }

    let list = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#,
    )
    .expect("list");
    assert!(list.get("result").and_then(|r| r.get("tools")).is_some());

    let inspect = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"inspect","arguments":{"command":"echo hi","shell":"sh"}}}"#,
    )
    .expect("inspect");
    assert_eq!(
        inspect
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );
    let sc_ins = sc_of(&inspect);
    assert_clean_payload(sc_ins);
    assert_eq!(sc_ins.get("shell").and_then(JsonValue::as_str), Some("sh"));
    assert!(!rt.is_slot_initialized(ShellSlot::Sh));

    let exec_res = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"exec","arguments":{"command":"export K=v; echo $K:$TURN","stdin":"","max_output":64,"timeout_ms":1000,"truncate":"tail","env":{"TURN":"t"}}}}"#,
    )
    .expect("exec");
    let sc = sc_of(&exec_res);
    assert_clean_payload(sc);
    assert_eq!(sc.get("shell").and_then(JsonValue::as_str), Some("bash"));
    assert_eq!(sc.get("stdout").and_then(JsonValue::as_str), Some("v:t\n"));
    let txt = exec_res
        .get("result")
        .and_then(|r| r.get("content"))
        .and_then(|c| match c {
            JsonValue::Array(items) => items.first(),
            _ => None,
        })
        .and_then(|item| item.get("text"))
        .and_then(JsonValue::as_str)
        .expect("text");
    assert_eq!(&parse_json(txt).expect("text json"), sc);

    let snap = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"snapshot","arguments":{"name":"s1"}}}"#,
    )
    .expect("snap");
    assert_clean_payload(sc_of(&snap));
    assert_eq!(
        sc_of(&snap).get("shell").and_then(JsonValue::as_str),
        Some("bash")
    );

    let snaps = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"snapshots","arguments":null}}"#,
    )
    .expect("snaps");
    assert_clean_payload(sc_of(&snaps));
    assert_eq!(
        sc_of(&snaps).get("shell").and_then(JsonValue::as_str),
        Some("bash")
    );

    let st = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"state","arguments":{"include_env":true}}}"#,
    )
    .expect("state");
    assert_clean_payload(sc_of(&st));
    assert_eq!(
        sc_of(&st)
            .get("env")
            .and_then(|e| e.get("K"))
            .and_then(JsonValue::as_str),
        Some("v")
    );

    let restore_miss = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"restore","arguments":{"name":"missing"}}}"#,
    )
    .expect("restore miss");
    assert_eq!(
        restore_miss
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_clean_payload(sc_of(&restore_miss));
    assert_eq!(
        sc_of(&restore_miss)
            .get("shell")
            .and_then(JsonValue::as_str),
        Some("bash")
    );

    let restore_ok = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"restore","arguments":{"name":"s1"}}}"#,
    )
    .expect("restore ok");
    assert_clean_payload(sc_of(&restore_ok));
    assert_eq!(
        restore_ok
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    let reset = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"reset"}}"#,
    )
    .expect("reset");
    assert_clean_payload(sc_of(&reset));
    assert_eq!(
        sc_of(&reset).get("shell").and_then(JsonValue::as_str),
        Some("bash")
    );
}

#[test]
fn lazy_multi_shell_isolation_snapshots_and_reset() {
    let cfg = test_cfg(ExecPolicy::default());
    let mut rt = AgentRuntime::open_headless(&cfg).expect("open headless");

    assert!(rt.is_slot_initialized(ShellSlot::Bash));
    assert!(!rt.is_slot_initialized(ShellSlot::Zsh));
    assert!(!rt.is_slot_initialized(ShellSlot::Sh));
    assert!(!rt.is_slot_initialized(ShellSlot::Dash));

    // inspect and snapshots do not initialize target slots.
    let ins = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inspect","arguments":{"shell":"zsh","command":"print -r -- ok"}}}"#,
    )
    .expect("inspect zsh");
    assert_eq!(
        sc_of(&ins).get("shell").and_then(JsonValue::as_str),
        Some("zsh")
    );
    assert!(!rt.is_slot_initialized(ShellSlot::Zsh));

    let snaps = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"snapshots","arguments":{"shell":"dash"}}}"#,
    )
    .expect("snapshots dash");
    let sc_snaps = sc_of(&snaps);
    assert_clean_payload(sc_snaps);
    assert_eq!(
        sc_snaps.get("shell").and_then(JsonValue::as_str),
        Some("dash")
    );
    assert_eq!(
        sc_snaps.get("snapshots"),
        Some(&JsonValue::Array(Vec::new()))
    );
    assert!(!rt.is_slot_initialized(ShellSlot::Dash));

    // Populate bash, zsh (1-indexed arrays + $ZSH_VERSION), sh, and dash independently.
    let _ = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"exec","arguments":{"command":"export V=from_bash; bfn() { echo b; }"}}}"#,
    )
    .expect("bash exec");
    let z_res = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"exec","arguments":{"shell":"zsh","command":"export V=from_zsh; arr=(one two); print -r -- \"${arr[1]}:${ZSH_VERSION:+yes}\""}}}"#,
    )
    .expect("zsh exec");
    assert_eq!(
        sc_of(&z_res).get("stdout").and_then(JsonValue::as_str),
        Some("one:yes\n")
    );
    let _ = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"exec","arguments":{"shell":"sh","command":"export V=from_sh"}}}"#,
    )
    .expect("sh exec");
    let _ = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"exec","arguments":{"shell":"dash","command":"export V=from_dash"}}}"#,
    )
    .expect("dash exec");
    assert!(rt.is_slot_initialized(ShellSlot::Zsh));
    assert!(rt.is_slot_initialized(ShellSlot::Sh));
    assert!(rt.is_slot_initialized(ShellSlot::Dash));

    // Verify variables are isolated per slot.
    for (shell, expected) in [
        ("bash", "from_bash\n"),
        ("zsh", "from_zsh\n"),
        ("sh", "from_sh\n"),
        ("dash", "from_dash\n"),
    ] {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"exec","arguments":{{"shell":"{shell}","command":"echo $V"}}}}}}"#
        );
        let resp = send(&mut rt, line.as_bytes()).expect("read V");
        assert_eq!(
            sc_of(&resp).get("stdout").and_then(JsonValue::as_str),
            Some(expected),
            "shell={shell}"
        );
    }

    // Snapshots are per-slot.
    let _ = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"snapshot","arguments":{"shell":"zsh","name":"cp"}}}"#,
    )
    .expect("zsh snap");
    let b_snaps = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"snapshots","arguments":{"shell":"bash"}}}"#,
    )
    .expect("bash snaps");
    assert_eq!(
        sc_of(&b_snaps).get("snapshots"),
        Some(&JsonValue::Array(Vec::new()))
    );
    let z_snaps = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"snapshots","arguments":{"shell":"zsh"}}}"#,
    )
    .expect("zsh snaps");
    assert_eq!(
        sc_of(&z_snaps).get("snapshots"),
        Some(&JsonValue::Array(vec![JsonValue::Str("cp".to_owned())]))
    );

    // Single-shell reset on non-active sh drops it back to None without affecting others.
    let rs_sh = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"reset","arguments":{"shell":"sh"}}}"#,
    )
    .expect("reset sh");
    assert_eq!(
        sc_of(&rs_sh).get("shell").and_then(JsonValue::as_str),
        Some("sh")
    );
    assert!(!rt.is_slot_initialized(ShellSlot::Sh));
    assert!(rt.is_slot_initialized(ShellSlot::Zsh));

    // Single-shell reset on active dash rebuilds dash at initial_cwd without clearing zsh.
    let rs_dash = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"reset","arguments":{"shell":"dash"}}}"#,
    )
    .expect("reset dash");
    assert_eq!(
        sc_of(&rs_dash).get("shell").and_then(JsonValue::as_str),
        Some("dash")
    );
    let d_after = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"exec","arguments":{"shell":"dash","command":"echo ${V:-unset}"}}}"#,
    )
    .expect("dash after reset");
    assert_eq!(
        sc_of(&d_after).get("stdout").and_then(JsonValue::as_str),
        Some("unset\n")
    );
    let z_still = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"exec","arguments":{"shell":"zsh","command":"echo $V"}}}"#,
    )
    .expect("zsh still set");
    assert_eq!(
        sc_of(&z_still).get("stdout").and_then(JsonValue::as_str),
        Some("from_zsh\n")
    );

    // Reset non-active default slot (bash) rebuilds bash without dropping zsh.
    let rs_bash = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"reset","arguments":{"shell":"bash"}}}"#,
    )
    .expect("reset bash");
    assert_eq!(
        sc_of(&rs_bash).get("shell").and_then(JsonValue::as_str),
        Some("bash")
    );
    assert!(rt.is_slot_initialized(ShellSlot::Bash));
    assert!(rt.is_slot_initialized(ShellSlot::Zsh));

    // Full reset({}) drops non-default slots and rebuilds bash.
    let rs_all = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"reset","arguments":{}}}"#,
    )
    .expect("reset all");
    assert_eq!(
        sc_of(&rs_all).get("shell").and_then(JsonValue::as_str),
        Some("bash")
    );
    assert!(rt.is_slot_initialized(ShellSlot::Bash));
    assert!(!rt.is_slot_initialized(ShellSlot::Zsh));
    assert!(!rt.is_slot_initialized(ShellSlot::Sh));
    assert!(!rt.is_slot_initialized(ShellSlot::Dash));
}

#[test]
fn snapshot_limit_16_is_enforced_per_slot() {
    let cfg = test_cfg(ExecPolicy::default());
    let mut rt = AgentRuntime::open_headless(&cfg).expect("open headless");

    for i in 0..16 {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":{i},"method":"tools/call","params":{{"name":"snapshot","arguments":{{"name":"s{i:02}"}}}}}}"#
        );
        let resp = send(&mut rt, line.as_bytes()).expect("snap ok");
        assert_eq!(
            resp.get("result")
                .and_then(|r| r.get("isError"))
                .and_then(JsonValue::as_bool),
            Some(false)
        );
    }
    let overflow = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"snapshot","arguments":{"name":"s16"}}}"#,
    )
    .expect("snap overflow");
    assert_eq!(
        overflow
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_clean_payload(sc_of(&overflow));
    // Another slot still has its own independent 16-snapshot budget.
    let zsh_snap = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":17,"method":"tools/call","params":{"name":"snapshot","arguments":{"shell":"zsh","name":"z0"}}}"#,
    )
    .expect("zsh snap ok");
    assert_eq!(
        zsh_snap
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );
}

#[test]
fn protocol_validation_errors_and_policy_denial() {
    let cfg = test_cfg(ExecPolicy {
        no_write_redir: true,
        ..ExecPolicy::default()
    });
    let mut rt = AgentRuntime::open_headless(&cfg).expect("open headless");

    for bad in [
        b"bad\xffutf8".as_slice(),
        br#"{bad"#.as_slice(),
        br#"{"jsonrpc":"1.0","method":"ping","x":[1,]}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"echo",}}}"#.as_slice(),
        br#"[1,2] trailing"#.as_slice(),
    ] {
        let resp = send(&mut rt, bad).expect("parse error");
        assert_eq!(err_code(&resp), Some(-32700), "line={bad:?} resp={resp:?}");
        assert_eq!(resp.get("id"), Some(&JsonValue::Null));
    }

    for bad in [
        br#"[1,2,3]"#.as_slice(),
        br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#.as_slice(),
        br#"{"jsonrpc":2,"id":2,"method":"ping"}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":3}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":4,"method":""}"#.as_slice(),
        br#"{"jsonrpc":"2.0","method":123}"#.as_slice(),
    ] {
        let resp = send(&mut rt, bad).expect("invalid request");
        assert_eq!(err_code(&resp), Some(-32600), "line={bad:?} resp={resp:?}");
    }

    let unknown_m = send(&mut rt, br#"{"jsonrpc":"2.0","id":9,"method":"nope"}"#).expect("m");
    assert_eq!(err_code(&unknown_m), Some(-32601));

    for bad in [
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":[]}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":""}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nope"}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":[]}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","extra":1}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","name":"y"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inspect","arguments":{"command":"x","shell":"fish"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inspect","arguments":{"command":"x","shell":null}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","shell":"fish"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"snapshot","arguments":{"name":"s","shell":"ksh"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"restore","arguments":{"name":"s","shell":"rbash"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"state","arguments":{"shell":"fish"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"snapshots","arguments":{"shell":"fish"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"reset","arguments":{"shell":"fish"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inspect","arguments":{"command":"x","dialect":"bash"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","dialect":"bash"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","stdin":1}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","cwd":1}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","max_output":true}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","max_output":1.5}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","max_output":-1}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","timeout_ms":null}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","truncate":"bogus"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","env":[]}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","env":{"":"1"}}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","env":{"A=B":"1"}}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","env":{"A":1}}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"snapshot","arguments":{"name":""}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"restore","arguments":{"name":""}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"state","arguments":{"include_env":"yes"}}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"reset","arguments":{"extra":1}}}"#.as_slice(),
    ] {
        let resp = send(&mut rt, bad).expect("invalid params");
        assert_eq!(err_code(&resp), Some(-32602), "line={bad:?} resp={resp:?}");
    }

    let denied = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"inspect","arguments":{"command":"echo x > out"}}}"#,
    )
    .expect("denied");
    assert_eq!(
        denied
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_clean_payload(sc_of(&denied));

    let bad_cwd = send(
        &mut rt,
        br#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"exec","arguments":{"command":"echo x","cwd":"/nonexistent/osh_mcp_cwd"}}}"#,
    )
    .expect("bad cwd");
    assert_eq!(
        bad_cwd
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_clean_payload(sc_of(&bad_cwd));
}
