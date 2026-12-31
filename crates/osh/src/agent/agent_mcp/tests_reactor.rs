use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, Instant};

use osh_core::{DialectId, Fd, SmallBytes};
use osh_state::ExecPolicy;
use osh_sys::{FdIo, UnixWorld};

use super::jobs::JobManager;
use super::reactor::{
    ProtoFds, Reactor, SlotState, wrap_tool_result, write_jsonrpc_error, write_progress,
};
use super::request::{IdValue, OwnedId, ProgressToken};
use super::wire::{
    OwnedExecArgs, RESP_RESULT, RespReader, WorkerReq, encode_req, read_req_frame, write_resp_frame,
};
use super::worker::{WorkerState, dispatch_worker_req};
use crate::agent_exec::proto::{StaticPolicyCache, build_static_policy};
use crate::agent_exec::runtime::{SLOT_COUNT, ShellSlot, WRITER_INIT_CAP};
use crate::agent_exec::{
    AgentSessionConfig, TruncateMode, build_slot_session, open_anon_capture_fd, open_devnull_high,
};
use crate::agent_json::{JsonValue, JsonWriter, parse_json};

fn test_cfg(policy: ExecPolicy) -> AgentSessionConfig {
    AgentSessionConfig {
        dialect: DialectId::Bash,
        shell: "bash".to_owned(),
        cwd: None,
        max_output: 1024 * 1024,
        max_job_output: 16 * 1024 * 1024,
        max_response_bytes: 0,
        timeout_ms: 0,
        truncate: TruncateMode::Middle,
        jit_enabled: false,
        clear_env: true,
        env_overrides: vec![("PATH".into(), "/usr/bin:/bin".into())],
        audit_log: None,
        policy,
    }
}

fn make_worker_state<'a>(
    slot: ShellSlot,
    cfg: &'a AgentSessionConfig,
    env_pairs: &'a [(SmallBytes, SmallBytes)],
    initial_cwd: &'a str,
) -> (WorkerState<'a>, Fd, Fd) {
    let (session, cwd) = build_slot_session(
        cfg,
        slot.dialect(),
        slot.as_str(),
        env_pairs,
        Some(initial_cwd),
        Some(initial_cwd),
    )
    .expect("session");
    let mut tmp = UnixWorld::new();
    let (req_r, req_w) = tmp.pipe_cloexec().expect("req pipe");
    let (resp_r, resp_w) = tmp.pipe_cloexec().expect("resp pipe");
    let cap_out = open_anon_capture_fd(&mut tmp).expect("cap out");
    let cap_err = open_anon_capture_fd(&mut tmp).expect("cap err");
    let devnull = open_devnull_high(&mut tmp).expect("devnull");
    let cwd_cache = (session.world.cwd_epoch(), cwd);
    let _ = tmp.close_fd(req_w);
    let st = WorkerState {
        slot,
        cfg,
        env_pairs,
        initial_cwd,
        session,
        cwd_cache,
        snapshots: BTreeMap::new(),
        static_policy: build_static_policy(&cfg.policy),
        static_policy_cache: StaticPolicyCache::new(),
        req_r,
        resp_w,
        cap_out,
        cap_err,
        devnull,
    };
    (st, resp_r, req_r)
}

fn read_worker_resp(world: &mut UnixWorld, resp_r: Fd) -> (u8, bool, JsonValue) {
    let mut reader = RespReader::new();
    let _ = world.set_nonblock(resp_r, true);
    let _ = reader.poll_read(world, resp_r);
    let frame = reader.try_pop().expect("pop ok").expect("frame");
    let val = if frame.payload.is_empty() {
        JsonValue::Null
    } else {
        parse_json(std::str::from_utf8(&frame.payload).expect("utf8")).expect("json")
    };
    (frame.kind, frame.is_error, val)
}

fn close_worker_fds(st: &mut WorkerState<'_>, resp_r: Fd) {
    for fd in [
        st.req_r, st.resp_w, resp_r, st.cap_out, st.cap_err, st.devnull,
    ] {
        let _ = st.session.world.close_fd(fd);
    }
}

