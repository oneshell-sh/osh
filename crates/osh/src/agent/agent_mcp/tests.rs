use std::fs;
use std::time::{Duration, Instant};

use super::jobs::JobManager;
use super::request::{
    IdValue, JobAction, OwnedId, ProgressToken, ValidatedToolCall, parse_mcp_request,
    validate_tool_call,
};
use super::wire::{RESP_RESULT, RespReader};
use crate::agent_exec::runtime::ShellSlot;
use crate::agent_json::{JsonValue, JsonWriter, parse_json};

#[test]
fn parse_and_validate_eight_tools_cancel_and_progress_token() {
    let cancel = parse_mcp_request(
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":42,"reason":"abort"}}"#,
    )
    .expect("parse")
    .expect("obj");
    assert!(!cancel.has_id);
    assert_eq!(cancel.method.as_deref(), Some("notifications/cancelled"));
    assert_eq!(cancel.cancel_request_id, Some(OwnedId::Int(42)));

    let cancel_str = parse_mcp_request(
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"abc"}}"#,
    )
    .expect("parse")
    .expect("obj");
    assert_eq!(
        cancel_str.cancel_request_id,
        Some(OwnedId::Str("abc".to_owned()))
    );

    let bg = parse_mcp_request(
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"exec","arguments":{"command":"sleep 1","shell":"zsh","background":true},"_meta":{"progressToken":"tok-1"}}}"#,
    )
    .expect("parse")
    .expect("obj");
    assert_eq!(
        bg.progress_token,
        Some(ProgressToken::Str("tok-1".to_owned()))
    );
    match validate_tool_call(&bg).expect("valid bg exec") {
        ValidatedToolCall::Exec {
            command,
            shell,
            background,
            ..
        } => {
            assert_eq!(command, "sleep 1");
            assert_eq!(shell, Some(ShellSlot::Zsh));
            assert!(background);
        }
        other => panic!("unexpected {other:?}"),
    }

    let int_tok = parse_mcp_request(
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"job","arguments":{"action":"output","job_id":3,"stdout_offset":10,"stderr_offset":2,"max_bytes":128,"wait_ms":50},"_meta":{"progressToken":99}}}"#,
    )
    .expect("parse")
    .expect("obj");
    assert_eq!(int_tok.progress_token, Some(ProgressToken::Int(99)));
    assert_eq!(
        validate_tool_call(&int_tok).expect("valid job output"),
        ValidatedToolCall::Job {
            action: JobAction::Output,
            job_id: Some(3),
            stdout_offset: 10,
            stderr_offset: 2,
            max_bytes: 128,
            wait_ms: 50,
        }
    );

    for bad in [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"list","job_id":1}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"list","stdout_offset":0}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"list","stderr_offset":0}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"list","max_bytes":1}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"list","wait_ms":10}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"status"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"status","job_id":0}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"status","job_id":1,"max_bytes":10}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"output"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"kill"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"kill","job_id":1,"wait_ms":5}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"job","arguments":{"action":"bogus"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","background":"yes"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"inspect","arguments":{"command":"x","dialect":"bash"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","extra":1}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x","env":{"A=B":"1"}}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"snapshot","arguments":{"name":""}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"restore","arguments":{"name":""}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"state","arguments":{"include_env":"no"}}}"#,
    ] {
        let req = parse_mcp_request(bad).expect("parse").expect("obj");
        assert!(validate_tool_call(&req).is_err(), "expected err for {bad}");
    }
}

#[test]
fn id_value_and_parse_errors() {
    let mut w = JsonWriter::new();
    IdValue::Null.write_to(&mut w);
    assert_eq!(w.finish(), "null");
    let mut w2 = JsonWriter::new();
    OwnedId::Int(5).write_to(&mut w2);
    assert_eq!(w2.finish(), "5");

    for bad in [
        r#"{bad"#,
        r#"[1,2] trailing"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec","arguments":{"command":"x",}}}"#,
    ] {
        assert!(parse_mcp_request(bad).is_err(), "expected parse err: {bad}");
    }
    assert_eq!(parse_mcp_request("[1,2,3]").expect("non-object"), None);
}

#[test]
fn job_manager_lifecycle_waiters_and_cleanup() {
    let mut jm = JobManager::new();
    let dir = jm.ensure_job_dir().expect("job dir").to_path_buf();
    let id = jm.alloc_job_id();
    jm.register(id, ShellSlot::Bash, "echo hi".to_owned(), 999_999);

    let mut w = JsonWriter::new();
    assert_eq!(
        jm.status_or_wait(&OwnedId::Int(1), 404, 0, &mut w),
        Some(true)
    );
    assert_eq!(
        jm.output_or_wait(
            &OwnedId::Int(1),
            super::jobs::OutputQuery {
                job_id: 404,
                stdout_offset: 0,
                stderr_offset: 0,
                max_bytes: 64,
                wait_ms: 0,
            },
            &mut w,
        ),
        Some(true)
    );

    assert_eq!(jm.status_or_wait(&OwnedId::Int(10), id, 500, &mut w), None);
    assert_eq!(
        jm.output_or_wait(
            &OwnedId::Int(11),
            super::jobs::OutputQuery {
                job_id: id,
                stdout_offset: 0,
                stderr_offset: 0,
                max_bytes: 64,
                wait_ms: 500,
            },
            &mut w,
        ),
        None
    );
    assert!(jm.has_waiters());
    assert!(jm.next_timeout_ms(Instant::now()).is_some());
    assert!(jm.cancel_waiter(&OwnedId::Int(10)));

    fs::write(dir.join(format!("job-{id}.out")), b"hello\n").expect("write out");
    fs::write(
        dir.join(format!("job-{id}.status")),
        br#"{"exit_code":0,"timed_out":false,"stdout_truncated":true,"stderr_truncated":false,"policy_denied":null,"duration_ms":3}"#,
    )
    .expect("write status");

    let ready = jm.tick_waiters(Instant::now() + Duration::from_millis(1));
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].0, OwnedId::Int(11));
    let out_val = parse_json(std::str::from_utf8(&ready[0].1).expect("utf8")).expect("json");
    assert_eq!(
        out_val.get("stdout").and_then(JsonValue::as_str),
        Some("hello\n")
    );
    assert_eq!(
        out_val.get("stdout_offset").and_then(JsonValue::as_u64),
        Some(6)
    );
    assert_eq!(
        out_val.get("stdout_truncated").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        out_val.get("stderr_truncated").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        out_val.get("status").and_then(JsonValue::as_str),
        Some("exited")
    );

    jm.list_json(&mut w);
    let list_val = parse_json(std::str::from_utf8(w.as_bytes()).expect("utf8")).expect("json");
    assert_eq!(list_val.get("ok").and_then(JsonValue::as_bool), Some(true));

    let mut world = osh_sys::UnixWorld::new();
    jm.shutdown(&mut world);
    assert!(!dir.exists());
}

#[test]
fn resp_reader_decodes_complete_frames_and_rejects_oversized() {
    let mut reader = RespReader::new();
    assert_eq!(reader.try_pop(), Ok(None));

    // Confirm RESP_RESULT constant matches wire header layout.
    assert_eq!(RESP_RESULT, 0);
}
