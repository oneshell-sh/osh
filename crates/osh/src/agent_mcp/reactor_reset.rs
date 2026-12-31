//! Reset-barrier queue and post-emit audit helpers for `Reactor`.

use super::audit::{AuditExecRecord, append_audit_exec};
use super::reactor::{
    BgResponseMode, EmitReport, PendingReq, Reactor, ReqKind, ResetAllBarrier, write_jsonrpc_error,
};
use super::request::{IdValue, OwnedId};
use super::schema;
use super::wire::WorkerReq;
use crate::agent_exec::runtime::{ShellSlot, write_tool_error};
use crate::agent_json::{JsonValue, parse_json};

impl<'a> Reactor<'a> {
    pub(super) fn alloc_reset_barrier(&mut self, id: OwnedId, live: Vec<ShellSlot>) {
        let barrier_id = self.next_barrier_id;
        self.next_barrier_id = self.next_barrier_id.wrapping_add(1);
        self.reset_barriers.push_back(ResetAllBarrier {
            barrier_id,
            id,
            remaining: live.len(),
            failed: None,
        });
        for slot in live {
            self.enqueue(
                slot,
                PendingReq {
                    id: OwnedId::Null,
                    kind: ReqKind::ResetAllBarrier { barrier_id },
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

    pub(super) fn finish_reset_barrier_one(
        &mut self,
        barrier_id: u64,
        slot: ShellSlot,
        err: Option<String>,
    ) {
        let Some(pos) = self
            .reset_barriers
            .iter()
            .position(|b| b.barrier_id == barrier_id)
        else {
            return;
        };
        let done = {
            let barrier = &mut self.reset_barriers[pos];
            if let Some(msg) = err
                && barrier.failed.is_none()
            {
                barrier.failed = Some((slot, msg));
            }
            barrier.remaining = barrier.remaining.saturating_sub(1);
            barrier.remaining == 0
        };
        if !done {
            return;
        }
        let Some(barrier) = self.reset_barriers.remove(pos) else {
            return;
        };
        match barrier.failed {
            Some((fail_slot, msg)) => {
                write_tool_error(&mut self.payload_buf, fail_slot.as_str(), &msg);
                let bytes = self.payload_buf.as_bytes().to_vec();
                let _ = self.emit_tool_result(&barrier.id, &bytes, true);
            }
            None => {
                self.payload_buf.clear();
                self.payload_buf.raw("{\"ok\":true,\"shell\":");
                self.payload_buf.write_str(self.default_slot.as_str());
                self.payload_buf.raw(",\"cwd\":");
                self.payload_buf.write_str(&self.initial_cwd);
                self.payload_buf.raw("}");
                let bytes = self.payload_buf.as_bytes().to_vec();
                let _ = self.emit_tool_result(&barrier.id, &bytes, false);
            }
        }
    }

    pub(super) fn emit_bg_spawned(
        &mut self,
        id: &OwnedId,
        slot: ShellSlot,
        job_id: u64,
        pid: i32,
        mode: BgResponseMode,
    ) -> usize {
        if mode == BgResponseMode::Task {
            self.out_buf.clear();
            self.out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
            id.write_to(&mut self.out_buf);
            self.out_buf
                .raw(",\"result\":{\"resultType\":\"task\",\"taskId\":\"job-");
            self.out_buf.write_u64(job_id);
            self.out_buf.raw("\",\"status\":\"working\"}}");
            let emitted = self.out_buf.as_bytes().len() + 1;
            let _ = self.flush_out_buf();
            return emitted;
        }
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
        self.emit_tool_result(id, &bytes, false).bytes
    }

    pub(super) fn handle_server_discover(&mut self, id: &IdValue<'_>) {
        self.out_buf.clear();
        self.out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
        id.write_to(&mut self.out_buf);
        self.out_buf.raw(",\"result\":{\"protocolVersion\":");
        self.out_buf.write_str(schema::MODERN_PROTOCOL_VERSION);
        self.out_buf
            .raw(",\"capabilities\":{\"tools\":{\"listChanged\":false},\"extensions\":{");
        self.out_buf.write_str(schema::TASKS_EXTENSION);
        self.out_buf.raw(":{}}},\"serverInfo\":{\"name\":");
        self.out_buf.write_str(schema::SERVER_NAME);
        self.out_buf.raw(",\"version\":");
        self.out_buf.write_str(env!("CARGO_PKG_VERSION"));
        self.out_buf.raw("},\"instructions\":");
        self.out_buf.write_str(schema::SERVER_INSTRUCTIONS);
        self.out_buf.raw("}}");
        let _ = self.flush_out_buf();
    }

    pub(super) fn handle_tasks_get(&mut self, id: &IdValue<'_>, task_id: Option<&str>) {
        let Some((tid, job_id)) = task_id.and_then(|t| parse_task_job_id(t).map(|j| (t, j))) else {
            write_jsonrpc_error(
                &mut self.out_buf,
                id,
                -32602,
                "Invalid params: unknown taskId",
            );
            let _ = self.flush_out_buf();
            return;
        };
        let Some(status) = self.jobs.task_status(job_id) else {
            write_jsonrpc_error(
                &mut self.out_buf,
                id,
                -32602,
                "Invalid params: unknown taskId",
            );
            let _ = self.flush_out_buf();
            return;
        };
        self.out_buf.clear();
        self.out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
        id.write_to(&mut self.out_buf);
        self.out_buf.raw(",\"result\":{\"taskId\":");
        self.out_buf.write_str(tid);
        self.out_buf.raw(",\"status\":");
        self.out_buf.write_str(status);
        self.out_buf.raw("}}");
        let _ = self.flush_out_buf();
    }

    pub(super) fn handle_tasks_cancel(&mut self, id: &IdValue<'_>, task_id: Option<&str>) {
        let Some((tid, job_id)) = task_id.and_then(|t| parse_task_job_id(t).map(|j| (t, j))) else {
            write_jsonrpc_error(
                &mut self.out_buf,
                id,
                -32602,
                "Invalid params: unknown taskId",
            );
            let _ = self.flush_out_buf();
            return;
        };
        let Some(status) = self.jobs.cancel_task(&mut self.world, job_id) else {
            write_jsonrpc_error(
                &mut self.out_buf,
                id,
                -32602,
                "Invalid params: unknown taskId",
            );
            let _ = self.flush_out_buf();
            return;
        };
        self.out_buf.clear();
        self.out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
        id.write_to(&mut self.out_buf);
        self.out_buf.raw(",\"result\":{\"taskId\":");
        self.out_buf.write_str(tid);
        self.out_buf.raw(",\"status\":");
        self.out_buf.write_str(status);
        self.out_buf.raw("}}");
        let _ = self.flush_out_buf();
    }

    pub(super) fn audit_exec_result(
        &mut self,
        slot: ShellSlot,
        cmd: Option<&str>,
        payload: &[u8],
        is_error: bool,
        report: EmitReport,
    ) {
        let (Some(log_path), Some(cmd_str)) = (self.cfg.audit_log.as_deref(), cmd) else {
            return;
        };
        let (ok, exit_code, payload_truncated) = match std::str::from_utf8(payload)
            .ok()
            .and_then(|s| parse_json(s).ok())
        {
            Some(ref val) => (
                val.get("ok")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(!is_error),
                val.get("exit_code")
                    .and_then(JsonValue::as_i64)
                    .and_then(|n| i32::try_from(n).ok()),
                val.get("stdout_truncated")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false)
                    || val
                        .get("stderr_truncated")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false),
            ),
            None => (!is_error, None, false),
        };
        append_audit_exec(
            &mut self.world,
            log_path,
            &AuditExecRecord {
                shell: slot.as_str(),
                ok,
                exit_code,
                truncated: report.capped || payload_truncated,
                cmd: cmd_str,
                response_bytes: report.bytes,
            },
        );
    }
}

fn parse_task_job_id(task_id: &str) -> Option<u64> {
    task_id.strip_prefix("job-")?.parse::<u64>().ok()
}
