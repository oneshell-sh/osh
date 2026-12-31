//! Double-fork detached background job launcher with optional per-stream disk quota.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal};
use osh_state::monotonic_to_ns;
use osh_sys::{
    FdIo, ForkOutcome, FsOps, HostInfo, OpenFlags, ProcessOps, SigDisp, SignalOps, SignalSet,
    TtyOps, UnixWorld, WaitOpts, WaitStatus,
};

use super::wire::{OwnedExecArgs, RESP_BG_SPAWNED, RESP_RESULT, write_resp_frame};
use super::worker::WorkerState;
use crate::agent_exec::runtime::{EnvOverride, write_tool_error};
use crate::agent_exec::runtime_env::{apply_temp_env, set_shell_pwd};
use crate::agent_exec::{SIG_USR2, current_cwd, open_stdin_source, write_all_raw};
use crate::agent_inspect::inspect_source;
use crate::agent_json::{JsonValue, JsonWriter, parse_json};

const SIG_ALRM: Signal = match Signal::from_name(b"ALRM") {
    Some(s) => s,
    None => Signal(14),
};

const DRAIN_BUF_LEN: usize = 16 * 1024;
const META_BUF_CAP: usize = 64 * 1024;

struct BgOutcome {
    exit_code: i32,
    timed_out: bool,
    policy_denied: Option<String>,
    duration_ms: u64,
}

impl BgOutcome {
    fn write_json(&self, w: &mut JsonWriter, trunc: Option<(bool, bool)>) {
        w.raw("{\"exit_code\":");
        w.write_i64(i64::from(self.exit_code));
        w.raw(",\"timed_out\":");
        w.write_bool(self.timed_out);
        w.raw(",\"policy_denied\":");
        w.write_opt_str(self.policy_denied.as_deref());
        w.raw(",\"duration_ms\":");
        w.write_u64(self.duration_ms);
        if let Some((out_trunc, err_trunc)) = trunc {
            w.raw(",\"stdout_truncated\":");
            w.write_bool(out_trunc);
            w.raw(",\"stderr_truncated\":");
            w.write_bool(err_trunc);
        }
        w.raw("}");
    }
}

pub(super) fn handle_spawn_bg(
    st: &mut WorkerState<'_>,
    job_id: u64,
    job_dir: &str,
    args: &OwnedExecArgs,
    writer: &mut JsonWriter,
) -> Result<(), String> {
    let (pid_r, pid_w) = match st.session.world.pipe_cloexec() {
        Ok(p) => p,
        Err(e) => {
            write_tool_error(
                writer,
                st.slot.as_str(),
                &format!("failed to create bg pid pipe: {}", e.reason()),
            );
            return write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_RESULT,
                true,
                writer.as_bytes(),
            );
        }
    };

    match st.session.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            let _ = st.session.world.close_fd(pid_r);
            match st.session.world.fork_subshell() {
                Ok(ForkOutcome::Child) => {
                    run_bg_grandchild(st, job_id, job_dir, args, pid_w);
                }
                Ok(ForkOutcome::Parent { .. }) | Err(_) => {
                    let _ = st.session.world.close_fd(pid_w);
                    st.session.world.exit_subshell(ExitStatus::SUCCESS);
                }
            }
        }
        Ok(ForkOutcome::Parent { child: mid_pid }) => {
            let _ = st.session.world.close_fd(pid_w);
            let mut pid_bytes = [0u8; 4];
            let mut got = 0usize;
            while got < 4 {
                match st.session.world.read_fd(pid_r, &mut pid_bytes[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
            let _ = st.session.world.close_fd(pid_r);
            let _ = st.session.world.wait_pid(
                mid_pid,
                WaitOpts {
                    nohang: false,
                    untraced: false,
                },
            );
            if got != 4 {
                write_tool_error(writer, st.slot.as_str(), "failed to spawn background job");
                return write_resp_frame(
                    &mut st.session.world,
                    st.resp_w,
                    RESP_RESULT,
                    true,
                    writer.as_bytes(),
                );
            }
            write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_BG_SPAWNED,
                false,
                &pid_bytes,
            )
        }
        Err(e) => {
            let _ = st.session.world.close_fd(pid_r);
            let _ = st.session.world.close_fd(pid_w);
            write_tool_error(
                writer,
                st.slot.as_str(),
                &format!("failed to fork background job: {}", e.reason()),
            );
            write_resp_frame(
                &mut st.session.world,
                st.resp_w,
                RESP_RESULT,
                true,
                writer.as_bytes(),
            )
        }
    }
}

