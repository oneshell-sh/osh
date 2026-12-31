//! Forked per-slot resident shell worker and double-fork detached background job launcher.

use std::borrow::Cow;
use std::collections::BTreeMap;

use osh_core::{Fd, NulFreeBytes, Pgid, Pid, SmallBytes};
use osh_state::{ExecPolicy, ShellState};
use osh_sys::{
    FdIo, ForkOutcome, FsOps, ProcessOps, SigDisp, SignalOps, SignalSet, TtyOps, UnixWorld,
};

use super::wire::{
    OwnedExecArgs, RESP_CANCELLED, RESP_RESULT, RespReader, WorkerReq, read_req_frame,
    write_resp_frame,
};
use super::worker_bg::handle_spawn_bg;
use crate::agent_exec::proto::{StaticPolicyCache, build_static_policy};
use crate::agent_exec::runtime::{
    EnvOverride, MAX_SNAPSHOTS, ShellSlot, WRITER_INIT_CAP, WRITER_MAX_CAP, write_tool_error,
};
use crate::agent_exec::runtime_env::{
    apply_temp_env, restore_saved_cwd, restore_temp_env, set_shell_pwd, sorted_alias_names,
    sorted_function_names,
};
use crate::agent_exec::{
    AgentSessionConfig, SIG_USR2, TruncateMode, TurnOptions, build_slot_session, current_cwd,
    dup_saved_fd, exec_turn_raw, open_anon_capture_fd, open_devnull_high, resolve_cwd,
    snapshot_exported_env,
};
use crate::agent_json::JsonWriter;
use crate::session::ShellSession;

/// Reactor-side handle to a lazily forked resident shell worker process.
pub(super) struct SlotWorker {
    pub(super) pid: Pid,
    pub(super) req_w: Fd,
    pub(super) resp_r: Fd,
    pub(super) resp_reader: RespReader,
}

impl SlotWorker {
    pub(super) fn fds(&self) -> [Fd; 2] {
        [self.req_w, self.resp_r]
    }
}

/// Result of [`spawn_slot_worker`], returning cleanly in both parent and child processes.
pub(super) enum SpawnOutcome {
    Parent(SlotWorker),
    ChildExited(i32),
}

/// Forks a resident worker for `slot`, isolating FDs and placing it in its own process group.
pub(super) fn spawn_slot_worker(
    world: &mut UnixWorld,
    slot: ShellSlot,
    cfg: &AgentSessionConfig,
    env_pairs: &[(SmallBytes, SmallBytes)],
    initial_cwd: &str,
    fds_to_close_in_child: &[Fd],
) -> Result<SpawnOutcome, String> {
    let (req_r, req_w) = world
        .pipe_cloexec()
        .map_err(|e| format!("failed to create worker req pipe: {}", e.reason()))?;
    let (resp_r, resp_w) = match world.pipe_cloexec() {
        Ok(pair) => pair,
        Err(e) => {
            let _ = world.close_fd(req_r);
            let _ = world.close_fd(req_w);
            return Err(format!("failed to create worker resp pipe: {}", e.reason()));
        }
    };

    match world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            for &fd in fds_to_close_in_child {
                let _ = world.close_fd(fd);
            }
            let _ = world.close_fd(req_w);
            let _ = world.close_fd(resp_r);
            let _ = world.setpgid(Pid(0), Pgid(0));
            let code = worker_main(world, slot, cfg, env_pairs, initial_cwd, req_r, resp_w);
            Ok(SpawnOutcome::ChildExited(code))
        }
        Ok(ForkOutcome::Parent { child }) => {
            let _ = world.close_fd(req_r);
            let _ = world.close_fd(resp_w);
            let _ = world.setpgid(child, Pgid(child.0));
            let _ = world.set_nonblock(resp_r, true);
            Ok(SpawnOutcome::Parent(SlotWorker {
                pid: child,
                req_w,
                resp_r,
                resp_reader: RespReader::new(),
            }))
        }
        Err(e) => {
            let _ = world.close_fd(req_r);
            let _ = world.close_fd(req_w);
            let _ = world.close_fd(resp_r);
            let _ = world.close_fd(resp_w);
            Err(format!("failed to fork shell worker: {}", e.reason()))
        }
    }
}

