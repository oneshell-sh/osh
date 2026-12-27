//! Request parsing, tool dispatch, non-blocking stdin draining, and timers for `Reactor`.

use std::time::Instant;

use osh_core::{Pgid, Signal};
use osh_sys::{FdIo, KillTarget, SignalOps};

use super::reactor::{
    PROGRESS_INTERVAL, PendingReq, READ_CHUNK, Reactor, ReqKind, ResetAllBarrier,
    write_jsonrpc_error, write_progress,
};
use super::request::{
    IdValue, JobAction, OwnedId, ProgressToken, ValidatedToolCall, parse_mcp_request,
    validate_tool_call,
};
use super::schema;
use super::wire::{OwnedExecArgs, WorkerReq};
use crate::agent_exec::runtime::{ShellSlot, write_tool_error};
use crate::agent_inspect::inspect_source;

const SIG_KILL: Signal = match Signal::from_name(b"KILL") {
    Some(s) => s,
    None => Signal(9),
};

impl<'a> Reactor<'a> {
    fn handle_tool_call(
        &mut self,
        id: OwnedId,
        call: ValidatedToolCall<'_>,
        progress_token: Option<ProgressToken>,
    ) {
        match call {
            ValidatedToolCall::Inspect { command, shell } => {
                let target = shell.unwrap_or(self.default_slot);
                let report = inspect_source(
                    command.as_bytes(),
                    target.dialect(),
                    target.as_str(),
                    &self.cfg.policy,
                );
                let allowed = report.ok && report.policy.allowed;
                self.payload_buf.clear();
                self.payload_buf.raw("{\"ok\":");
                self.payload_buf.write_bool(report.ok);
                self.payload_buf.raw(",");
                report.write_fields(&mut self.payload_buf);
                self.payload_buf.raw("}");
                let bytes = self.payload_buf.as_bytes().to_vec();
                self.emit_tool_result(&id, &bytes, !allowed);
            }
            ValidatedToolCall::Exec {
                command,
                shell,
                stdin,
                max_output,
                timeout_ms,
                truncate,
                cwd,
                env,
                background,
            } => {
                let target = shell.unwrap_or(self.default_slot);
                let owned_args = OwnedExecArgs {
                    command: command.to_owned(),
                    stdin: stdin.map(ToOwned::to_owned),
                    max_output,
                    timeout_ms,
                    truncate: truncate.map(ToOwned::to_owned),
                    cwd: cwd.map(ToOwned::to_owned),
                    env: env.map(|e| {
                        e.iter()
                            .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
                            .collect()
                    }),
                };
                if background {
                    let job_dir = match self.jobs.ensure_job_dir() {
                        Ok(d) => d.to_string_lossy().into_owned(),
                        Err(msg) => {
                            write_tool_error(&mut self.payload_buf, target.as_str(), &msg);
                            let bytes = self.payload_buf.as_bytes().to_vec();
                            self.emit_tool_result(&id, &bytes, true);
                            return;
                        }
                    };
                    let job_id = self.jobs.alloc_job_id();
                    self.enqueue(
                        target,
                        PendingReq {
                            id,
                            kind: ReqKind::BgSpawn { job_id },
                            req: WorkerReq::SpawnBg {
                                job_id,
                                job_dir,
                                args: owned_args,
                            },
                            progress_token,
                            command_for_job: Some(command.to_owned()),
                        },
                    );
                } else {
                    self.enqueue(
                        target,
                        PendingReq {
                            id,
                            kind: ReqKind::Normal,
                            req: WorkerReq::Exec(owned_args),
                            progress_token,
                            command_for_job: None,
                        },
                    );
                }
            }
            ValidatedToolCall::Snapshot { name, shell } => {
                let target = shell.unwrap_or(self.default_slot);
                self.enqueue(
                    target,
                    PendingReq {
                        id,
                        kind: ReqKind::Normal,
                        req: WorkerReq::Snapshot {
                            name: name.to_owned(),
                        },
                        progress_token,
                        command_for_job: None,
                    },
                );
            }
            ValidatedToolCall::Restore { name, shell } => {
                let target = shell.unwrap_or(self.default_slot);
                self.enqueue(
                    target,
                    PendingReq {
                        id,
                        kind: ReqKind::Normal,
                        req: WorkerReq::Restore {
                            name: name.to_owned(),
                        },
                        progress_token,
                        command_for_job: None,
                    },
                );
            }
            ValidatedToolCall::State { include_env, shell } => {
                let target = shell.unwrap_or(self.default_slot);
                self.enqueue(
                    target,
                    PendingReq {
                        id,
                        kind: ReqKind::Normal,
                        req: WorkerReq::State { include_env },
                        progress_token,
                        command_for_job: None,
                    },
                );
            }
            ValidatedToolCall::Snapshots { shell } => {
                let target = shell.unwrap_or(self.default_slot);
                let idx = target.index();
                if self.slots[idx].worker.is_none() && self.slots[idx].queue.is_empty() {
                    self.payload_buf.clear();
                    self.payload_buf.raw("{\"ok\":true,\"shell\":");
                    self.payload_buf.write_str(target.as_str());
                    self.payload_buf.raw(",\"snapshots\":[]}");
                    let bytes = self.payload_buf.as_bytes().to_vec();
                    self.emit_tool_result(&id, &bytes, false);
                } else {
                    self.enqueue(
                        target,
                        PendingReq {
                            id,
                            kind: ReqKind::Normal,
                            req: WorkerReq::Snapshots,
                            progress_token,
                            command_for_job: None,
                        },
                    );
                }
            }
            ValidatedToolCall::Reset { shell } => match shell {
                Some(target) => {
                    let idx = target.index();
                    if self.slots[idx].worker.is_none() && self.slots[idx].queue.is_empty() {
                        self.payload_buf.clear();
                        self.payload_buf.raw("{\"ok\":true,\"shell\":");
                        self.payload_buf.write_str(target.as_str());
                        self.payload_buf.raw(",\"cwd\":");
                        self.payload_buf.write_str(&self.initial_cwd);
                        self.payload_buf.raw("}");
                        let bytes = self.payload_buf.as_bytes().to_vec();
                        self.emit_tool_result(&id, &bytes, false);
                    } else {
                        self.enqueue(
                            target,
                            PendingReq {
                                id,
                                kind: ReqKind::Normal,
                                req: WorkerReq::Reset,
                                progress_token,
                                command_for_job: None,
                            },
                        );
                    }
                }
                None => {
                    let any_busy = self
                        .slots
                        .iter()
                        .any(|s| s.in_flight.is_some() || !s.queue.is_empty());
                    if !any_busy {
                        for slot in ShellSlot::ALL {
                            self.close_and_reap_worker(slot, true);
                        }
                        self.payload_buf.clear();
                        self.payload_buf.raw("{\"ok\":true,\"shell\":");
                        self.payload_buf.write_str(self.default_slot.as_str());
                        self.payload_buf.raw(",\"cwd\":");
                        self.payload_buf.write_str(&self.initial_cwd);
                        self.payload_buf.raw("}");
                        let bytes = self.payload_buf.as_bytes().to_vec();
                        self.emit_tool_result(&id, &bytes, false);
                    } else {
                        let live: Vec<ShellSlot> = ShellSlot::ALL
                            .into_iter()
                            .filter(|s| {
                                let st = &self.slots[s.index()];
                                st.worker.is_some() || !st.queue.is_empty()
                            })
                            .collect();
                        if live.is_empty() {
                            self.payload_buf.clear();
                            self.payload_buf.raw("{\"ok\":true,\"shell\":");
                            self.payload_buf.write_str(self.default_slot.as_str());
                            self.payload_buf.raw(",\"cwd\":");
                            self.payload_buf.write_str(&self.initial_cwd);
                            self.payload_buf.raw("}");
                            let bytes = self.payload_buf.as_bytes().to_vec();
                            self.emit_tool_result(&id, &bytes, false);
                        } else {
                            self.reset_barrier = Some(ResetAllBarrier {
                                id,
                                remaining: live.len(),
                                failed: None,
                            });
                            for slot in live {
                                self.enqueue(
                                    slot,
                                    PendingReq {
                                        id: OwnedId::Null,
                                        kind: ReqKind::ResetAllBarrier,
                                        req: WorkerReq::Reset,
                                        progress_token: None,
                                        command_for_job: None,
                                    },
                                );
                                if self.is_worker_child {
                                    return;
                                }
                            }
                        }
                    }
                }
            },
            ValidatedToolCall::Job {
                action,
                job_id,
                stdout_offset,
                stderr_offset,
                max_bytes,
                wait_ms,
            } => match action {
                JobAction::List => {
                    self.jobs.list_json(&mut self.payload_buf);
                    let bytes = self.payload_buf.as_bytes().to_vec();
                    self.emit_tool_result(&id, &bytes, false);
                }
                JobAction::Status => {
                    if let Some(is_err) = self.jobs.status_or_wait(
                        &id,
                        job_id.unwrap_or(0),
                        wait_ms,
                        &mut self.payload_buf,
                    ) {
                        let bytes = self.payload_buf.as_bytes().to_vec();
                        self.emit_tool_result(&id, &bytes, is_err);
                    }
                }
                JobAction::Output => {
                    if let Some(is_err) = self.jobs.output_or_wait(
                        &id,
                        super::jobs::OutputQuery {
                            job_id: job_id.unwrap_or(0),
                            stdout_offset,
                            stderr_offset,
                            max_bytes,
                            wait_ms,
                        },
                        &mut self.payload_buf,
                    ) {
                        let bytes = self.payload_buf.as_bytes().to_vec();
                        self.emit_tool_result(&id, &bytes, is_err);
                    }
                }
                JobAction::Kill => {
                    let is_err = self.jobs.kill_json(
                        &mut self.world,
                        job_id.unwrap_or(0),
                        &mut self.payload_buf,
                    );
                    let bytes = self.payload_buf.as_bytes().to_vec();
                    self.emit_tool_result(&id, &bytes, is_err);
                }
            },
        }
    }

