//! Non-blocking `poll` control-plane reactor for `osh mcp`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use osh_core::{Fd, NulFreeBytes, Pgid, Signal, SmallBytes};
use osh_sys::{
    FdIo, FsOps, KillTarget, ProcessOps, SignalOps, TtyOps, UnixWorld, WaitOpts, WaitStatus,
};

use super::jobs::JobManager;
use super::request::{IdValue, OwnedId, ProgressToken};
use super::wire::{RESP_BG_SPAWNED, RESP_CANCELLED, RESP_RESULT, WorkerReq, encode_req};
use super::worker::{SlotWorker, SpawnOutcome, spawn_slot_worker};
use crate::agent_exec::runtime::{
    SLOT_COUNT, ShellSlot, WRITER_INIT_CAP, WRITER_MAX_CAP, startup_err, write_tool_error,
};
use crate::agent_exec::{
    AgentSessionConfig, SIG_USR2, capture_initial_env, current_cwd, dup_saved_fd, write_all_raw,
};
use crate::agent_json::JsonWriter;

const SIG_KILL: Signal = match Signal::from_name(b"KILL") {
    Some(s) => s,
    None => Signal(9),
};
const SIG_TERM: Signal = match Signal::from_name(b"TERM") {
    Some(s) => s,
    None => Signal(15),
};

pub(super) const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const CANCEL_KILL_GRACE: Duration = Duration::from_millis(500);
const WORKER_EOF_GRACE: Duration = Duration::from_millis(500);
pub(super) const READ_CHUNK: usize = 32 * 1024;

pub(super) struct ProtoFds {
    pub(super) proto_in: Fd,
    pub(super) proto_out: Fd,
    pub(super) proto_err: Fd,
}

impl ProtoFds {
    fn open(world: &mut UnixWorld) -> Result<Self, String> {
        let proto_in = dup_saved_fd(world, Fd::STDIN)?;
        let proto_out = dup_saved_fd(world, Fd::STDOUT).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
        })?;
        let proto_err = dup_saved_fd(world, Fd::STDERR).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
        })?;
        world
            .set_nonblock(proto_in, true)
            .map_err(|e| format!("failed to set proto_in nonblock: {}", e.reason()))?;
        Ok(Self {
            proto_in,
            proto_out,
            proto_err,
        })
    }

    fn as_slice(&self) -> [Fd; 3] {
        [self.proto_in, self.proto_out, self.proto_err]
    }

    pub(super) fn close(self, world: &mut UnixWorld) {
        let _ = world.close_fd(self.proto_in);
        let _ = world.close_fd(self.proto_out);
        let _ = world.close_fd(self.proto_err);
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum ReqKind {
    Normal,
    BgSpawn { job_id: u64 },
    ResetAllBarrier,
    SyncFence,
}

pub(super) struct PendingReq {
    pub(super) id: OwnedId,
    pub(super) kind: ReqKind,
    pub(super) req: WorkerReq,
    pub(super) progress_token: Option<ProgressToken>,
    pub(super) command_for_job: Option<String>,
}

pub(super) struct InFlightReq {
    pub(super) id: OwnedId,
    pub(super) kind: ReqKind,
    pub(super) progress_token: Option<ProgressToken>,
    pub(super) started: Instant,
    pub(super) next_progress: Option<Instant>,
    pub(super) cancel_sent: bool,
    pub(super) kill_deadline: Option<Instant>,
    pub(super) command_for_job: Option<String>,
}

#[derive(Default)]
pub(super) struct SlotState {
    pub(super) worker: Option<SlotWorker>,
    pub(super) in_flight: Option<InFlightReq>,
    pub(super) queue: VecDeque<PendingReq>,
}

pub(super) struct ResetAllBarrier {
    pub(super) id: OwnedId,
    pub(super) remaining: usize,
    pub(super) failed: Option<(ShellSlot, String)>,
}

pub(super) struct Reactor<'a> {
    pub(super) cfg: &'a AgentSessionConfig,
    pub(super) env_pairs: Vec<(SmallBytes, SmallBytes)>,
    pub(super) initial_cwd: String,
    pub(super) default_slot: ShellSlot,
    pub(super) fds: ProtoFds,
    pub(super) world: UnixWorld,
    pub(super) slots: [SlotState; SLOT_COUNT],
    pub(super) jobs: JobManager,
    pub(super) reset_barrier: Option<ResetAllBarrier>,
    pub(super) eof_seen: bool,
    pub(super) write_failed: bool,
    pub(super) is_worker_child: bool,
    pub(super) child_exit_code: i32,
    pub(super) in_buf: Vec<u8>,
    pub(super) payload_buf: JsonWriter,
    pub(super) out_buf: JsonWriter,
}

