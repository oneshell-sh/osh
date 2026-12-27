//! Reset-barrier queue and post-emit audit helpers for `Reactor`.

use super::audit::append_audit_exec;
use super::reactor::{PendingReq, Reactor, ReqKind, ResetAllBarrier};
use super::request::OwnedId;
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

    pub(super) fn audit_exec_result(
        &mut self,
        slot: ShellSlot,
        cmd: Option<&str>,
        payload: &[u8],
        is_error: bool,
        response_bytes: usize,
    ) {
        let (Some(log_path), Some(cmd_str)) = (self.cfg.audit_log.as_deref(), cmd) else {
            return;
        };
        let (ok, exit_code) = match std::str::from_utf8(payload)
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
            ),
            None => (!is_error, None),
        };
        append_audit_exec(
            &mut self.world,
            log_path,
            slot.as_str(),
            ok,
            exit_code,
            cmd_str,
            response_bytes,
        );
    }
}
