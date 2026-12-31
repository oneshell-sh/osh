//! Optional `0600` JSONL audit logging for `osh mcp` tool calls.

use osh_core::NulFreeBytes;
use osh_sys::{FdIo, HostInfo, OpenFlags, UnixWorld};

use crate::agent_exec::write_all_raw;
use crate::agent_json::JsonWriter;

const AUDIT_CMD_PREVIEW_CAP: usize = 256;

fn warn_stderr(world: &mut UnixWorld, msg: &str) {
    let _ = write_all_raw(world, osh_core::Fd::STDERR, msg.as_bytes());
}

/// Checks at server startup whether `path` can be opened for `0600` append writes.
/// Failures emit a warning to stderr and do not abort the server.
pub(super) fn preflight_audit_log(world: &mut UnixWorld, path: &str) {
    let Ok(nfb) = NulFreeBytes::new(path.as_bytes()) else {
        warn_stderr(
            world,
            &format!("osh mcp: warning: audit log path contains NUL byte: {path}\n"),
        );
        return;
    };
    match world.open_fd(&nfb, OpenFlags::WRITE_APPEND, 0o600) {
        Ok(fd) => {
            let _ = world.close_fd(fd);
        }
        Err(err) => {
            warn_stderr(
                world,
                &format!(
                    "osh mcp: warning: audit log not writable ({path}): {}\n",
                    err.reason()
                ),
            );
        }
    }
}

fn append_audit_line(world: &mut UnixWorld, path: &str, line: &[u8]) {
    let Ok(nfb) = NulFreeBytes::new(path.as_bytes()) else {
        return;
    };
    let fd = match world.open_fd(&nfb, OpenFlags::WRITE_APPEND, 0o600) {
        Ok(fd) => fd,
        Err(err) => {
            warn_stderr(
                world,
                &format!(
                    "osh mcp: warning: audit log open failed ({path}): {}\n",
                    err.reason()
                ),
            );
            return;
        }
    };
    if let Err(err) = write_all_raw(world, fd, line) {
        warn_stderr(
            world,
            &format!("osh mcp: warning: audit log write failed ({path}): {err}\n"),
        );
    }
    let _ = world.close_fd(fd);
}

fn truncate_cmd_preview(cmd: &str) -> &str {
    if cmd.len() <= AUDIT_CMD_PREVIEW_CAP {
        return cmd;
    }
    let mut idx = AUDIT_CMD_PREVIEW_CAP;
    while idx > 0 && !cmd.is_char_boundary(idx) {
        idx -= 1;
    }
    &cmd[..idx]
}

/// Structured fields for a foreground `exec` JSONL audit entry.
pub(super) struct AuditExecRecord<'a> {
    pub(super) shell: &'a str,
    pub(super) ok: bool,
    pub(super) exit_code: Option<i32>,
    pub(super) truncated: bool,
    pub(super) cmd: &'a str,
    pub(super) response_bytes: usize,
}

/// Appends a single JSONL audit record for a completed foreground `exec` tool call.
pub(super) fn append_audit_exec(world: &mut UnixWorld, path: &str, record: &AuditExecRecord<'_>) {
    let (ts, _) = world.realtime_now();
    let pid = std::process::id();
    let mut w = JsonWriter::with_capacity(256);
    w.raw("{\"ts\":");
    w.write_i64(ts);
    w.raw(",\"pid\":");
    w.write_u64(u64::from(pid));
    w.raw(",\"shell\":");
    w.write_str(record.shell);
    w.raw(",\"tool\":\"exec\",\"ok\":");
    w.write_bool(record.ok);
    w.raw(",\"exit_code\":");
    match record.exit_code {
        Some(code) => w.write_i64(i64::from(code)),
        None => w.raw("null"),
    }
    w.raw(",\"truncated\":");
    w.write_bool(record.truncated);
    w.raw(",\"response_bytes\":");
    w.write_u64(record.response_bytes as u64);
    w.raw(",\"cmd\":");
    w.write_str(truncate_cmd_preview(record.cmd));
    w.raw("}\n");
    append_audit_line(world, path, w.as_bytes());
}

/// Appends a single JSONL audit record for a spawned background `exec` job.
#[allow(
    clippy::too_many_arguments,
    reason = "audit record captures flat JSONL fields directly"
)]
pub(super) fn append_audit_bg(
    world: &mut UnixWorld,
    path: &str,
    shell: &str,
    ok: bool,
    job_id: u64,
    gpid: i32,
    cmd: &str,
    response_bytes: usize,
) {
    let (ts, _) = world.realtime_now();
    let pid = std::process::id();
    let mut w = JsonWriter::with_capacity(256);
    w.raw("{\"ts\":");
    w.write_i64(ts);
    w.raw(",\"pid\":");
    w.write_u64(u64::from(pid));
    w.raw(",\"shell\":");
    w.write_str(shell);
    w.raw(",\"tool\":\"exec_bg\",\"ok\":");
    w.write_bool(ok);
    w.raw(",\"job_id\":");
    w.write_u64(job_id);
    w.raw(",\"gpid\":");
    w.write_i64(i64::from(gpid));
    w.raw(",\"response_bytes\":");
    w.write_u64(response_bytes as u64);
    w.raw(",\"cmd\":");
    w.write_str(truncate_cmd_preview(cmd));
    w.raw("}\n");
    append_audit_line(world, path, w.as_bytes());
}