pub(super) struct WorkerState<'a> {
    pub(super) slot: ShellSlot,
    pub(super) cfg: &'a AgentSessionConfig,
    pub(super) env_pairs: &'a [(SmallBytes, SmallBytes)],
    pub(super) initial_cwd: &'a str,
    pub(super) session: ShellSession<UnixWorld>,
    pub(super) cwd_cache: (u64, String),
    pub(super) snapshots: BTreeMap<String, (ShellState, String)>,
    pub(super) static_policy: Option<ExecPolicy>,
    pub(super) static_policy_cache: StaticPolicyCache,
    pub(super) req_r: Fd,
    pub(super) resp_w: Fd,
    pub(super) cap_out: Fd,
    pub(super) cap_err: Fd,
    pub(super) devnull: Fd,
}

fn lift_high(world: &mut UnixWorld, fd: Fd) -> Result<Fd, String> {
    let high = dup_saved_fd(world, fd)?;
    let _ = world.close_fd(fd);
    Ok(high)
}

fn close_worker_fds(world: &mut UnixWorld, fds: &[Fd]) {
    for &fd in fds {
        let _ = world.close_fd(fd);
    }
}

fn worker_main(
    parent_world: &mut UnixWorld,
    slot: ShellSlot,
    cfg: &AgentSessionConfig,
    env_pairs: &[(SmallBytes, SmallBytes)],
    initial_cwd: &str,
    raw_req_r: Fd,
    raw_resp_w: Fd,
) -> i32 {
    let Ok(req_r) = lift_high(parent_world, raw_req_r) else {
        close_worker_fds(parent_world, &[raw_req_r, raw_resp_w]);
        return 1;
    };
    let Ok(resp_w) = lift_high(parent_world, raw_resp_w) else {
        close_worker_fds(parent_world, &[req_r, raw_resp_w]);
        return 1;
    };
    let Ok(cap_out) = open_anon_capture_fd(parent_world) else {
        close_worker_fds(parent_world, &[req_r, resp_w]);
        return 1;
    };
    let Ok(cap_err) = open_anon_capture_fd(parent_world) else {
        close_worker_fds(parent_world, &[req_r, resp_w, cap_out]);
        return 1;
    };
    let Ok(devnull) = open_devnull_high(parent_world) else {
        close_worker_fds(parent_world, &[req_r, resp_w, cap_out, cap_err]);
        return 1;
    };
    let _ = parent_world.dup2(devnull, Fd::STDIN);
    let _ = parent_world.dup2(cap_out, Fd::STDOUT);
    let _ = parent_world.dup2(cap_err, Fd::STDERR);
    let _ = parent_world.set_signal_disposition(SIG_USR2, SigDisp::Catch);

    let (mut session, cwd) = match build_slot_session(
        cfg,
        slot.dialect(),
        slot.as_str(),
        env_pairs,
        Some(initial_cwd),
        Some(initial_cwd),
    ) {
        Ok(pair) => pair,
        Err(_) => {
            close_worker_fds(parent_world, &[req_r, resp_w, cap_out, cap_err, devnull]);
            return 1;
        }
    };
    for fd in [req_r, resp_w, cap_out, cap_err, devnull] {
        session.state.core.private_fds.reserve_target(fd);
    }
    let _ = session
        .world
        .set_signal_disposition(SIG_USR2, SigDisp::Catch);
    let cwd_cache = (session.world.cwd_epoch(), cwd);

    let mut st = WorkerState {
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

    let mut writer = JsonWriter::with_capacity(WRITER_INIT_CAP);
    while let Ok(Some(req)) = read_req_frame(&mut st.session.world, st.req_r) {
        let send_res = dispatch_worker_req(&mut st, req, &mut writer);
        if writer.out.capacity() > WRITER_MAX_CAP {
            writer.out = Vec::with_capacity(WRITER_INIT_CAP);
        } else {
            writer.clear();
        }
        if send_res.is_err() {
            break;
        }
    }
    close_worker_fds(
        &mut st.session.world,
        &[st.req_r, st.resp_w, st.cap_out, st.cap_err, st.devnull],
    );
    0
}

pub(super) fn dispatch_worker_req(
    st: &mut WorkerState<'_>,
    req: WorkerReq,
    writer: &mut JsonWriter,
) -> Result<(), String> {
    match req {
        WorkerReq::Exec(args) => handle_exec(st, &args, writer),
        WorkerReq::Snapshot { name } => {
            let ok = handle_snapshot(st, &name, writer);
            write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_RESULT,
                !ok,
                writer.as_bytes(),
            )
        }
        WorkerReq::Restore { name } => {
            let ok = handle_restore(st, &name, writer);
            write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_RESULT,
                !ok,
                writer.as_bytes(),
            )
        }
        WorkerReq::State { include_env } => {
            handle_state(st, include_env, writer);
            write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_RESULT,
                false,
                writer.as_bytes(),
            )
        }
        WorkerReq::Snapshots => {
            handle_snapshots(st, writer);
            write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_RESULT,
                false,
                writer.as_bytes(),
            )
        }
        WorkerReq::Reset => {
            let ok = handle_reset(st, writer);
            write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_RESULT,
                !ok,
                writer.as_bytes(),
            )
        }
        WorkerReq::SpawnBg {
            job_id,
            job_dir,
            args,
        } => handle_spawn_bg(st, job_id, &job_dir, &args, writer),
        WorkerReq::DrainCancel => {
            let mask = SignalSet::from_raw(1u64 << (SIG_USR2.0 as u32));
            let _ = st.session.world.take_pending_signals_masked(mask);
            st.session.state.core.cancelled = false;
            write_resp_frame(&mut st.session.world, st.resp_w, RESP_RESULT, false, b"")
        }
    }
}