#[test]
fn worker_dispatch_covers_exec_snapshots_state_reset_and_errors() {
    let dir = std::env::temp_dir().join(format!("osh-mcp-unit-w-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    let dir_s = dir.to_string_lossy().into_owned();

    let cfg = test_cfg(ExecPolicy {
        no_write_redir: true,
        ..ExecPolicy::default()
    });
    let env_pairs = vec![(SmallBytes::from("PATH"), SmallBytes::from("/usr/bin:/bin"))];
    let (mut st, resp_r, _) = make_worker_state(ShellSlot::Bash, &cfg, &env_pairs, &dir_s);
    let mut writer = JsonWriter::with_capacity(WRITER_INIT_CAP);

    let exec_ok = OwnedExecArgs {
        command: "export A=1; fn() { echo ok; }; alias hi='echo hi'; echo $A:$TURN".to_owned(),
        stdin: Some("ignored".to_owned()),
        max_output: Some(64),
        timeout_ms: Some(500),
        truncate: Some("tail".to_owned()),
        cwd: Some(dir_s.clone()),
        env: Some(vec![("TURN".to_owned(), "t".to_owned())]),
    };
    dispatch_worker_req(&mut st, WorkerReq::Exec(exec_ok), &mut writer).expect("exec");
    let (k, is_err, val) = read_worker_resp(&mut st.session.world, resp_r);
    assert_eq!(k, RESP_RESULT);
    assert!(!is_err);
    assert_eq!(val.get("ok").and_then(JsonValue::as_bool), Some(true));

    // Bad truncate, bad cwd, bad env, policy denial.
    for bad_args in [
        OwnedExecArgs {
            command: "echo x".to_owned(),
            stdin: None,
            max_output: None,
            timeout_ms: None,
            truncate: Some("bad".to_owned()),
            cwd: None,
            env: None,
        },
        OwnedExecArgs {
            command: "echo x".to_owned(),
            stdin: None,
            max_output: None,
            timeout_ms: None,
            truncate: None,
            cwd: Some("/nonexistent/osh-mcp-unit-dir".to_owned()),
            env: None,
        },
        OwnedExecArgs {
            command: "echo x".to_owned(),
            stdin: None,
            max_output: None,
            timeout_ms: None,
            truncate: None,
            cwd: None,
            env: Some(vec![("A=B".to_owned(), "1".to_owned())]),
        },
        OwnedExecArgs {
            command: "echo x > out.txt".to_owned(),
            stdin: None,
            max_output: None,
            timeout_ms: None,
            truncate: None,
            cwd: None,
            env: None,
        },
    ] {
        dispatch_worker_req(&mut st, WorkerReq::Exec(bad_args), &mut writer).expect("exec bad");
        let (_, is_err, _) = read_worker_resp(&mut st.session.world, resp_r);
        assert!(is_err);
    }

    // Snapshot limit 16, snapshots list, restore hit/miss, state with/without env, reset, drain.
    for i in 0..16 {
        dispatch_worker_req(
            &mut st,
            WorkerReq::Snapshot {
                name: format!("s{i:02}"),
            },
            &mut writer,
        )
        .expect("snap");
        let (_, is_err, _) = read_worker_resp(&mut st.session.world, resp_r);
        assert!(!is_err);
    }
    dispatch_worker_req(
        &mut st,
        WorkerReq::Snapshot {
            name: "overflow".to_owned(),
        },
        &mut writer,
    )
    .expect("snap overflow");
    assert!(read_worker_resp(&mut st.session.world, resp_r).1);

    dispatch_worker_req(&mut st, WorkerReq::Snapshots, &mut writer).expect("snaps");
    assert!(!read_worker_resp(&mut st.session.world, resp_r).1);

    dispatch_worker_req(
        &mut st,
        WorkerReq::Restore {
            name: "missing".to_owned(),
        },
        &mut writer,
    )
    .expect("restore miss");
    assert!(read_worker_resp(&mut st.session.world, resp_r).1);

    dispatch_worker_req(
        &mut st,
        WorkerReq::Restore {
            name: "s00".to_owned(),
        },
        &mut writer,
    )
    .expect("restore ok");
    assert!(!read_worker_resp(&mut st.session.world, resp_r).1);

    dispatch_worker_req(&mut st, WorkerReq::State { include_env: true }, &mut writer)
        .expect("state");
    assert!(!read_worker_resp(&mut st.session.world, resp_r).1);

    dispatch_worker_req(
        &mut st,
        WorkerReq::State { include_env: false },
        &mut writer,
    )
    .expect("state no env");
    assert!(!read_worker_resp(&mut st.session.world, resp_r).1);

    dispatch_worker_req(&mut st, WorkerReq::DrainCancel, &mut writer).expect("drain");
    assert!(!read_worker_resp(&mut st.session.world, resp_r).1);

    dispatch_worker_req(&mut st, WorkerReq::Reset, &mut writer).expect("reset");
    assert!(!read_worker_resp(&mut st.session.world, resp_r).1);

    // Also cover execute_bg_command in-process (policy deny, normal, timeout).
    let bg_deny = OwnedExecArgs {
        command: "echo no > denied.txt".to_owned(),
        stdin: None,
        max_output: None,
        timeout_ms: Some(0),
        truncate: None,
        cwd: Some(dir_s.clone()),
        env: Some(vec![("BG".to_owned(), "1".to_owned())]),
    };
    let rc_deny = super::worker_bg::execute_bg_command(&mut st, 1, &dir, &bg_deny, false);
    assert_eq!(rc_deny, 126);

    let bg_ok = OwnedExecArgs {
        command: "true".to_owned(),
        stdin: None,
        max_output: None,
        timeout_ms: Some(500),
        truncate: None,
        cwd: Some(dir_s.clone()),
        env: Some(vec![("BG".to_owned(), "2".to_owned())]),
    };
    let rc_ok = super::worker_bg::execute_bg_command(&mut st, 2, &dir, &bg_ok, false);
    assert_eq!(rc_ok, 0);

    close_worker_fds(&mut st, resp_r);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wire_io_and_reactor_control_plane_helpers() {
    let mut world = UnixWorld::new();
    let (rfd, wfd) = world.pipe_cloexec().expect("pipe");
    let frame = encode_req(&WorkerReq::State { include_env: false });
    crate::agent_exec::write_all_raw(&mut world, wfd, &frame).expect("write req");
    let decoded = read_req_frame(&mut world, rfd)
        .expect("read")
        .expect("some");
    assert_eq!(decoded, WorkerReq::State { include_env: false });

    write_resp_frame(&mut world, wfd, RESP_RESULT, false, br#"{"ok":true}"#).expect("write resp");
    let _ = world.set_nonblock(rfd, true);
    let mut reader = RespReader::new();
    assert!(reader.poll_read(&mut world, rfd).is_ok());
    let resp = reader.try_pop().expect("pop").expect("resp");
    assert_eq!(resp.kind, RESP_RESULT);
    let _ = world.close_fd(rfd);
    let _ = world.close_fd(wfd);

    // Reactor direct in-process protocol paths (no fork).
    let cfg = test_cfg(ExecPolicy::default());
    let (in_r, in_w) = world.pipe_cloexec().expect("in pipe");
    let (out_r, out_w) = world.pipe_cloexec().expect("out pipe");
    let (err_r, err_w) = world.pipe_cloexec().expect("err pipe");
    let _ = world.set_nonblock(in_r, true);
    let _ = world.set_nonblock(out_r, true);
    let mut reactor = Reactor {
        cfg: &cfg,
        env_pairs: Vec::new(),
        initial_cwd: "/tmp".to_owned(),
        default_slot: ShellSlot::Bash,
        fds: ProtoFds {
            proto_in: in_r,
            proto_out: out_w,
            proto_err: err_w,
        },
        world,
        slots: std::array::from_fn(|_| SlotState::default()),
        jobs: JobManager::new(),
        reset_barriers: std::collections::VecDeque::new(),
        next_barrier_id: 1,
        eof_seen: false,
        write_failed: false,
        is_worker_child: false,
        child_exit_code: 0,
        in_buf: Vec::new(),
        payload_buf: JsonWriter::with_capacity(256),
        out_buf: JsonWriter::with_capacity(256),
    };

    let mut w = JsonWriter::new();
    write_jsonrpc_error(&mut w, &IdValue::Int(1), -32600, "bad");
    assert!(
        std::str::from_utf8(w.as_bytes())
            .expect("u")
            .contains("-32600")
    );
    wrap_tool_result(&mut w, &OwnedId::Int(2), br#"{"ok":true}"#, false);
    assert!(
        std::str::from_utf8(w.as_bytes())
            .expect("u")
            .contains("structuredContent")
    );
    write_progress(&mut w, &ProgressToken::Str("p".to_owned()), 250, "bash");
    assert!(
        std::str::from_utf8(w.as_bytes())
            .expect("u")
            .contains("notifications/progress")
    );

    let input = concat!(
        "\n",
        "bad\n",
        "[1,2]\n",
        "{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\",\"params\":[]}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"initialize\",\"params\":{\"protocolVersion\":9}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"nope\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"tools/call\",\"params\":{\"name\":\"inspect\",\"arguments\":{\"command\":\"echo ok\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"snapshots\",\"arguments\":{\"shell\":\"dash\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/call\",\"params\":{\"name\":\"reset\",\"arguments\":{\"shell\":\"zsh\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"tools/call\",\"params\":{\"name\":\"reset\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":13,\"method\":\"tools/call\",\"params\":{\"name\":\"job\",\"arguments\":{\"action\":\"list\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":14,\"method\":\"tools/call\",\"params\":{\"name\":\"job\",\"arguments\":{\"action\":\"status\",\"job_id\":1}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":15,\"method\":\"tools/call\",\"params\":{\"name\":\"job\",\"arguments\":{\"action\":\"output\",\"job_id\":1}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":16,\"method\":\"tools/call\",\"params\":{\"name\":\"job\",\"arguments\":{\"action\":\"kill\",\"job_id\":1}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":17,\"method\":\"tools/call\",\"params\":{\"name\":\"job\",\"arguments\":{\"action\":\"list\",\"job_id\":1}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":999}}\n",
    );
    crate::agent_exec::write_all_raw(&mut reactor.world, in_w, input.as_bytes()).expect("write in");
    reactor.drain_proto_in();
    reactor.tick_timers(Instant::now() + Duration::from_millis(1));
    assert!((0..SLOT_COUNT).all(|i| reactor.slots[i].worker.is_none()));

    let mut out_bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reactor.world.read_fd(out_r, &mut chunk) {
        if n == 0 {
            break;
        }
        out_bytes.extend_from_slice(&chunk[..n]);
    }
    assert!(!out_bytes.is_empty());

    let _ = reactor.world.close_fd(in_w);
    let _ = reactor.world.close_fd(out_r);
    let _ = reactor.world.close_fd(err_r);
    reactor.fds.close(&mut reactor.world);
}
