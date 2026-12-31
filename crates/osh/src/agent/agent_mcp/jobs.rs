//! Detached background job registry and non-blocking `wait_ms` waiters for `osh mcp`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use osh_core::{Pgid, Pid, Signal};
use osh_sys::{KillTarget, SignalOps, UnixWorld};

use super::request::OwnedId;
use crate::agent_exec::runtime::ShellSlot;
use crate::agent_json::{JsonValue, JsonWriter, parse_json};

const SIG_TERM: Signal = match Signal::from_name(b"TERM") {
    Some(s) => s,
    None => Signal(15),
};
const SIG_KILL: Signal = match Signal::from_name(b"KILL") {
    Some(s) => s,
    None => Signal(9),
};

const WAITER_POLL_MS: u64 = 25;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum JobStatus {
    Running,
    Exited,
    TimedOut,
    Killed,
}

impl JobStatus {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::TimedOut => "timed_out",
            Self::Killed => "killed",
        }
    }
}

pub(super) struct JobEntry {
    pub(super) job_id: u64,
    pub(super) shell: ShellSlot,
    pub(super) command: String,
    pub(super) pid: i32,
    pub(super) pgid: i32,
    pub(super) out_path: PathBuf,
    pub(super) err_path: PathBuf,
    pub(super) status_path: PathBuf,
    pub(super) status: JobStatus,
    pub(super) exit_code: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) stdout_truncated: bool,
    pub(super) stderr_truncated: bool,
    pub(super) policy_denied: Option<String>,
    pub(super) duration_ms: Option<u64>,
}

enum WaitKind {
    Status,
    Output {
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: usize,
    },
}

struct JobWaiter {
    id: OwnedId,
    job_id: u64,
    kind: WaitKind,
    deadline: Instant,
}

/// Manages detached background jobs inside a private `0700` temp directory.
pub(super) struct JobManager {
    job_dir: Option<PathBuf>,
    next_job_id: u64,
    jobs: BTreeMap<u64, JobEntry>,
    waiters: Vec<JobWaiter>,
}

pub(super) struct OutputQuery {
    pub(super) job_id: u64,
    pub(super) stdout_offset: u64,
    pub(super) stderr_offset: u64,
    pub(super) max_bytes: usize,
    pub(super) wait_ms: u64,
}

impl JobManager {
    pub(super) fn new() -> Self {
        Self {
            job_dir: None,
            next_job_id: 1,
            jobs: BTreeMap::new(),
            waiters: Vec::new(),
        }
    }

    pub(super) fn has_waiters(&self) -> bool {
        !self.waiters.is_empty()
    }

    pub(super) fn next_timeout_ms(&self, now: Instant) -> Option<i32> {
        let min_deadline = self.waiters.iter().map(|w| w.deadline).min()?;
        if now >= min_deadline {
            return Some(0);
        }
        let rem_ms = min_deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(u128::from(WAITER_POLL_MS));
        i32::try_from(rem_ms).ok().or(Some(i32::MAX))
    }