fn handle_exec(
    st: &mut WorkerState<'_>,
    args: &OwnedExecArgs,
    writer: &mut JsonWriter,
) -> Result<(), String> {
    let shell_name = st.slot.as_str();
    let max_output = args
        .max_output
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(st.cfg.max_output);
    let timeout_ms = args.timeout_ms.unwrap_or(st.cfg.timeout_ms);
    let truncate = match args.truncate.as_deref() {
        Some(raw) => match TruncateMode::parse_str(raw) {
            Some(mode) => mode,
            None => {
                write_tool_error(
                    writer,
                    shell_name,
                    "invalid truncate mode: expected head, tail, or middle",
                );
                return write_resp_frame(
                    &mut st.session.world,
                    st.resp_w,
                    RESP_RESULT,
                    true,
                    writer.as_bytes(),
                );
            }
        },
        None => st.cfg.truncate,
    };

    let saved_cwd = match args.cwd.as_deref() {
        Some(dir) => {
            let prev = resolve_cwd(&st.session.world, Some(&mut st.cwd_cache));
            let nfb = match NulFreeBytes::new(dir.as_bytes()) {
                Ok(b) => b,
                Err(_) => {
                    write_tool_error(writer, shell_name, "cwd contains NUL byte");
                    return write_resp_frame(
                        &mut st.session.world,
                        st.resp_w,
                        RESP_RESULT,
                        true,
                        writer.as_bytes(),
                    );
                }
            };
            if let Err(e) = st.session.world.chdir(&nfb) {
                write_tool_error(
                    writer,
                    shell_name,
                    &format!("cannot enter cwd '{dir}': {}", e.reason()),
                );
                return write_resp_frame(
                    &mut st.session.world,
                    st.resp_w,
                    RESP_RESULT,
                    true,
                    writer.as_bytes(),
                );
            }
            let resolved = current_cwd(&st.session.world);
            st.cwd_cache.0 = st.session.world.cwd_epoch();
            st.cwd_cache.1.clone_from(&resolved);
            set_shell_pwd(&mut st.session, &resolved);
            Some(prev)
        }
        None => None,
    };

    let env_borrowed: Option<Vec<EnvOverride<'_>>> = args.env.as_ref().map(|v| {
        v.iter()
            .map(|(k, val)| (Cow::Borrowed(k.as_str()), Cow::Borrowed(val.as_str())))
            .collect()
    });
    let saved_env = match env_borrowed.as_deref() {
        Some(entries) => match apply_temp_env(&mut st.session, entries) {
            Ok(s) => Some(s),
            Err(msg) => {
                if let Some(prev) = saved_cwd {
                    restore_saved_cwd(&mut st.session, &prev, &mut st.cwd_cache);
                }
                write_tool_error(writer, shell_name, &msg);
                return write_resp_frame(
                    &mut st.session.world,
                    st.resp_w,
                    RESP_RESULT,
                    true,
                    writer.as_bytes(),
                );
            }
        },
        None => None,
    };

    let outcome = exec_turn_raw(
        &mut st.session,
        &args.command,
        shell_name,
        &st.cfg.policy,
        TurnOptions {
            stdin: args.stdin.as_deref().filter(|s| !s.is_empty()),
            max_output,
            timeout_ms,
            truncate,
            persistent_stdio: true,
            reuse_fds: Some((st.cap_out, st.cap_err, st.devnull)),
            cached_cwd: Some(&mut st.cwd_cache),
            static_policy: st.static_policy.as_ref(),
            static_policy_cache: Some(&mut st.static_policy_cache),
            cancel_sig: u8::try_from(SIG_USR2.0).ok(),
        },
    );
    if let Some(saved) = saved_env {
        restore_temp_env(&mut st.session, saved);
    }
    if let Some(prev) = saved_cwd {
        restore_saved_cwd(&mut st.session, &prev, &mut st.cwd_cache);
    }
    if outcome.cancelled {
        st.session
            .world
            .restore_agent_capture_bufs(outcome.out_buf, outcome.err_buf);
        return write_resp_frame(&mut st.session.world, st.resp_w, RESP_CANCELLED, false, b"");
    }
    let ok = outcome.ok;
    writer.clear();
    writer.raw("{");
    outcome.write_fields(writer, shell_name);
    writer.raw("}");
    st.session
        .world
        .restore_agent_capture_bufs(outcome.out_buf, outcome.err_buf);
    write_resp_frame(
        &mut st.session.world,
        st.resp_w,
        RESP_RESULT,
        !ok,
        writer.as_bytes(),
    )
}