pub(super) fn write_jsonrpc_error(
    out: &mut JsonWriter,
    id: &IdValue<'_>,
    code: i64,
    message: &str,
) {
    out.clear();
    out.raw("{\"jsonrpc\":\"2.0\",\"id\":");
    id.write_to(out);
    out.raw(",\"error\":{\"code\":");
    out.write_i64(code);
    out.raw(",\"message\":");
    out.write_str(message);
    out.raw("}}");
}

pub(super) fn wrap_tool_result(out: &mut JsonWriter, id: &OwnedId, payload: &[u8], is_error: bool) {
    out.clear();
    out.raw("{\"jsonrpc\":\"2.0\",\"id\":");
    id.write_to(out);
    out.raw(",\"result\":{\"content\":[{\"type\":\"text\",\"text\":");
    out.write_utf8_bytes_str(payload);
    out.raw("}],\"structuredContent\":");
    out.raw_bytes(payload);
    out.raw(",\"isError\":");
    out.write_bool(is_error);
    out.raw("}}");
}

pub(super) fn write_progress(
    out: &mut JsonWriter,
    tok: &ProgressToken,
    elapsed_ms: u64,
    shell: &str,
) {
    out.clear();
    out.raw(
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":",
    );
    tok.write_to(out);
    out.raw(",\"progress\":");
    out.write_u64(elapsed_ms);
    out.raw(",\"message\":");
    out.write_str(&format!("running ({shell})"));
    out.raw("}}");
}

impl<'a> Reactor<'a> {
    fn open(cfg: &'a AgentSessionConfig) -> Result<Self, i32> {
        let default_slot = ShellSlot::parse(&cfg.shell).map_err(|m| startup_err(&m))?;
        let env_pairs = capture_initial_env(cfg);
        let mut world = UnixWorld::new();
        if let Some(dir) = cfg.cwd.as_deref() {
            let nfb = NulFreeBytes::new(dir.as_bytes())
                .map_err(|_| startup_err("cwd contains NUL byte"))?;
            world
                .chdir(&nfb)
                .map_err(|e| startup_err(&format!("cannot enter cwd '{dir}': {}", e.reason())))?;
        }
        let initial_cwd = current_cwd(&world);
        let fds = ProtoFds::open(&mut world).map_err(|m| startup_err(&m))?;
        Ok(Self {
            cfg,
            env_pairs,
            initial_cwd,
            default_slot,
            fds,
            world,
            slots: std::array::from_fn(|_| SlotState::default()),
            jobs: JobManager::new(),
            reset_barrier: None,
            eof_seen: false,
            write_failed: false,
            is_worker_child: false,
            child_exit_code: 0,
            in_buf: Vec::with_capacity(READ_CHUNK),
            payload_buf: JsonWriter::with_capacity(WRITER_INIT_CAP),
            out_buf: JsonWriter::with_capacity(WRITER_INIT_CAP),
        })
    }

    pub(super) fn flush_out_buf(&mut self) -> bool {
        if self.write_failed {
            return false;
        }
        self.out_buf.push_newline();
        let ok =
            write_all_raw(&mut self.world, self.fds.proto_out, self.out_buf.as_bytes()).is_ok();
        if self.out_buf.out.capacity() > WRITER_MAX_CAP {
            self.out_buf.out = Vec::with_capacity(WRITER_INIT_CAP);
        } else {
            self.out_buf.clear();
        }
        if !ok {
            self.write_failed = true;
        }
        ok
    }

    pub(super) fn emit_tool_result(&mut self, id: &OwnedId, payload: &[u8], is_error: bool) {
        wrap_tool_result(&mut self.out_buf, id, payload, is_error);
        let _ = self.flush_out_buf();
    }

    fn has_pending_work(&self) -> bool {
        self.reset_barrier.is_some()
            || self.jobs.has_waiters()
            || self
                .slots
                .iter()
                .any(|s| s.in_flight.is_some() || !s.queue.is_empty())
    }

    fn next_poll_timeout_ms(&self, now: Instant) -> i32 {
        let mut best: Option<Duration> = None;
        let mut consider = |d: Duration| {
            best = Some(match best {
                Some(cur) => cur.min(d),
                None => d,
            });
        };
        for slot in &self.slots {
            if let Some(inf) = slot.in_flight.as_ref() {
                if let Some(next_p) = inf.next_progress
                    && !inf.cancel_sent
                {
                    consider(next_p.saturating_duration_since(now));
                }
                if let Some(kd) = inf.kill_deadline {
                    consider(kd.saturating_duration_since(now));
                }
            }
        }
        if let Some(jm) = self.jobs.next_timeout_ms(now) {
            consider(Duration::from_millis(u64::try_from(jm.max(0)).unwrap_or(0)));
        }
        match best {
            Some(d) => i32::try_from(d.as_millis()).unwrap_or(i32::MAX),
            None => -1,
        }
    }