fn write_bg_status(
    dir: &Path,
    job_id: u64,
    outcome: &BgOutcome,
    stdout_truncated: bool,
    stderr_truncated: bool,
) {
    let mut w = JsonWriter::with_capacity(160);
    outcome.write_json(&mut w, Some((stdout_truncated, stderr_truncated)));
    let tmp = dir.join(format!("job-{job_id}.status.tmp"));
    let final_path = dir.join(format!("job-{job_id}.status"));
    if fs::write(&tmp, w.as_bytes()).is_ok() {
        let _ = fs::rename(&tmp, &final_path);
    }
}

fn write_bg_error_status(dir: &Path, job_id: u64, duration_ms: u64) {
    let outcome = BgOutcome {
        exit_code: 1,
        timed_out: false,
        policy_denied: None,
        duration_ms,
    };
    write_bg_status(dir, job_id, &outcome, false, false);
}

fn redirect_bg_stdin(world: &mut UnixWorld, args: &OwnedExecArgs, devnull: Fd) {
    if let Some(data) = args.stdin.as_deref().filter(|s| !s.is_empty())
        && let Ok((in_fd, _)) = open_stdin_source(world, data, Some(devnull))
    {
        let _ = world.dup2(in_fd, Fd::STDIN);
        let _ = world.close_fd(in_fd);
    } else {
        let _ = world.dup2(devnull, Fd::STDIN);
    }
}

fn open_job_output_file(world: &mut UnixWorld, path: &Path) -> Option<Fd> {
    let nfb = NulFreeBytes::new(path.to_string_lossy().as_bytes()).ok()?;
    world.open_fd(&nfb, OpenFlags::WRITE_TRUNC, 0o600).ok()
}

fn close_fds(world: &mut UnixWorld, fds: &[Fd]) {
    for &fd in fds {
        let _ = world.close_fd(fd);
    }
}

fn run_bg_grandchild(
    st: &mut WorkerState<'_>,
    job_id: u64,
    job_dir: &str,
    args: &OwnedExecArgs,
    pid_w: Fd,
) -> ! {
    let _ = st.session.world.setpgid(Pid(0), Pgid(0));
    let my_pid = st.session.world.pid().0;
    let _ = write_all_raw(&mut st.session.world, pid_w, &my_pid.to_le_bytes());
    close_fds(
        &mut st.session.world,
        &[pid_w, st.req_r, st.resp_w, st.cap_out, st.cap_err],
    );
    let _ = st
        .session
        .world
        .set_signal_disposition(SIG_USR2, SigDisp::Default);

    let dir = PathBuf::from(job_dir);
    let rc = if st.cfg.max_job_output == 0 {
        execute_bg_command(st, job_id, &dir, args, true)
    } else {
        run_bg_supervised(st, job_id, &dir, args, st.cfg.max_job_output)
    };
    st.session.world.exit_subshell(ExitStatus(rc));
}

struct StreamSink {
    pipe_fd: Option<Fd>,
    file_fd: Option<Fd>,
    written: usize,
    truncated: bool,
    limit: usize,
}

impl StreamSink {
    fn drain_once(&mut self, world: &mut UnixWorld, buf: &mut [u8]) {
        let Some(pfd) = self.pipe_fd else {
            return;
        };
        match world.read_fd(pfd, buf) {
            Ok(0) => {
                let _ = world.close_fd(pfd);
                self.pipe_fd = None;
            }
            Ok(n) => {
                if self.written < self.limit {
                    let take = n.min(self.limit - self.written);
                    if let Some(ffd) = self.file_fd {
                        if write_all_raw(world, ffd, &buf[..take]).is_ok() {
                            self.written += take;
                        } else {
                            let _ = world.close_fd(ffd);
                            self.file_fd = None;
                            self.truncated = true;
                        }
                    }
                    if n > take {
                        self.truncated = true;
                    }
                } else {
                    self.truncated = true;
                }
            }
            Err(e) if e.is_interrupted() => {}
            Err(_) => {
                let _ = world.close_fd(pfd);
                self.pipe_fd = None;
            }
        }
    }

    fn close_file(&mut self, world: &mut UnixWorld) {
        if let Some(ffd) = self.file_fd.take() {
            let _ = world.close_fd(ffd);
        }
    }
}

