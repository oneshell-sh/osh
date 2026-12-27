//! Double-fork detached background job launcher for `osh mcp` workers.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal};
use osh_state::monotonic_to_ns;
use osh_sys::{
    FdIo, ForkOutcome, FsOps, HostInfo, OpenFlags, ProcessOps, SigDisp, SignalOps, SignalSet,
    TtyOps, WaitOpts,
};

use super::wire::{OwnedExecArgs, RESP_BG_SPAWNED, RESP_RESULT, write_resp_frame};
use super::worker::WorkerState;
use crate::agent_exec::runtime::{EnvOverride, write_tool_error};
use crate::agent_exec::runtime_env::{apply_temp_env, set_shell_pwd};
use crate::agent_exec::{SIG_USR2, current_cwd, open_stdin_source};
use crate::agent_inspect::inspect_source;
use crate::agent_json::JsonWriter;

const SIG_ALRM: Signal = match Signal::from_name(b"ALRM") {
    Some(s) => s,
    None => Signal(14),
};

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
    exit_code: i32,
    timed_out: bool,
    policy_denied: Option<&str>,
    duration_ms: u64,
) {
    let mut w = JsonWriter::with_capacity(128);
    w.raw("{\"exit_code\":");
    w.write_i64(i64::from(exit_code));
    w.raw(",\"timed_out\":");
    w.write_bool(timed_out);
    w.raw(",\"policy_denied\":");
    w.write_opt_str(policy_denied);
    w.raw(",\"duration_ms\":");
    w.write_u64(duration_ms);
    w.raw("}");
    let tmp = dir.join(format!("job-{job_id}.status.tmp"));
    let final_path = dir.join(format!("job-{job_id}.status"));
    if fs::write(&tmp, w.as_bytes()).is_ok() {
        let _ = fs::rename(&tmp, &final_path);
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
    let _ = crate::agent_exec::write_all_raw(&mut st.session.world, pid_w, &my_pid.to_le_bytes());
    let _ = st.session.world.close_fd(pid_w);
    let _ = st.session.world.close_fd(st.req_r);
    let _ = st.session.world.close_fd(st.resp_w);
    let _ = st.session.world.close_fd(st.cap_out);
    let _ = st.session.world.close_fd(st.cap_err);
    let _ = st
        .session
        .world
        .set_signal_disposition(SIG_USR2, SigDisp::Default);

    let dir = PathBuf::from(job_dir);
    let rc = execute_bg_command(st, job_id, &dir, args, true);
    st.session.world.exit_subshell(ExitStatus(rc));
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
        let out_path = dir.join(format!("job-{job_id}.out"));
        let err_path = dir.join(format!("job-{job_id}.err"));
        let (Ok(out_nfb), Ok(err_nfb)) = (
            NulFreeBytes::new(out_path.to_string_lossy().as_bytes()),
            NulFreeBytes::new(err_path.to_string_lossy().as_bytes()),
        ) else {
            write_bg_status(dir, job_id, 1, false, None, 0);
            return 1;
        };
        let Ok(out_fd) = st
            .session
            .world
            .open_fd(&out_nfb, OpenFlags::WRITE_TRUNC, 0o600)
        else {
            write_bg_status(dir, job_id, 1, false, None, 0);
            return 1;
        };
        let Ok(err_fd) = st
            .session
            .world
            .open_fd(&err_nfb, OpenFlags::WRITE_TRUNC, 0o600)
        else {
            write_bg_status(dir, job_id, 1, false, None, 0);
            return 1;
        };
        let _ = st.session.world.dup2(out_fd, Fd::STDOUT);
        let _ = st.session.world.dup2(err_fd, Fd::STDERR);
        let _ = st.session.world.close_fd(out_fd);
        let _ = st.session.world.close_fd(err_fd);
        if let Some(data) = args.stdin.as_deref().filter(|s| !s.is_empty())
            && let Ok((in_fd, _)) = open_stdin_source(&mut st.session.world, data, Some(st.devnull))
        {
            let _ = st.session.world.dup2(in_fd, Fd::STDIN);
            let _ = st.session.world.close_fd(in_fd);
        } else {
            let _ = st.session.world.dup2(st.devnull, Fd::STDIN);
        }
    }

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
            write_bg_status(
                dir,
                job_id,
                126,
                false,
                Some(&reason),
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            return 126;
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
    write_bg_status(
        dir,
        job_id,
        exit_code,
        timed_out,
        policy_denied.as_deref(),
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
    exit_code
}