    fn other_fds_to_close(&self, skip_idx: usize) -> Vec<Fd> {
        let mut list = Vec::with_capacity(3 + SLOT_COUNT * 2);
        list.extend_from_slice(&self.fds.as_slice());
        for (i, s) in self.slots.iter().enumerate() {
            if i != skip_idx
                && let Some(ref w) = s.worker
            {
                list.extend_from_slice(&w.fds());
            }
        }
        list
    }

    pub(super) fn close_and_reap_worker(&mut self, slot: ShellSlot, graceful: bool) {
        let Some(w) = self.slots[slot.index()].worker.take() else {
            return;
        };
        let _ = self.world.close_fd(w.req_w);
        let _ = self.world.close_fd(w.resp_r);
        let nohang = WaitOpts {
            nohang: true,
            untraced: false,
        };
        let blocking = WaitOpts {
            nohang: false,
            untraced: false,
        };
        if graceful {
            let deadline = Instant::now() + WORKER_EOF_GRACE;
            let mut sleep_ms = 1u64;
            loop {
                match self.world.wait_pid(w.pid, nohang) {
                    Ok(WaitStatus::Running) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(sleep_ms));
                        sleep_ms = (sleep_ms * 2).min(5);
                    }
                    Err(e) if e.is_interrupted() => continue,
                    _ => return,
                }
            }
        }
        let _ = self
            .world
            .send_signal(KillTarget::Pgid(Pgid(w.pid.0)), SIG_TERM);
        let _ = self
            .world
            .send_signal(KillTarget::Pgid(Pgid(w.pid.0)), SIG_KILL);
        let _ = self.world.send_signal(KillTarget::Pid(w.pid), SIG_KILL);
        let _ = self.world.wait_pid(w.pid, blocking);
    }

    fn dispatch_slot(&mut self, slot: ShellSlot) {
        let idx = slot.index();
        if self.slots[idx].in_flight.is_some() {
            return;
        }
        let Some(pending) = self.slots[idx].queue.pop_front() else {
            return;
        };

        if self.slots[idx].worker.is_none() {
            let close_fds = self.other_fds_to_close(idx);
            match spawn_slot_worker(
                &mut self.world,
                slot,
                self.cfg,
                &self.env_pairs,
                &self.initial_cwd,
                &close_fds,
            ) {
                Ok(SpawnOutcome::Parent(worker)) => self.slots[idx].worker = Some(worker),
                Ok(SpawnOutcome::ChildExited(code)) => {
                    self.is_worker_child = true;
                    self.child_exit_code = code;
                    return;
                }
                Err(msg) => {
                    if pending.kind == ReqKind::SyncFence {
                        return;
                    }
                    if pending.kind == ReqKind::ResetAllBarrier {
                        self.finish_reset_barrier_one(slot, Some(msg));
                        return;
                    }
                    write_tool_error(&mut self.payload_buf, slot.as_str(), &msg);
                    let bytes = self.payload_buf.as_bytes().to_vec();
                    self.emit_tool_result(&pending.id, &bytes, true);
                    self.dispatch_slot(slot);
                    return;
                }
            }
        }

        let frame = encode_req(&pending.req);
        let req_w = match self.slots[idx].worker.as_ref() {
            Some(w) => w.req_w,
            None => return,
        };
        if write_all_raw(&mut self.world, req_w, &frame).is_err() {
            self.close_and_reap_worker(slot, false);
            if pending.kind == ReqKind::ResetAllBarrier {
                self.finish_reset_barrier_one(
                    slot,
                    Some("shell worker terminated unexpectedly".to_owned()),
                );
            } else if pending.kind != ReqKind::SyncFence {
                write_tool_error(
                    &mut self.payload_buf,
                    slot.as_str(),
                    "shell worker terminated unexpectedly",
                );
                let bytes = self.payload_buf.as_bytes().to_vec();
                self.emit_tool_result(&pending.id, &bytes, true);
            }
            self.dispatch_slot(slot);
            return;
        }

        let now = Instant::now();
        let next_progress = pending
            .progress_token
            .as_ref()
            .map(|_| now + PROGRESS_INTERVAL);
        self.slots[idx].in_flight = Some(InFlightReq {
            id: pending.id,
            kind: pending.kind,
            progress_token: pending.progress_token,
            started: now,
            next_progress,
            cancel_sent: false,
            kill_deadline: None,
            command_for_job: pending.command_for_job,
        });
    }

    pub(super) fn enqueue(&mut self, slot: ShellSlot, pending: PendingReq) {
        self.slots[slot.index()].queue.push_back(pending);
        self.dispatch_slot(slot);
    }

    fn enqueue_fence_front(&mut self, slot: ShellSlot) {
        if self.slots[slot.index()].worker.is_none() {
            return;
        }
        self.slots[slot.index()].queue.push_front(PendingReq {
            id: OwnedId::Null,
            kind: ReqKind::SyncFence,
            req: WorkerReq::DrainCancel,
            progress_token: None,
            command_for_job: None,
        });
    }

    fn finish_reset_barrier_one(&mut self, slot: ShellSlot, err: Option<String>) {
        let Some(mut barrier) = self.reset_barrier.take() else {
            return;
        };
        if let Some(msg) = err
            && barrier.failed.is_none()
        {
            barrier.failed = Some((slot, msg));
        }
        barrier.remaining = barrier.remaining.saturating_sub(1);
        if barrier.remaining > 0 {
            self.reset_barrier = Some(barrier);
            return;
        }
        match barrier.failed {
            Some((fail_slot, msg)) => {
                write_tool_error(&mut self.payload_buf, fail_slot.as_str(), &msg);
                let bytes = self.payload_buf.as_bytes().to_vec();
                self.emit_tool_result(&barrier.id, &bytes, true);
            }
            None => {
                self.payload_buf.clear();
                self.payload_buf.raw("{\"ok\":true,\"shell\":");
                self.payload_buf.write_str(self.default_slot.as_str());
                self.payload_buf.raw(",\"cwd\":");
                self.payload_buf.write_str(&self.initial_cwd);
                self.payload_buf.raw("}");
                let bytes = self.payload_buf.as_bytes().to_vec();
                self.emit_tool_result(&barrier.id, &bytes, false);
            }
        }
    }

    pub(super) fn handle_cancel(&mut self, target: &OwnedId) {
        if self.jobs.cancel_waiter(target) {
            return;
        }
        for slot in ShellSlot::ALL {
            let idx = slot.index();
            let before = self.slots[idx].queue.len();
            self.slots[idx]
                .queue
                .retain(|p| p.kind == ReqKind::SyncFence || &p.id != target);
            if self.slots[idx].queue.len() != before {
                return;
            }
            let should_signal = self.slots[idx].in_flight.as_ref().is_some_and(|inf| {
                inf.kind != ReqKind::SyncFence && &inf.id == target && !inf.cancel_sent
            });
            if should_signal {
                if let Some(inf) = self.slots[idx].in_flight.as_mut() {
                    inf.cancel_sent = true;
                    inf.next_progress = None;
                    inf.kill_deadline = Some(Instant::now() + CANCEL_KILL_GRACE);
                }
                if let Some(w) = self.slots[idx].worker.as_ref() {
                    let _ = self.world.send_signal(KillTarget::Pid(w.pid), SIG_USR2);
                }
                return;
            }
        }
    }

    fn handle_worker_resp(&mut self, slot: ShellSlot) {
        let idx = slot.index();
        let read_err = {
            let Some(w) = self.slots[idx].worker.as_mut() else {
                return;
            };
            w.resp_reader.poll_read(&mut self.world, w.resp_r).is_err()
        };

        while let Some(w) = self.slots[idx].worker.as_mut() {
            let popped = w.resp_reader.try_pop();
            match popped {
                Ok(Some(resp)) => {
                    let Some(inf) = self.slots[idx].in_flight.take() else {
                        continue;
                    };
                    if inf.kind == ReqKind::SyncFence {
                        continue;
                    }
                    if inf.kind == ReqKind::ResetAllBarrier {
                        let err = if resp.is_error {
                            Some("reset failed".to_owned())
                        } else {
                            None
                        };
                        self.finish_reset_barrier_one(slot, err);
                        continue;
                    }
                    if resp.kind == RESP_CANCELLED {
                        continue;
                    }
                    if inf.cancel_sent {
                        self.enqueue_fence_front(slot);
                        continue;
                    }
                    if let Some(tok) = inf.progress_token.as_ref() {
                        let ms =
                            u64::try_from(inf.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        write_progress(&mut self.out_buf, tok, ms, slot.as_str());
                        let _ = self.flush_out_buf();
                    }
                    match (resp.kind, inf.kind) {
                        (RESP_BG_SPAWNED, ReqKind::BgSpawn { job_id })
                            if resp.payload.len() == 4 =>
                        {
                            let pid = i32::from_le_bytes([
                                resp.payload[0],
                                resp.payload[1],
                                resp.payload[2],
                                resp.payload[3],
                            ]);
                            let cmd = inf.command_for_job.unwrap_or_default();
                            self.jobs.register(job_id, slot, cmd, pid);
                            self.payload_buf.clear();
                            self.payload_buf.raw("{\"ok\":true,\"job_id\":");
                            self.payload_buf.write_u64(job_id);
                            self.payload_buf.raw(",\"shell\":");
                            self.payload_buf.write_str(slot.as_str());
                            self.payload_buf.raw(",\"pid\":");
                            self.payload_buf.write_i64(i64::from(pid));
                            self.payload_buf.raw(",\"pgid\":");
                            self.payload_buf.write_i64(i64::from(pid));
                            self.payload_buf.raw(",\"status\":\"running\"}");
                            let bytes = self.payload_buf.as_bytes().to_vec();
                            self.emit_tool_result(&inf.id, &bytes, false);
                        }
                        (RESP_RESULT, _) => {
                            self.emit_tool_result(&inf.id, &resp.payload, resp.is_error);
                        }
                        _ => {
                            write_tool_error(
                                &mut self.payload_buf,
                                slot.as_str(),
                                "invalid worker response frame",
                            );
                            let bytes = self.payload_buf.as_bytes().to_vec();
                            self.emit_tool_result(&inf.id, &bytes, true);
                        }
                    }
                }
                Ok(None) => break,
                Err(()) => {
                    self.handle_worker_crash(slot);
                    return;
                }
            }
        }

        if read_err {
            self.handle_worker_crash(slot);
        } else {
            self.dispatch_slot(slot);
        }
    }

    fn handle_worker_crash(&mut self, slot: ShellSlot) {
        self.close_and_reap_worker(slot, false);
        if let Some(inf) = self.slots[slot.index()].in_flight.take() {
            if inf.kind == ReqKind::ResetAllBarrier {
                self.finish_reset_barrier_one(
                    slot,
                    Some("shell worker terminated unexpectedly".to_owned()),
                );
            } else if inf.kind != ReqKind::SyncFence && !inf.cancel_sent {
                write_tool_error(
                    &mut self.payload_buf,
                    slot.as_str(),
                    "shell worker terminated unexpectedly",
                );
                let bytes = self.payload_buf.as_bytes().to_vec();
                self.emit_tool_result(&inf.id, &bytes, true);
            }
        }
        self.dispatch_slot(slot);
    }
}