fn drain_bg_pipes(
    world: &mut UnixWorld,
    out_r: Fd,
    err_r: Fd,
    out_file: Option<Fd>,
    err_file: Option<Fd>,
    max_bytes: usize,
) -> (bool, bool) {
    let mut out = StreamSink {
        pipe_fd: Some(out_r),
        file_fd: out_file,
        written: 0,
        truncated: false,
        limit: max_bytes,
    };
    let mut err = StreamSink {
        pipe_fd: Some(err_r),
        file_fd: err_file,
        written: 0,
        truncated: false,
        limit: max_bytes,
    };
    let mut buf = [0u8; DRAIN_BUF_LEN];
    while out.pipe_fd.is_some() || err.pipe_fd.is_some() {
        let mut poll_fds = Vec::with_capacity(2);
        if let Some(fd) = out.pipe_fd {
            poll_fds.push(fd);
        }
        if let Some(fd) = err.pipe_fd {
            poll_fds.push(fd);
        }
        let ready = match world.poll_readable(&poll_fds, -1) {
            Ok(r) => r,
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        };
        if out
            .pipe_fd
            .is_some_and(|fd| ready.iter().any(|r| r.fd == fd))
        {
            out.drain_once(world, &mut buf);
        }
        if err
            .pipe_fd
            .is_some_and(|fd| ready.iter().any(|r| r.fd == fd))
        {
            err.drain_once(world, &mut buf);
        }
    }
    if let Some(fd) = out.pipe_fd.take() {
        let _ = world.close_fd(fd);
    }
    if let Some(fd) = err.pipe_fd.take() {
        let _ = world.close_fd(fd);
    }
    out.close_file(world);
    err.close_file(world);
    (out.truncated, err.truncated)
}

fn wait_child_blocking(world: &mut UnixWorld, child: Pid) -> Option<WaitStatus> {
    loop {
        match world.wait_pid(
            child,
            WaitOpts {
                nohang: false,
                untraced: false,
            },
        ) {
            Ok(status) => return Some(status),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => return None,
        }
    }
}

fn read_meta_pipe(world: &mut UnixWorld, fd: Fd) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let keep = n.min(META_BUF_CAP.saturating_sub(out.len()));
                out.extend_from_slice(&buf[..keep]);
                if out.len() >= META_BUF_CAP {
                    break;
                }
            }
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    let _ = world.close_fd(fd);
    out
}

fn parse_bg_outcome(
    meta: &[u8],
    wait_status: Option<WaitStatus>,
    fallback_duration_ms: u64,
) -> BgOutcome {
    if let Ok(text) = std::str::from_utf8(meta)
        && let Ok(val) = parse_json(text.trim())
        && let Some(exit_code) = val
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .and_then(|n| i32::try_from(n).ok())
    {
        return BgOutcome {
            exit_code,
            timed_out: val
                .get("timed_out")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            policy_denied: val
                .get("policy_denied")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned),
            duration_ms: val
                .get("duration_ms")
                .and_then(JsonValue::as_u64)
                .unwrap_or(fallback_duration_ms),
        };
    }
    let exit_code = match wait_status {
        Some(WaitStatus::Exited(st)) => st.code(),
        Some(WaitStatus::Signaled(sig)) => 128 + sig.0,
        _ => 1,
    };
    BgOutcome {
        exit_code,
        timed_out: false,
        policy_denied: None,
        duration_ms: fallback_duration_ms,
    }
}

fn run_bg_supervised(
    st: &mut WorkerState<'_>,
    job_id: u64,
    dir: &Path,
    args: &OwnedExecArgs,
    max_job_output: usize,
) -> i32 {
    let started = Instant::now();
    let Ok((out_r, out_w)) = st.session.world.pipe_cloexec() else {
        write_bg_error_status(dir, job_id, 0);
        return 1;
    };
    let Ok((err_r, err_w)) = st.session.world.pipe_cloexec() else {
        close_fds(&mut st.session.world, &[out_r, out_w]);
        write_bg_error_status(dir, job_id, 0);
        return 1;
    };
    let Ok((meta_r, meta_w)) = st.session.world.pipe_cloexec() else {
        close_fds(&mut st.session.world, &[out_r, out_w, err_r, err_w]);
        write_bg_error_status(dir, job_id, 0);
        return 1;
    };

    match st.session.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            close_fds(&mut st.session.world, &[out_r, err_r, meta_r]);
            let _ = st.session.world.dup2(out_w, Fd::STDOUT);
            let _ = st.session.world.dup2(err_w, Fd::STDERR);
            close_fds(&mut st.session.world, &[out_w, err_w]);
            redirect_bg_stdin(&mut st.session.world, args, st.devnull);

            let outcome = execute_bg_body(st, args, started);
            let mut w = JsonWriter::with_capacity(128);
            outcome.write_json(&mut w, None);
            let _ = write_all_raw(&mut st.session.world, meta_w, w.as_bytes());
            let _ = st.session.world.close_fd(meta_w);
            st.session
                .world
                .exit_subshell(ExitStatus(outcome.exit_code));
        }
        Ok(ForkOutcome::Parent { child }) => {
            close_fds(&mut st.session.world, &[out_w, err_w, meta_w]);
            let out_file = open_job_output_file(
                &mut st.session.world,
                &dir.join(format!("job-{job_id}.out")),
            );
            let err_file = open_job_output_file(
                &mut st.session.world,
                &dir.join(format!("job-{job_id}.err")),
            );
            let (out_trunc, err_trunc) = drain_bg_pipes(
                &mut st.session.world,
                out_r,
                err_r,
                out_file,
                err_file,
                max_job_output,
            );
            let wait_status = wait_child_blocking(&mut st.session.world, child);
            let meta = read_meta_pipe(&mut st.session.world, meta_r);
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let outcome = parse_bg_outcome(&meta, wait_status, elapsed_ms);
            write_bg_status(dir, job_id, &outcome, out_trunc, err_trunc);
            outcome.exit_code
        }
        Err(_) => {
            close_fds(
                &mut st.session.world,
                &[out_r, out_w, err_r, err_w, meta_r, meta_w],
            );
            write_bg_error_status(dir, job_id, 0);
            1
        }
    }
}