fn handle_snapshot(st: &mut WorkerState<'_>, name: &str, writer: &mut JsonWriter) -> bool {
    let shell_name = st.slot.as_str();
    if !st.snapshots.contains_key(name) && st.snapshots.len() >= MAX_SNAPSHOTS {
        write_tool_error(writer, shell_name, "snapshot limit reached (max 16)");
        return false;
    }
    let cwd = resolve_cwd(&st.session.world, Some(&mut st.cwd_cache));
    st.snapshots
        .insert(name.to_owned(), (st.session.state.clone(), cwd.clone()));
    writer.clear();
    writer.raw("{\"ok\":true,\"shell\":");
    writer.write_str(shell_name);
    writer.raw(",\"name\":");
    writer.write_str(name);
    writer.raw(",\"cwd\":");
    writer.write_str(&cwd);
    writer.raw(",\"snapshot_count\":");
    writer.write_u64(u64::try_from(st.snapshots.len()).unwrap_or(u64::MAX));
    writer.raw("}");
    true
}

fn handle_restore(st: &mut WorkerState<'_>, name: &str, writer: &mut JsonWriter) -> bool {
    let shell_name = st.slot.as_str();
    let Some((saved_state, saved_cwd)) = st.snapshots.get(name) else {
        write_tool_error(writer, shell_name, &format!("unknown snapshot: {name}"));
        return false;
    };
    if *saved_cwd != st.cwd_cache.1 {
        let nfb = match NulFreeBytes::new(saved_cwd.as_bytes()) {
            Ok(b) => b,
            Err(_) => {
                write_tool_error(writer, shell_name, "saved cwd contains NUL byte");
                return false;
            }
        };
        if let Err(e) = st.session.world.chdir(&nfb) {
            write_tool_error(
                writer,
                shell_name,
                &format!("cannot restore cwd '{saved_cwd}': {}", e.reason()),
            );
            return false;
        }
        st.cwd_cache.0 = st.session.world.cwd_epoch();
        st.cwd_cache.1.clone_from(saved_cwd);
    }
    st.session.state = saved_state.clone();
    writer.clear();
    writer.raw("{\"ok\":true,\"shell\":");
    writer.write_str(shell_name);
    writer.raw(",\"name\":");
    writer.write_str(name);
    writer.raw(",\"cwd\":");
    writer.write_str(saved_cwd);
    writer.raw("}");
    true
}