impl<'a> Reactor<'a> {
    fn run(mut self) -> i32 {
        while !self.is_worker_child
            && !self.write_failed
            && (!self.eof_seen || self.has_pending_work())
        {
            let now = Instant::now();
            let timeout_ms = self.next_poll_timeout_ms(now);
            let mut poll_fds = Vec::with_capacity(1 + SLOT_COUNT);
            if !self.eof_seen {
                poll_fds.push(self.fds.proto_in);
            }
            let mut slot_fd_map: Vec<(ShellSlot, Fd)> = Vec::with_capacity(SLOT_COUNT);
            for slot in ShellSlot::ALL {
                if let Some(w) = self.slots[slot.index()].worker.as_ref() {
                    poll_fds.push(w.resp_r);
                    slot_fd_map.push((slot, w.resp_r));
                }
            }

            let ready = match self.world.poll_readable(&poll_fds, timeout_ms) {
                Ok(r) => r,
                Err(e) if e.is_interrupted() => {
                    self.tick_timers(Instant::now());
                    continue;
                }
                Err(_) => break,
            };

            let proto_in_fd = self.fds.proto_in;
            if !self.eof_seen && ready.iter().any(|r| r.fd == proto_in_fd) {
                self.drain_proto_in();
                if self.is_worker_child {
                    return self.child_exit_code;
                }
            }
            for (slot, resp_fd) in slot_fd_map {
                if ready.iter().any(|r| r.fd == resp_fd) {
                    self.handle_worker_resp(slot);
                    if self.is_worker_child {
                        return self.child_exit_code;
                    }
                }
            }
            self.tick_timers(Instant::now());
        }

        if self.is_worker_child {
            return self.child_exit_code;
        }
        self.jobs.shutdown(&mut self.world);
        for slot in ShellSlot::ALL {
            self.close_and_reap_worker(slot, true);
        }
        self.fds.close(&mut self.world);
        0
    }
}

pub(super) fn run_mcp_reactor(cfg: &AgentSessionConfig) -> i32 {
    match Reactor::open(cfg) {
        Ok(r) => r.run(),
        Err(code) => code,
    }
}
