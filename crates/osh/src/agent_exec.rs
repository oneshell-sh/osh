//! Sandboxed execution engine (`osh exec`) and persistent NDJSON server (`osh agent`).

mod capture;
mod server;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use osh_core::{DialectId, Fd, NulFreeBytes, Signal, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ExecPolicy, Value, monotonic_to_ns};
use osh_sys::{FdIo, FsOps, HostInfo, SigDisp, SignalOps, SignalSet, UnixWorld, visit_os_environ};

pub use self::capture::TruncateMode;
use self::capture::{open_anon_capture_fd, open_stdin_source, read_captured_fd, reset_capture_fd};
pub use self::server::run_agent_server;
use crate::agent_inspect::inspect_source;
use crate::agent_json::JsonWriter;
use crate::session::ShellSession;

/// Default per-stream capture ceiling (1 MiB).
pub const DEFAULT_MAX_OUTPUT: usize = 1024 * 1024;

const HIGH_FD_MIN: i32 = 10;

/// Session configuration shared by `osh exec` and `osh agent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionConfig {
    pub dialect: DialectId,
    pub dialect_label: String,
    pub cwd: Option<String>,
    pub max_output: usize,
    pub timeout_ms: u64,
    pub truncate: TruncateMode,
    pub jit_enabled: bool,
    pub clear_env: bool,
    pub env_overrides: Vec<(SmallBytes, SmallBytes)>,
    pub policy: ExecPolicy,
}

/// Structured outcome of executing one command string in a [`ShellSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutcome {
    pub ok: bool,
    pub exit_code: i32,
    pub exit_requested: bool,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub cwd_before: String,
    pub cwd: String,
    pub env_changed: BTreeMap<String, String>,
    pub env_unset: Vec<String>,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub spawned: Vec<String>,
    pub policy_denied: Option<String>,
    pub error: Option<String>,
}

impl ExecOutcome {
    /// Writes the common outcome fields (without enclosing braces) into `w`.
    pub fn write_fields(&self, w: &mut JsonWriter, dialect: &str) {
        w.raw("\"dialect\":");
        w.write_str(dialect);
        w.raw(",\"ok\":");
        w.write_bool(self.ok);
        w.raw(",\"exit_code\":");
        w.write_i64(i64::from(self.exit_code));
        w.raw(",\"exit_requested\":");
        w.write_bool(self.exit_requested);
        w.raw(",\"stdout\":");
        w.write_str(&self.stdout);
        w.raw(",\"stderr\":");
        w.write_str(&self.stderr);
        w.raw(",\"stdout_bytes\":");
        w.write_u64(self.stdout_bytes);
        w.raw(",\"stderr_bytes\":");
        w.write_u64(self.stderr_bytes);
        w.raw(",\"stdout_truncated\":");
        w.write_bool(self.stdout_truncated);
        w.raw(",\"stderr_truncated\":");
        w.write_bool(self.stderr_truncated);
        w.raw(",\"cwd_before\":");
        w.write_str(&self.cwd_before);
        w.raw(",\"cwd\":");
        w.write_str(&self.cwd);
        w.raw(",\"env_changed\":");
        w.write_kv_map(&self.env_changed);
        w.raw(",\"env_unset\":");
        w.write_str_array(&self.env_unset);
        w.raw(",\"duration_ms\":");
        w.write_u64(self.duration_ms);
        w.raw(",\"timed_out\":");
        w.write_bool(self.timed_out);
        w.raw(",\"spawned\":");
        w.write_str_array(&self.spawned);
        w.raw(",\"policy_denied\":");
        w.write_opt_str(self.policy_denied.as_deref());
        w.raw(",\"error\":");
        w.write_opt_str(self.error.as_deref());
    }

    /// Serializes a standalone `osh.exec.v1` JSON line.
    #[must_use]
    pub fn to_exec_json(&self, dialect: &str) -> String {
        let mut w = JsonWriter::new();
        w.raw("{\"schema\":\"osh.exec.v1\",\"engine\":\"osh-rust\",");
        self.write_fields(&mut w, dialect);
        w.raw("}");
        w.finish()
    }
}