fn handle_state(st: &mut WorkerState<'_>, include_env: bool, writer: &mut JsonWriter) {
    let cwd = resolve_cwd(&st.session.world, Some(&mut st.cwd_cache));
    let exit_code = st.session.state.core.last_status.code();
    let env_map = snapshot_exported_env(&st.session);
    let funcs = sorted_function_names(&st.session);
    let aliases = sorted_alias_names(&st.session);
    writer.clear();
    writer.raw("{\"ok\":true,\"shell\":");
    writer.write_str(st.slot.as_str());
    writer.raw(",\"cwd\":");
    writer.write_str(&cwd);
    writer.raw(",\"exit_code\":");
    writer.write_i64(i64::from(exit_code));
    writer.raw(",\"exported_env_count\":");
    writer.write_u64(u64::try_from(env_map.len()).unwrap_or(u64::MAX));
    writer.raw(",\"functions\":");
    writer.write_str_array(&funcs);
    writer.raw(",\"aliases\":");
    writer.write_str_array(&aliases);
    writer.raw(",\"env\":");
    if include_env {
        writer.write_kv_map(&env_map);
    } else {
        writer.write_null();
    }
    writer.raw("}");
}

fn handle_snapshots(st: &WorkerState<'_>, writer: &mut JsonWriter) {
    writer.clear();
    writer.raw("{\"ok\":true,\"shell\":");
    writer.write_str(st.slot.as_str());
    writer.raw(",\"snapshots\":");
    let names: Vec<String> = st.snapshots.keys().cloned().collect();
    writer.write_str_array(&names);
    writer.raw("}");
}

fn handle_reset(st: &mut WorkerState<'_>, writer: &mut JsonWriter) -> bool {
    let shell_name = st.slot.as_str();
    let (mut session, cwd) = match build_slot_session(
        st.cfg,
        st.slot.dialect(),
        shell_name,
        st.env_pairs,
        Some(st.initial_cwd),
        Some(st.initial_cwd),
    ) {
        Ok(pair) => pair,
        Err(msg) => {
            write_tool_error(writer, shell_name, &msg);
            return false;
        }
    };
    for fd in [st.req_r, st.resp_w, st.cap_out, st.cap_err, st.devnull] {
        session.state.core.private_fds.reserve_target(fd);
    }
    let _ = session
        .world
        .set_signal_disposition(SIG_USR2, SigDisp::Catch);
    st.cwd_cache = (session.world.cwd_epoch(), cwd);
    st.session = session;
    st.snapshots.clear();
    writer.clear();
    writer.raw("{\"ok\":true,\"shell\":");
    writer.write_str(shell_name);
    writer.raw(",\"cwd\":");
    writer.write_str(st.initial_cwd);
    writer.raw("}");
    true
}