    /// Lazily creates `$TMPDIR/osh-mcp-<pid>` with `0700` permissions.
    pub(super) fn ensure_job_dir(&mut self) -> Result<&Path, String> {
        if self.job_dir.is_none() {
            let dir = std::env::temp_dir().join(format!("osh-mcp-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(&dir)
                .map_err(|e| format!("failed to create job dir '{}': {e}", dir.display()))?;
            self.job_dir = Some(dir);
        }
        self.job_dir
            .as_deref()
            .ok_or_else(|| "job dir unavailable".to_owned())
    }

    pub(super) fn alloc_job_id(&mut self) -> u64 {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        id
    }

    pub(super) fn register(&mut self, job_id: u64, shell: ShellSlot, command: String, pid: i32) {
        let Some(dir) = self.job_dir.as_ref() else {
            return;
        };
        let entry = JobEntry {
            job_id,
            shell,
            command,
            pid,
            pgid: pid,
            out_path: dir.join(format!("job-{job_id}.out")),
            err_path: dir.join(format!("job-{job_id}.err")),
            status_path: dir.join(format!("job-{job_id}.status")),
            status: JobStatus::Running,
            exit_code: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
            policy_denied: None,
            duration_ms: None,
        };
        self.jobs.insert(job_id, entry);
    }

    fn refresh_entry(entry: &mut JobEntry) {
        if entry.status != JobStatus::Running {
            return;
        }
        let Ok(raw) = fs::read_to_string(&entry.status_path) else {
            return;
        };
        let Ok(val) = parse_json(raw.trim()) else {
            return;
        };
        entry.exit_code = val
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .and_then(|n| i32::try_from(n).ok());
        entry.timed_out = val
            .get("timed_out")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        entry.stdout_truncated = val
            .get("stdout_truncated")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        entry.stderr_truncated = val
            .get("stderr_truncated")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        entry.policy_denied = val
            .get("policy_denied")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        entry.duration_ms = val.get("duration_ms").and_then(JsonValue::as_u64);
        entry.status = if entry.timed_out {
            JobStatus::TimedOut
        } else {
            JobStatus::Exited
        };
    }

    fn file_size(path: &Path) -> u64 {
        fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }

    fn read_chunk(path: &Path, offset: u64, max_bytes: usize) -> (String, u64, u64) {
        let total = Self::file_size(path);
        if offset >= total || max_bytes == 0 {
            return (String::new(), offset.min(total), total);
        }
        let Ok(mut f) = File::open(path) else {
            return (String::new(), offset.min(total), total);
        };
        if f.seek(SeekFrom::Start(offset)).is_err() {
            return (String::new(), offset.min(total), total);
        }
        let want = (total - offset).min(u64::try_from(max_bytes).unwrap_or(u64::MAX));
        let want_usize = usize::try_from(want).unwrap_or(max_bytes);
        let mut buf = vec![0u8; want_usize];
        let mut read = 0usize;
        while read < want_usize {
            match f.read(&mut buf[read..]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        buf.truncate(read);
        let next_off = offset.saturating_add(u64::try_from(read).unwrap_or(0));
        let text = String::from_utf8_lossy(&buf).into_owned();
        (text, next_off, total)
    }

    fn write_unknown(w: &mut JsonWriter, job_id: u64) {
        w.clear();
        w.raw("{\"ok\":false,\"error\":");
        w.write_str(&format!("unknown job_id: {job_id}"));
        w.raw("}");
    }

    fn write_opt_i32(w: &mut JsonWriter, v: Option<i32>) {
        match v {
            Some(n) => w.write_i64(i64::from(n)),
            None => w.write_null(),
        }
    }

    fn write_opt_u64(w: &mut JsonWriter, v: Option<u64>) {
        match v {
            Some(n) => w.write_u64(n),
            None => w.write_null(),
        }
    }

    fn write_status_json(entry: &JobEntry, w: &mut JsonWriter) {
        let out_bytes = Self::file_size(&entry.out_path);
        let err_bytes = Self::file_size(&entry.err_path);
        w.clear();
        w.raw("{\"ok\":true,\"job_id\":");
        w.write_u64(entry.job_id);
        w.raw(",\"shell\":");
        w.write_str(entry.shell.as_str());
        w.raw(",\"status\":");
        w.write_str(entry.status.as_str());
        w.raw(",\"pid\":");
        w.write_i64(i64::from(entry.pid));
        w.raw(",\"pgid\":");
        w.write_i64(i64::from(entry.pgid));
        w.raw(",\"stdout_bytes\":");
        w.write_u64(out_bytes);
        w.raw(",\"stderr_bytes\":");
        w.write_u64(err_bytes);
        w.raw(",\"stdout_truncated\":");
        w.write_bool(entry.stdout_truncated);
        w.raw(",\"stderr_truncated\":");
        w.write_bool(entry.stderr_truncated);
        w.raw(",\"exit_code\":");
        Self::write_opt_i32(w, entry.exit_code);
        w.raw(",\"timed_out\":");
        w.write_bool(entry.timed_out);
        w.raw(",\"policy_denied\":");
        w.write_opt_str(entry.policy_denied.as_deref());
        w.raw(",\"duration_ms\":");
        Self::write_opt_u64(w, entry.duration_ms);
        w.raw("}");
    }

    fn write_output_json(
        entry: &JobEntry,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: usize,
        w: &mut JsonWriter,
    ) {
        let (stdout, next_out, total_out) =
            Self::read_chunk(&entry.out_path, stdout_offset, max_bytes);
        let (stderr, next_err, total_err) =
            Self::read_chunk(&entry.err_path, stderr_offset, max_bytes);
        w.clear();
        w.raw("{\"ok\":true,\"job_id\":");
        w.write_u64(entry.job_id);
        w.raw(",\"shell\":");
        w.write_str(entry.shell.as_str());
        w.raw(",\"status\":");
        w.write_str(entry.status.as_str());
        w.raw(",\"stdout\":");
        w.write_str(&stdout);
        w.raw(",\"stderr\":");
        w.write_str(&stderr);
        w.raw(",\"stdout_offset\":");
        w.write_u64(next_out);
        w.raw(",\"stderr_offset\":");
        w.write_u64(next_err);
        w.raw(",\"stdout_bytes\":");
        w.write_u64(total_out);
        w.raw(",\"stderr_bytes\":");
        w.write_u64(total_err);
        w.raw(",\"stdout_truncated\":");
        w.write_bool(entry.stdout_truncated);
        w.raw(",\"stderr_truncated\":");
        w.write_bool(entry.stderr_truncated);
        w.raw(",\"exit_code\":");
        Self::write_opt_i32(w, entry.exit_code);
        w.raw(",\"timed_out\":");
        w.write_bool(entry.timed_out);
        w.raw(",\"policy_denied\":");
        w.write_opt_str(entry.policy_denied.as_deref());
        w.raw(",\"duration_ms\":");
        Self::write_opt_u64(w, entry.duration_ms);
        w.raw("}");
    }

    pub(super) fn list_json(&mut self, w: &mut JsonWriter) {
        w.clear();
        w.raw("{\"ok\":true,\"jobs\":[");
        let mut first = true;
        for entry in self.jobs.values_mut() {
            Self::refresh_entry(entry);
            if !first {
                w.raw(",");
            }
            first = false;
            let out_bytes = Self::file_size(&entry.out_path);
            let err_bytes = Self::file_size(&entry.err_path);
            w.raw("{\"job_id\":");
            w.write_u64(entry.job_id);
            w.raw(",\"shell\":");
            w.write_str(entry.shell.as_str());
            w.raw(",\"status\":");
            w.write_str(entry.status.as_str());
            w.raw(",\"pid\":");
            w.write_i64(i64::from(entry.pid));
            w.raw(",\"pgid\":");
            w.write_i64(i64::from(entry.pgid));
            w.raw(",\"command\":");
            w.write_str(&entry.command);
            w.raw(",\"stdout_bytes\":");
            w.write_u64(out_bytes);
            w.raw(",\"stderr_bytes\":");
            w.write_u64(err_bytes);
            w.raw(",\"exit_code\":");
            Self::write_opt_i32(w, entry.exit_code);
            w.raw("}");
        }
        w.raw("]}");
    }

    /// Returns `Some(is_error)` if answered immediately, or `None` if registered as a waiter.
    pub(super) fn status_or_wait(
        &mut self,
        id: &OwnedId,
        job_id: u64,
        wait_ms: u64,
        w: &mut JsonWriter,
    ) -> Option<bool> {
        let Some(entry) = self.jobs.get_mut(&job_id) else {
            Self::write_unknown(w, job_id);
            return Some(true);
        };
        Self::refresh_entry(entry);
        if entry.status != JobStatus::Running || wait_ms == 0 {
            Self::write_status_json(entry, w);
            return Some(false);
        }
        self.waiters.push(JobWaiter {
            id: id.clone(),
            job_id,
            kind: WaitKind::Status,
            deadline: Instant::now() + Duration::from_millis(wait_ms),
        });
        None
    }

    /// Returns `Some(is_error)` if answered immediately, or `None` if registered as a waiter.
    pub(super) fn output_or_wait(
        &mut self,
        id: &OwnedId,
        q: OutputQuery,
        w: &mut JsonWriter,
    ) -> Option<bool> {
        let Some(entry) = self.jobs.get_mut(&q.job_id) else {
            Self::write_unknown(w, q.job_id);
            return Some(true);
        };
        Self::refresh_entry(entry);
        let has_new = Self::file_size(&entry.out_path) > q.stdout_offset
            || Self::file_size(&entry.err_path) > q.stderr_offset;
        if has_new || entry.status != JobStatus::Running || q.wait_ms == 0 {
            Self::write_output_json(entry, q.stdout_offset, q.stderr_offset, q.max_bytes, w);
            return Some(false);
        }
        self.waiters.push(JobWaiter {
            id: id.clone(),
            job_id: q.job_id,
            kind: WaitKind::Output {
                stdout_offset: q.stdout_offset,
                stderr_offset: q.stderr_offset,
                max_bytes: q.max_bytes,
            },
            deadline: Instant::now() + Duration::from_millis(q.wait_ms),
        });
        None
    }

    pub(super) fn kill_json(
        &mut self,
        world: &mut UnixWorld,
        job_id: u64,
        w: &mut JsonWriter,
    ) -> bool {
        let Some(entry) = self.jobs.get_mut(&job_id) else {
            Self::write_unknown(w, job_id);
            return true;
        };
        Self::refresh_entry(entry);
        if entry.status == JobStatus::Running {
            let _ = world.send_signal(KillTarget::Pgid(Pgid(entry.pgid)), SIG_TERM);
            let _ = world.send_signal(KillTarget::Pgid(Pgid(entry.pgid)), SIG_KILL);
            let _ = world.send_signal(KillTarget::Pid(Pid(entry.pid)), SIG_KILL);
            entry.status = JobStatus::Killed;
        }
        w.clear();
        w.raw("{\"ok\":true,\"job_id\":");
        w.write_u64(entry.job_id);
        w.raw(",\"shell\":");
        w.write_str(entry.shell.as_str());
        w.raw(",\"status\":\"killed\",\"pid\":");
        w.write_i64(i64::from(entry.pid));
        w.raw(",\"pgid\":");
        w.write_i64(i64::from(entry.pgid));
        w.raw("}");
        false
    }

    pub(super) fn task_status(&mut self, job_id: u64) -> Option<&'static str> {
        let entry = self.jobs.get_mut(&job_id)?;
        Self::refresh_entry(entry);
        Some(match entry.status {
            JobStatus::Running => "working",
            JobStatus::Exited => "completed",
            JobStatus::TimedOut => "failed",
            JobStatus::Killed => "cancelled",
        })
    }

    pub(super) fn cancel_task(
        &mut self,
        world: &mut UnixWorld,
        job_id: u64,
    ) -> Option<&'static str> {
        let entry = self.jobs.get_mut(&job_id)?;
        Self::refresh_entry(entry);
        if entry.status == JobStatus::Running {
            let _ = world.send_signal(KillTarget::Pgid(Pgid(entry.pgid)), SIG_TERM);
            let _ = world.send_signal(KillTarget::Pgid(Pgid(entry.pgid)), SIG_KILL);
            let _ = world.send_signal(KillTarget::Pid(Pid(entry.pid)), SIG_KILL);
            entry.status = JobStatus::Killed;
        }
        Some("cancelled")
    }

    pub(super) fn cancel_waiter(&mut self, target: &OwnedId) -> bool {
        let before = self.waiters.len();
        self.waiters.retain(|w| &w.id != target);
        self.waiters.len() != before
    }

    pub(super) fn tick_waiters(&mut self, now: Instant) -> Vec<(OwnedId, Vec<u8>, bool)> {
        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        let mut buf = JsonWriter::with_capacity(512);
        for waiter in self.waiters.drain(..) {
            let Some(entry) = self.jobs.get_mut(&waiter.job_id) else {
                Self::write_unknown(&mut buf, waiter.job_id);
                ready.push((waiter.id, buf.as_bytes().to_vec(), true));
                continue;
            };
            Self::refresh_entry(entry);
            let expired = now >= waiter.deadline;
            let done = match waiter.kind {
                WaitKind::Status => entry.status != JobStatus::Running || expired,
                WaitKind::Output {
                    stdout_offset,
                    stderr_offset,
                    ..
                } => {
                    Self::file_size(&entry.out_path) > stdout_offset
                        || Self::file_size(&entry.err_path) > stderr_offset
                        || entry.status != JobStatus::Running
                        || expired
                }
            };
            if !done {
                remaining.push(waiter);
                continue;
            }
            match waiter.kind {
                WaitKind::Status => Self::write_status_json(entry, &mut buf),
                WaitKind::Output {
                    stdout_offset,
                    stderr_offset,
                    max_bytes,
                } => Self::write_output_json(
                    entry,
                    stdout_offset,
                    stderr_offset,
                    max_bytes,
                    &mut buf,
                ),
            }
            ready.push((waiter.id, buf.as_bytes().to_vec(), false));
        }
        self.waiters = remaining;
        ready
    }

    pub(super) fn shutdown(&mut self, world: &mut UnixWorld) {
        for entry in self.jobs.values_mut() {
            Self::refresh_entry(entry);
            if entry.status == JobStatus::Running {
                let _ = world.send_signal(KillTarget::Pgid(Pgid(entry.pgid)), SIG_TERM);
                let _ = world.send_signal(KillTarget::Pgid(Pgid(entry.pgid)), SIG_KILL);
                let _ = world.send_signal(KillTarget::Pid(Pid(entry.pid)), SIG_KILL);
                entry.status = JobStatus::Killed;
            }
        }
        if let Some(dir) = self.job_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}