pub(super) fn execute_bg_command(
    st: &mut WorkerState<'_>,
    job_id: u64,
    dir: &Path,
    args: &OwnedExecArgs,
    redirect_stdio: bool,
) -> i32 {
    let started = Instant::now();
    if redirect_stdio {
        let Some(out_fd) = open_job_output_file(
            &mut st.session.world,
            &dir.join(format!("job-{job_id}.out")),
        ) else {
            write_bg_error_status(dir, job_id, 0);
            return 1;
        };
        let Some(err_fd) = open_job_output_file(
            &mut st.session.world,
            &dir.join(format!("job-{job_id}.err")),
        ) else {
            let _ = st.session.world.close_fd(out_fd);
            write_bg_error_status(dir, job_id, 0);
            return 1;
        };
        let _ = st.session.world.dup2(out_fd, Fd::STDOUT);
        let _ = st.session.world.dup2(err_fd, Fd::STDERR);
        close_fds(&mut st.session.world, &[out_fd, err_fd]);
        redirect_bg_stdin(&mut st.session.world, args, st.devnull);
    }

    let outcome = execute_bg_body(st, args, started);
    write_bg_status(dir, job_id, &outcome, false, false);
    outcome.exit_code
}

fn execute_bg_body(st: &mut WorkerState<'_>, args: &OwnedExecArgs, started: Instant) -> BgOutcome {
    if let Some(ref sp) = st.static_policy {
        let report = inspect_source(
            args.command.as_bytes(),
            st.slot.dialect(),
            st.slot.as_str(),
            sp,
        );
        if report.ok
            && let Some(reason) = report.policy.violations.into_iter().next()
        {
            return BgOutcome {
                exit_code: 126,
                timed_out: false,
                policy_denied: Some(reason),
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            };
        }
    }

    if let Some(cwd_arg) = args.cwd.as_deref()
        && let Ok(nfb) = NulFreeBytes::new(cwd_arg.as_bytes())
        && st.session.world.chdir(&nfb).is_ok()
    {
        let resolved = current_cwd(&st.session.world);
        set_shell_pwd(&mut st.session, &resolved);
    }
    if let Some(ref entries) = args.env {
        let borrowed: Vec<EnvOverride<'_>> = entries
            .iter()
            .map(|(k, v)| (Cow::Borrowed(k.as_str()), Cow::Borrowed(v.as_str())))
            .collect();
        let _ = apply_temp_env(&mut st.session, &borrowed);
    }

    st.session.state.core.last_policy_denied = None;
    st.session.state.core.timed_out = false;
    st.session.state.core.cancelled = false;
    st.session.state.core.cancel_sig = None;
    st.session.state.core.deadline_ns = None;

    let timeout_ms = args.timeout_ms.unwrap_or(st.cfg.timeout_ms);
    if timeout_ms > 0 {
        let now_ns = i64::try_from(monotonic_to_ns(st.session.world.monotonic_now())).unwrap_or(0);
        let delta_ns = i64::try_from(timeout_ms.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
        st.session.state.core.deadline_ns = Some(now_ns.saturating_add(delta_ns));
        let _ = st
            .session
            .world
            .set_signal_disposition(SIG_ALRM, SigDisp::Catch);
        st.session.world.set_alarm_ms(timeout_ms);
    }

    let _ = st.session.eval_command_string(args.command.as_bytes());
    let timed_out = if timeout_ms > 0 {
        st.session.world.set_alarm_ms(0);
        let mask = SignalSet::from_raw(1u64 << (SIG_ALRM.0 as u32));
        let _ = st.session.world.take_pending_signals_masked(mask);
        st.session.state.core.deadline_ns = None;
        std::mem::replace(&mut st.session.state.core.timed_out, false)
    } else {
        std::mem::replace(&mut st.session.state.core.timed_out, false)
    };
    let exit_code = if timed_out {
        124
    } else {
        st.session.state.core.last_status.code()
    };
    let policy_denied = st.session.state.core.last_policy_denied.take();
    BgOutcome {
        exit_code,
        timed_out,
        policy_denied,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}