    fn handle_line(&mut self, raw_line: &[u8]) {
        let mut line = raw_line;
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        let trimmed = match std::str::from_utf8(line) {
            Ok(s) => s.trim(),
            Err(_) => {
                write_jsonrpc_error(
                    &mut self.out_buf,
                    &IdValue::Null,
                    -32700,
                    "Parse error: invalid UTF-8",
                );
                let _ = self.flush_out_buf();
                return;
            }
        };
        if trimmed.is_empty() {
            return;
        }
        let req = match parse_mcp_request(trimmed) {
            Ok(None) => {
                write_jsonrpc_error(
                    &mut self.out_buf,
                    &IdValue::Null,
                    -32600,
                    "Invalid Request: expected JSON object",
                );
                let _ = self.flush_out_buf();
                return;
            }
            Ok(Some(r)) => r,
            Err(err) => {
                write_jsonrpc_error(
                    &mut self.out_buf,
                    &IdValue::Null,
                    -32700,
                    &format!("Parse error: {err}"),
                );
                let _ = self.flush_out_buf();
                return;
            }
        };

        if req.jsonrpc_invalid {
            let id = if req.has_id { &req.id } else { &IdValue::Null };
            write_jsonrpc_error(
                &mut self.out_buf,
                id,
                -32600,
                "Invalid Request: jsonrpc must be '2.0'",
            );
            let _ = self.flush_out_buf();
            return;
        }

        let Some(method) = req.method.as_deref().filter(|m| !m.is_empty()) else {
            let id = if req.has_id { &req.id } else { &IdValue::Null };
            write_jsonrpc_error(
                &mut self.out_buf,
                id,
                -32600,
                "Invalid Request: missing string method",
            );
            let _ = self.flush_out_buf();
            return;
        };

        if req.params_present_non_null && !req.params_is_object {
            if req.has_id {
                write_jsonrpc_error(
                    &mut self.out_buf,
                    &req.id,
                    -32602,
                    "Invalid params: params must be an object",
                );
                let _ = self.flush_out_buf();
            }
            return;
        }

        if !req.has_id {
            if method == "notifications/cancelled"
                && let Some(target_id) = req.cancel_request_id.as_ref()
            {
                self.handle_cancel(target_id);
            }
            return;
        }

        match method {
            "initialize" => {
                if req.protocol_version_invalid {
                    write_jsonrpc_error(
                        &mut self.out_buf,
                        &req.id,
                        -32602,
                        "Invalid params: protocolVersion must be a string",
                    );
                    let _ = self.flush_out_buf();
                    return;
                }
                let negotiated = match req.protocol_version.as_deref() {
                    Some(ver) if schema::PROTOCOL_VERSIONS.contains(&ver) => ver,
                    _ => schema::DEFAULT_PROTOCOL_VERSION,
                };
                self.out_buf.clear();
                self.out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
                req.id.write_to(&mut self.out_buf);
                self.out_buf.raw(",\"result\":{\"protocolVersion\":");
                self.out_buf.write_str(negotiated);
                self.out_buf.raw(
                    ",\"capabilities\":{\"tools\":{\"listChanged\":false}},\"serverInfo\":{\"name\":",
                );
                self.out_buf.write_str(schema::SERVER_NAME);
                self.out_buf.raw(",\"version\":");
                self.out_buf.write_str(env!("CARGO_PKG_VERSION"));
                self.out_buf.raw("},\"instructions\":");
                self.out_buf.write_str(schema::SERVER_INSTRUCTIONS);
                self.out_buf.raw("}}");
                let _ = self.flush_out_buf();
            }
            "ping" => {
                self.out_buf.clear();
                self.out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
                req.id.write_to(&mut self.out_buf);
                self.out_buf.raw(",\"result\":{}}");
                let _ = self.flush_out_buf();
            }
            "tools/list" => {
                self.out_buf.clear();
                self.out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
                req.id.write_to(&mut self.out_buf);
                self.out_buf.raw(",\"result\":");
                self.out_buf.raw(schema::TOOLS_LIST_RESULT_JSON);
                self.out_buf.raw("}");
                let _ = self.flush_out_buf();
            }
            "tools/call" => {
                let call = match validate_tool_call(&req) {
                    Ok(c) => c,
                    Err(msg) => {
                        write_jsonrpc_error(
                            &mut self.out_buf,
                            &req.id,
                            -32602,
                            &format!("Invalid params: {msg}"),
                        );
                        let _ = self.flush_out_buf();
                        return;
                    }
                };
                let id = req.id.to_owned_id();
                let tok = req.progress_token.clone();
                self.handle_tool_call(id, call, tok);
            }
            other => {
                write_jsonrpc_error(
                    &mut self.out_buf,
                    &req.id,
                    -32601,
                    &format!("Method not found: {other}"),
                );
                let _ = self.flush_out_buf();
            }
        }
    }