pub(super) struct TurnOptions<'a> {
    pub(super) stdin: Option<&'a str>,
    pub(super) max_output: usize,
    pub(super) timeout_ms: u64,
    pub(super) truncate: TruncateMode,
    pub(super) reuse_fds: Option<(Fd, Fd, Fd)>,
    pub(super) env_cache: Option<&'a mut (Option<u64>, BTreeMap<String, String>)>,
}

pub(super) fn capture_initial_env(cfg: &AgentSessionConfig) -> Vec<(SmallBytes, SmallBytes)> {
    let mut pairs = Vec::new();
    if !cfg.clear_env {
        visit_os_environ(|k, v| {
            if !k.is_empty() {
                pairs.push((SmallBytes::from_slice(k), SmallBytes::from_slice(v)));
            }
        });
    }
    for (key, val) in &cfg.env_overrides {
        if let Some(slot) = pairs.iter_mut().find(|(k, _)| k == key) {
            slot.1 = val.clone();
        } else {
            pairs.push((key.clone(), val.clone()));
        }
    }
    pairs
}

/// Builds a clean, non-interactive, no-RC [`ShellSession`] configured for host execution.
///
/// # Errors
///
/// Returns an error message when `cwd` does not exist or cannot be entered.
pub fn build_agent_session(
    cfg: &AgentSessionConfig,
    env_pairs: &[(SmallBytes, SmallBytes)],
    initial_cwd: Option<&str>,
) -> Result<(ShellSession<UnixWorld>, String), String> {
    let mut world = UnixWorld::new();
    if let Some(dir) = initial_cwd.or(cfg.cwd.as_deref()) {
        let nfb =
            NulFreeBytes::new(dir.as_bytes()).map_err(|_| "cwd contains NUL byte".to_owned())?;
        world
            .chdir(&nfb)
            .map_err(|e| format!("cannot enter cwd '{dir}': {}", e.reason()))?;
    }
    let resolved_cwd = current_cwd(&world);
    let mut session = ShellSession::from_env_pairs(world, cfg.dialect, false, env_pairs);
    session.vm.allow_exec_replace = false;
    session.set_jit_enabled(cfg.jit_enabled && !crate::invocation::env_disables_jit());
    session.set_disk_cache_enabled(false);
    session.set_raw_argv0(SmallBytes::from(cfg.dialect_label.as_str()));
    session.set_invocation_args(SmallBytes::from(cfg.dialect_label.as_str()), Vec::new());
    let pwd_sym = session.state.intern(b"PWD");
    let opts = session.state.core.options;
    let _ = session.state.core.scopes.set_var(
        pwd_sym,
        Value::Scalar(SmallBytes::from(resolved_cwd.as_str())),
        AssignScope::Export,
        &opts,
    );
    session.state.core.exec_policy = cfg.policy.is_active().then(|| Arc::new(cfg.policy.clone()));
    Ok((session, resolved_cwd))
}

pub(super) fn current_cwd(world: &UnixWorld) -> String {
    world
        .getcwd()
        .map(|b| String::from_utf8_lossy(b.as_bytes()).into_owned())
        .unwrap_or_default()
}

pub(super) fn snapshot_exported_env(session: &ShellSession<UnixWorld>) -> BTreeMap<String, String> {
    let raw = session
        .state
        .core
        .scopes
        .export_env_pairs(&session.state.core.interner);
    let mut map = BTreeMap::new();
    for entry in raw {
        let bytes = entry.as_bytes();
        if let Some(eq) = bytes.iter().position(|&b| b == b'=') {
            let key = &bytes[..eq];
            if key == b"_" {
                continue;
            }
            let val = &bytes[eq + 1..];
            map.insert(
                String::from_utf8_lossy(key).into_owned(),
                String::from_utf8_lossy(val).into_owned(),
            );
        }
    }
    map
}

