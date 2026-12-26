//! Sandboxed execution engine (`osh exec`) and persistent NDJSON server (`osh agent`).

mod server;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use osh_core::{DialectId, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ExecPolicy, Value};
use osh_sys::{FdIo, FsOps, OpenFlags, SeekWhence, UnixWorld, visit_os_environ};

pub use self::server::run_agent_server;
use crate::agent_inspect::inspect_source;
use crate::agent_json::JsonWriter;
use crate::session::ShellSession;

/// Default per-stream capture ceiling (1 MiB).
pub const DEFAULT_MAX_OUTPUT: usize = 1024 * 1024;

const HIGH_FD_MIN: i32 = 10;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Session configuration shared by `osh exec` and `osh agent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionConfig {
    pub dialect: DialectId,
    pub dialect_label: String,
    pub cwd: Option<String>,
    pub max_output: usize,
    pub jit_enabled: bool,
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
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub cwd_before: String,
    pub cwd: String,
    pub env_changed: BTreeMap<String, String>,
    pub env_unset: Vec<String>,
    pub duration_ms: u64,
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

pub(super) fn capture_process_env() -> Vec<(SmallBytes, SmallBytes)> {
    let mut pairs = Vec::new();
    visit_os_environ(|k, v| {
        if !k.is_empty() {
            pairs.push((SmallBytes::from_slice(k), SmallBytes::from_slice(v)));
        }
    });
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

fn lift_high_cloexec(world: &mut UnixWorld, fd: Fd) -> Result<Fd, String> {
    let min_fd = Fd::new(HIGH_FD_MIN).map_err(|_| "invalid high fd".to_owned())?;
    if fd.as_raw() >= HIGH_FD_MIN {
        let _ = world.set_cloexec(fd, true);
        return Ok(fd);
    }
    let lifted = world
        .dup_high_cloexec(fd, min_fd)
        .map_err(|e| format!("dup_high_cloexec failed: {}", e.reason()))?;
    let _ = world.close_fd(fd);
    Ok(lifted)
}

pub(super) fn dup_saved_fd(world: &mut UnixWorld, fd: Fd) -> Result<Fd, String> {
    let min_fd = Fd::new(HIGH_FD_MIN).map_err(|_| "invalid high fd".to_owned())?;
    world
        .dup_high_cloexec(fd, min_fd)
        .map_err(|e| format!("failed to save fd {}: {}", fd.as_raw(), e.reason()))
}

fn open_anon_temp(world: &mut UnixWorld) -> Result<Fd, String> {
    let base = std::env::var_os("TMPDIR")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    let pid = std::process::id();
    let flags = OpenFlags {
        read: true,
        write: true,
        create: true,
        trunc: false,
        append: false,
        excl: true,
        cloexec: true,
        nonblock: false,
    };
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = base.join(format!("osh-agent-{pid}-{nanos}-{seq}"));
        let path_str = path.to_string_lossy();
        let Ok(nfb) = NulFreeBytes::new(path_str.as_bytes()) else {
            return Err("TMPDIR contains NUL byte".to_owned());
        };
        match world.open_fd(&nfb, flags, 0o600) {
            Ok(raw_fd) => {
                let _ = world.unlink_path(&nfb);
                return lift_high_cloexec(world, raw_fd);
            }
            Err(e) if e.to_io_error().kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create capture temp file: {}",
                    e.reason()
                ));
            }
        }
    }
    Err("failed to allocate unique capture temp file".to_owned())
}

fn open_stdin_source(world: &mut UnixWorld, data: &str) -> Result<Fd, String> {
    if data.is_empty() {
        let nfb = NulFreeBytes::new(b"/dev/null").map_err(|_| "invalid path".to_owned())?;
        let raw = world
            .open_fd(&nfb, OpenFlags::READ_ONLY, 0)
            .map_err(|e| format!("failed to open /dev/null: {}", e.reason()))?;
        return lift_high_cloexec(world, raw);
    }
    let fd = open_anon_temp(world)?;
    write_all_raw(world, fd, data.as_bytes())?;
    world
        .seek_fd(fd, 0, SeekWhence::Start)
        .map_err(|e| format!("failed to rewind stdin buffer: {}", e.reason()))?;
    Ok(fd)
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

fn read_captured_fd(world: &mut UnixWorld, fd: Fd, max_output: usize) -> (String, bool) {
    let _ = world.seek_fd(fd, 0, SeekWhence::Start);
    let limit = max_output.saturating_add(1);
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    while out.len() < limit {
        let want = (limit - out.len()).min(buf.len());
        match world.read_fd(fd, &mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    let truncated = out.len() > max_output;
    if truncated {
        out.truncate(max_output);
    }
    (String::from_utf8_lossy(&out).into_owned(), truncated)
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
        stdout_truncated: false,
        stderr_truncated: false,
        cwd_before: cwd_before.clone(),
        cwd: cwd_before,
        env_changed: BTreeMap::new(),
        env_unset: Vec::new(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        policy_denied,
        error: Some(error),
    }
}

/// Executes `command` inside `session` with deadlock-free temp-file stdout/stderr capture.
pub fn exec_in_session(
    session: &mut ShellSession<UnixWorld>,
    command: &str,
    dialect_label: &str,
    policy: &ExecPolicy,
    stdin_override: Option<&str>,
    max_output: usize,
) -> ExecOutcome {
    let started = Instant::now();
    let cwd_before = current_cwd(&session.world);

    let static_policy = ExecPolicy {
        no_external: false,
        no_write_redir: policy.no_write_redir,
        no_network: policy.no_network,
        allow_cmds: Vec::new(),
        deny_cmds: policy.deny_cmds.clone(),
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

    let env_before = snapshot_exported_env(session);
    session.state.core.last_policy_denied = None;
    session.exit_requested = false;

    struct CaptureFds {
        saved_out: Fd,
        saved_err: Fd,
        cap_out: Fd,
        cap_err: Fd,
        stdin_pair: Option<(Fd, Fd)>,
    }

    let setup = (|| -> Result<CaptureFds, String> {
        let saved_out = dup_saved_fd(&mut session.world, Fd::STDOUT)?;
        let saved_err = dup_saved_fd(&mut session.world, Fd::STDERR)
            .inspect_err(|_| close_fds(&mut session.world, &[saved_out]))?;
        let cap_out = open_anon_temp(&mut session.world)
            .inspect_err(|_| close_fds(&mut session.world, &[saved_out, saved_err]))?;
        let cap_err = open_anon_temp(&mut session.world)
            .inspect_err(|_| close_fds(&mut session.world, &[saved_out, saved_err, cap_out]))?;
        let stdin_pair = if let Some(data) = stdin_override {
            let saved_in = dup_saved_fd(&mut session.world, Fd::STDIN).inspect_err(|_| {
                close_fds(
                    &mut session.world,
                    &[saved_out, saved_err, cap_out, cap_err],
                );
            })?;
            let cap_in = open_stdin_source(&mut session.world, data).inspect_err(|_| {
                close_fds(
                    &mut session.world,
                    &[saved_out, saved_err, cap_out, cap_err, saved_in],
                );
            })?;
            Some((saved_in, cap_in))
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
        Err(msg) => return outcome_error(started, cwd_before, 1, None, msg),
    };

    let _ = session.world.dup2(cap_out, Fd::STDOUT);
    let _ = session.world.dup2(cap_err, Fd::STDERR);
    if let Some((_, cap_in)) = stdin_pair {
        let _ = session.world.dup2(cap_in, Fd::STDIN);
    }

    let _ = session.eval_command_string(command.as_bytes());
    let exit_requested = session.exit_requested;
    session.exit_requested = false;
    let exit_code = session.state.core.last_status.code();

    let _ = session.world.dup2(saved_out, Fd::STDOUT);
    let _ = session.world.dup2(saved_err, Fd::STDERR);
    close_fds(&mut session.world, &[saved_out, saved_err]);
    if let Some((saved_in, cap_in)) = stdin_pair {
        let _ = session.world.dup2(saved_in, Fd::STDIN);
        close_fds(&mut session.world, &[saved_in, cap_in]);
    }

    let (stdout, stdout_truncated) = read_captured_fd(&mut session.world, cap_out, max_output);
    let (stderr, stderr_truncated) = read_captured_fd(&mut session.world, cap_err, max_output);
    close_fds(&mut session.world, &[cap_out, cap_err]);

    let cwd = current_cwd(&session.world);
    let env_after = snapshot_exported_env(session);
    let (env_changed, env_unset) = diff_env(&env_before, &env_after);
    let policy_denied = session.state.core.last_policy_denied.take();
    let error = policy_denied
        .as_ref()
        .map(|reason| format!("policy denied: {reason}"));
    let ok = policy_denied.is_none();

    ExecOutcome {
        ok,
        exit_code,
        exit_requested,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        cwd_before,
        cwd,
        env_changed,
        env_unset,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        policy_denied,
        error,
    }
}

/// Runs the one-shot `osh exec` command and returns the process exit code.
#[must_use]
pub fn run_exec_cli(cfg: &AgentSessionConfig, command: &str) -> i32 {
    let env_pairs = capture_process_env();
    let (mut session, _) = match build_agent_session(cfg, &env_pairs, None) {
        Ok(pair) => pair,
        Err(msg) => {
            let mut world = UnixWorld::new();
            let line = format!("osh: {msg}\n");
            let _ = write_all_raw(&mut world, Fd::STDERR, line.as_bytes());
            return 2;
        }
    };
    let outcome = exec_in_session(
        &mut session,
        command,
        &cfg.dialect_label,
        &cfg.policy,
        None,
        cfg.max_output,
    );
    let mut line = outcome.to_exec_json(&cfg.dialect_label);
    line.push('\n');
    let _ = write_all_raw(&mut session.world, Fd::STDOUT, line.as_bytes());
    0
}