    pub(super) fn drain_proto_in(&mut self) {
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            match self.world.read_fd(self.fds.proto_in, &mut chunk) {
                Ok(0) => {
                    self.eof_seen = true;
                    break;
                }
                Ok(n) => self.in_buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.is_interrupted() => continue,
                Err(e) if e.is_would_block() => break,
                Err(_) => {
                    self.eof_seen = true;
                    break;
                }
            }
        }
        while let Some(nl) = crate::agent_json::find_byte_swar(&self.in_buf, b'\n') {
            let line = self.in_buf[..nl].to_vec();
            self.in_buf.drain(..=nl);
            self.handle_line(&line);
            if self.is_worker_child {
                return;
            }
        }
        if self.eof_seen && !self.in_buf.is_empty() {
            let tail = std::mem::take(&mut self.in_buf);
            self.handle_line(&tail);
        }
    }

    pub(super) fn tick_timers(&mut self, now: Instant) {
        let mut progress_msgs = Vec::new();
        let mut kill_pids = Vec::new();
        for slot in ShellSlot::ALL {
            let idx = slot.index();
            if let Some(inf) = self.slots[idx].in_flight.as_mut() {
                if let Some(next_p) = inf.next_progress
                    && !inf.cancel_sent
                    && now >= next_p
                {
                    if let Some(tok) = inf.progress_token.clone() {
                        let ms =
                            u64::try_from(inf.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        progress_msgs.push((tok, ms, slot.as_str()));
                    }
                    inf.next_progress = Some(now + PROGRESS_INTERVAL);
                }
                if let Some(kd) = inf.kill_deadline
                    && now >= kd
                {
                    inf.kill_deadline = None;
                    if let Some(w) = self.slots[idx].worker.as_ref() {
                        kill_pids.push(w.pid);
                    }
                }
            }
        }
        for (tok, ms, shell) in progress_msgs {
            write_progress(&mut self.out_buf, &tok, ms, shell);
            let _ = self.flush_out_buf();
        }
        for pid in kill_pids {
            let _ = self
                .world
                .send_signal(KillTarget::Pgid(Pgid(pid.0)), SIG_KILL);
            let _ = self.world.send_signal(KillTarget::Pid(pid), SIG_KILL);
        }
        for (id, payload, is_err) in self.jobs.tick_waiters(now) {
            self.emit_tool_result(&id, &payload, is_err);
        }
    }
}