fn diff_env(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut changed = BTreeMap::new();
    for (k, v) in after {
        if before.get(k) != Some(v) {
            changed.insert(k.clone(), v.clone());
        }
    }
    let mut unset = Vec::new();
    for k in before.keys() {
        if !after.contains_key(k) {
            unset.push(k.clone());
        }
    }
    (changed, unset)
}

pub(super) fn dup_saved_fd(world: &mut UnixWorld, fd: Fd) -> Result<Fd, String> {
    let min_fd = Fd::new(HIGH_FD_MIN).map_err(|_| "invalid high fd".to_owned())?;
    world
        .dup_high_cloexec(fd, min_fd)
        .map_err(|e| format!("failed to save fd {}: {}", fd.as_raw(), e.reason()))
}

pub(super) fn write_all_raw(world: &mut UnixWorld, fd: Fd, mut bytes: &[u8]) -> Result<(), String> {
    while !bytes.is_empty() {
        match world.write_fd(fd, bytes) {
            Ok(0) => return Err("short write to descriptor".to_owned()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(format!("write failed: {}", e.reason())),
        }
    }
    Ok(())
}

fn close_fds(world: &mut UnixWorld, fds: &[Fd]) {
    for &fd in fds {
        let _ = world.close_fd(fd);
    }
}

fn outcome_error(
    started: Instant,
    cwd_before: String,
    exit_code: i32,
    policy_denied: Option<String>,
    error: String,
) -> ExecOutcome {
    ExecOutcome {
        ok: false,
        exit_code,
        exit_requested: false,
        stdout: String::new(),
        stderr: String::new(),
        stdout_bytes: 0,
        stderr_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        cwd_before: cwd_before.clone(),
        cwd: cwd_before,
        env_changed: BTreeMap::new(),
        env_unset: Vec::new(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        timed_out: false,
        spawned: Vec::new(),
        policy_denied,
        error: Some(error),
    }
}

const SIG_ALRM: Signal = match Signal::from_name(b"ALRM") {
    Some(s) => s,
    None => Signal(14),
};

fn disarm_alarm(session: &mut ShellSession<UnixWorld>) -> bool {
    let mask = SignalSet::from_raw(1u64 << (SIG_ALRM.0 as u32));
    session.world.set_alarm_ms(0);
    let _ = session.world.take_pending_signals_masked(mask);
    let _ = session
        .world
        .set_signal_disposition(SIG_ALRM, SigDisp::Default);
    session.state.core.deadline_ns = None;
    std::mem::replace(&mut session.state.core.timed_out, false)
}

/// Executes `command` inside `session` with deadlock-free stdout/stderr capture.
pub fn exec_in_session(
    session: &mut ShellSession<UnixWorld>,
    command: &str,
    dialect_label: &str,
    policy: &ExecPolicy,
    stdin_override: Option<&str>,
    max_output: usize,
) -> ExecOutcome {
    exec_turn_in_session(
        session,
        command,
        dialect_label,
        policy,
        TurnOptions {
            stdin: stdin_override,
            max_output,
            timeout_ms: 0,
            truncate: TruncateMode::Head,
            reuse_fds: None,
            env_cache: None,
        },
    )
}

pub(super) fn exec_turn_in_session(
    session: &mut ShellSession<UnixWorld>,
    command: &str,
    dialect_label: &str,
    policy: &ExecPolicy,
    opts: TurnOptions<'_>,
) -> ExecOutcome {
    let started = Instant::now();
    let cwd_before = current_cwd(&session.world);

    let static_policy = ExecPolicy {
        no_external: false,
        no_write_redir: policy.no_write_redir,
        no_network: policy.no_network,
        allow_cmds: Vec::new(),
        deny_cmds: policy.deny_cmds.clone(),
        allow_write_dirs: Vec::new(),
    };
    if static_policy.is_active() {
        let report = inspect_source(
            command.as_bytes(),
            session.state.core.options.dialect,
            dialect_label,
            &static_policy,
        );
        if report.ok
            && let Some(reason) = report.policy.violations.into_iter().next()
        {
            let err = format!("policy denied: {reason}");
            return outcome_error(started, cwd_before, 126, Some(reason), err);
        }
    }

    let before_epoch = session.state.core.scopes.export_epoch();
    let mut env_cache = opts.env_cache;
    let env_before = match env_cache.as_mut() {
        Some((cached_epoch, cached_map)) if *cached_epoch == Some(before_epoch) => {
            std::mem::take(cached_map)
        }
        Some((cached_epoch, cached_map)) => {
            let snap = snapshot_exported_env(session);
            *cached_epoch = Some(before_epoch);
            cached_map.clear();
            snap
        }
        None => snapshot_exported_env(session),
    };

    session.state.core.last_policy_denied = None;
    session.state.core.audit_spawned = Some(Vec::new());
    session.state.core.timed_out = false;
    session.exit_requested = false;

    let reused = opts.reuse_fds.is_some();
    let devnull_fd = opts.reuse_fds.map(|(_, _, dn)| dn);

    struct CaptureFds {
        saved_out: Fd,
        saved_err: Fd,
        cap_out: Fd,
        cap_err: Fd,
        stdin_pair: Option<(Fd, Fd, bool)>,
    }

    let setup = (|| -> Result<CaptureFds, String> {
        let saved_out = dup_saved_fd(&mut session.world, Fd::STDOUT)?;
        let saved_err = dup_saved_fd(&mut session.world, Fd::STDERR)
            .inspect_err(|_| close_fds(&mut session.world, &[saved_out]))?;
        let (cap_out, cap_err) = if let Some((co, ce, _)) = opts.reuse_fds {
            reset_capture_fd(&mut session.world, co);
            reset_capture_fd(&mut session.world, ce);
            (co, ce)
        } else {
            let co = open_anon_capture_fd(&mut session.world)
                .inspect_err(|_| close_fds(&mut session.world, &[saved_out, saved_err]))?;
            let ce = open_anon_capture_fd(&mut session.world)
                .inspect_err(|_| close_fds(&mut session.world, &[saved_out, saved_err, co]))?;
            (co, ce)
        };
        let stdin_pair = if let Some(data) = opts.stdin {
            let saved_in = dup_saved_fd(&mut session.world, Fd::STDIN).inspect_err(|_| {
                let mut to_close = vec![saved_out, saved_err];
                if !reused {
                    to_close.extend([cap_out, cap_err]);
                }
                close_fds(&mut session.world, &to_close);
            })?;
            let (cap_in, close_in) = open_stdin_source(&mut session.world, data, devnull_fd)
                .inspect_err(|_| {
                    let mut to_close = vec![saved_out, saved_err, saved_in];
                    if !reused {
                        to_close.extend([cap_out, cap_err]);
                    }
                    close_fds(&mut session.world, &to_close);
                })?;
            Some((saved_in, cap_in, close_in))
        } else {
            None
        };
        Ok(CaptureFds {
            saved_out,
            saved_err,
            cap_out,
            cap_err,
            stdin_pair,
        })
    })();

    let CaptureFds {
        saved_out,
        saved_err,
        cap_out,
        cap_err,
        stdin_pair,
    } = match setup {
        Ok(fds) => fds,
        Err(msg) => {
            session.state.core.audit_spawned = None;
            if let Some((cached_epoch, cached_map)) = env_cache {
                *cached_epoch = Some(before_epoch);
                *cached_map = env_before;
            }
            return outcome_error(started, cwd_before, 1, None, msg);
        }
    };

    let _ = session.world.dup2(cap_out, Fd::STDOUT);
    let _ = session.world.dup2(cap_err, Fd::STDERR);
    if let Some((_, cap_in, _)) = stdin_pair {
        let _ = session.world.dup2(cap_in, Fd::STDIN);
    }

    if opts.timeout_ms > 0 {
        let now_ns = i64::try_from(monotonic_to_ns(session.world.monotonic_now())).unwrap_or(0);
        let delta_ns = i64::try_from(opts.timeout_ms.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
        session.state.core.deadline_ns = Some(now_ns.saturating_add(delta_ns));
        let _ = session
            .world
            .set_signal_disposition(SIG_ALRM, SigDisp::Catch);
        session.world.set_alarm_ms(opts.timeout_ms);
    }

    let _ = session.eval_command_string(command.as_bytes());
    let timed_out = disarm_alarm(session);
    let exit_requested = session.exit_requested;
    session.exit_requested = false;
    let spawned = session.state.core.audit_spawned.take().unwrap_or_default();
    let exit_code = if timed_out {
        124
    } else {
        session.state.core.last_status.code()
    };

    let _ = session.world.dup2(saved_out, Fd::STDOUT);
    let _ = session.world.dup2(saved_err, Fd::STDERR);
    close_fds(&mut session.world, &[saved_out, saved_err]);
    if let Some((saved_in, cap_in, close_in)) = stdin_pair {
        let _ = session.world.dup2(saved_in, Fd::STDIN);
        let _ = session.world.close_fd(saved_in);
        if close_in {
            let _ = session.world.close_fd(cap_in);
        }
    }

    let out_cap = read_captured_fd(&mut session.world, cap_out, opts.max_output, opts.truncate);
    let err_cap = read_captured_fd(&mut session.world, cap_err, opts.max_output, opts.truncate);
    if !reused {
        close_fds(&mut session.world, &[cap_out, cap_err]);
    }

    let cwd = current_cwd(&session.world);
    let after_epoch = session.state.core.scopes.export_epoch();
    let (env_changed, env_unset) = if after_epoch == before_epoch {
        if let Some((cached_epoch, cached_map)) = env_cache {
            *cached_epoch = Some(before_epoch);
            *cached_map = env_before;
        }
        (BTreeMap::new(), Vec::new())
    } else {
        let env_after = snapshot_exported_env(session);
        let diff = diff_env(&env_before, &env_after);
        if let Some((cached_epoch, cached_map)) = env_cache {
            *cached_epoch = Some(after_epoch);
            *cached_map = env_after;
        }
        diff
    };

    let policy_denied = session.state.core.last_policy_denied.take();
    let (ok, error) = if timed_out {
        (
            false,
            Some(format!("command timed out after {}ms", opts.timeout_ms)),
        )
    } else if let Some(ref reason) = policy_denied {
        (false, Some(format!("policy denied: {reason}")))
    } else {
        (true, None)
    };

    ExecOutcome {
        ok,
        exit_code,
        exit_requested,
        stdout: out_cap.text,
        stderr: err_cap.text,
        stdout_bytes: out_cap.total_bytes,
        stderr_bytes: err_cap.total_bytes,
        stdout_truncated: out_cap.truncated,
        stderr_truncated: err_cap.truncated,
        cwd_before,
        cwd,
        env_changed,
        env_unset,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        timed_out,
        spawned,
        policy_denied,
        error,
    }
}

/// Runs the one-shot `osh exec` command and returns the process exit code.
#[must_use]
pub fn run_exec_cli(cfg: &AgentSessionConfig, command: &str) -> i32 {
    let env_pairs = capture_initial_env(cfg);
    let (mut session, _) = match build_agent_session(cfg, &env_pairs, None) {
        Ok(pair) => pair,
        Err(msg) => {
            let mut world = UnixWorld::new();
            let line = format!("osh: {msg}\n");
            let _ = write_all_raw(&mut world, Fd::STDERR, line.as_bytes());
            return 2;
        }
    };
    let outcome = exec_turn_in_session(
        &mut session,
        command,
        &cfg.dialect_label,
        &cfg.policy,
        TurnOptions {
            stdin: None,
            max_output: cfg.max_output,
            timeout_ms: cfg.timeout_ms,
            truncate: cfg.truncate,
            reuse_fds: None,
            env_cache: None,
        },
    );
    let mut line = outcome.to_exec_json(&cfg.dialect_label);
    line.push('\n');
    let _ = write_all_raw(&mut session.world, Fd::STDOUT, line.as_bytes());
    0
}
