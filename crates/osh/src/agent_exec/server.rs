//! Persistent stateful NDJSON protocol server (`osh agent`).

use std::collections::BTreeMap;

use osh_core::{DialectId, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, VarFlags, VarSlot};
use osh_sys::{FdIo, FsOps, HostInfo, UnixWorld};

use super::capture::{TruncateMode, open_anon_capture_fd, open_devnull_high};
use super::{
    AgentSessionConfig, TurnOptions, build_agent_session, capture_initial_env, current_cwd,
    dup_saved_fd, exec_turn_in_session, snapshot_exported_env, write_all_raw,
};
use crate::agent_inspect::inspect_source;
use crate::agent_json::{JsonValue, JsonWriter, parse_json};
use crate::session::ShellSession;

const MAX_SNAPSHOTS: usize = 16;

struct ProtoLineReader {
    fd: Fd,
    buf: Vec<u8>,
}

impl ProtoLineReader {
    fn new(fd: Fd) -> Self {
        Self {
            fd,
            buf: Vec::new(),
        }
    }

    fn read_line(&mut self, world: &mut UnixWorld) -> Option<Vec<u8>> {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Some(line);
            }
            match world.read_fd(self.fd, &mut chunk) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return None;
                    }
                    let mut line = std::mem::take(&mut self.buf);
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Some(line);
                }
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.is_interrupted() => continue,
                Err(_) => return None,
            }
        }
    }
}

fn write_proto_line(world: &mut UnixWorld, proto_out: Fd, mut json: String) {
    json.push('\n');
    let _ = write_all_raw(world, proto_out, json.as_bytes());
}

fn write_proto_error(world: &mut UnixWorld, proto_out: Fd, id: &JsonValue, msg: &str) {
    let mut w = JsonWriter::new();
    w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
    w.write_value(id);
    w.raw(",\"op\":\"error\",\"ok\":false,\"error\":");
    w.write_str(msg);
    w.raw("}");
    write_proto_line(world, proto_out, w.finish());
}

fn parse_dialect_override(
    label: &str,
    default_dialect: DialectId,
    default_label: &str,
) -> Result<(DialectId, String), String> {
    match label {
        "zsh" => Ok((DialectId::Zsh, "zsh".to_owned())),
        "bash" => Ok((DialectId::Bash, "bash".to_owned())),
        "sh" => Ok((DialectId::Posix, "sh".to_owned())),
        "dash" => Ok((DialectId::Posix, "dash".to_owned())),
        "" => Ok((default_dialect, default_label.to_owned())),
        other => Err(format!("unknown dialect: {other}")),
    }
}

fn sorted_function_names(session: &ShellSession<UnixWorld>) -> Vec<String> {
    let mut names: Vec<String> = session
        .state
        .core
        .functions
        .iter()
        .filter_map(|(&sym, _)| {
            session
                .state
                .core
                .interner
                .try_resolve(sym)
                .map(|b| String::from_utf8_lossy(b).into_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

fn sorted_alias_names(session: &ShellSession<UnixWorld>) -> Vec<String> {
    let aliases = &session.state.core.aliases;
    let mut names: Vec<String> = aliases
        .normal
        .keys()
        .chain(aliases.global.keys())
        .chain(aliases.suffix.keys())
        .filter_map(|&sym| {
            session
                .state
                .core
                .interner
                .try_resolve(sym)
                .map(|b| String::from_utf8_lossy(b).into_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

fn apply_temp_env(
    session: &mut ShellSession<UnixWorld>,
    overrides: &BTreeMap<String, JsonValue>,
) -> Result<Vec<(Symbol, Option<VarSlot>)>, String> {
    let mut saved = Vec::with_capacity(overrides.len());
    let opts = session.state.core.options;
    for (k, v) in overrides {
        let Some(val_str) = v.as_str() else {
            restore_temp_env(session, saved);
            return Err(format!("env override '{k}' must be a string"));
        };
        if k.is_empty() || k.contains('=') {
            restore_temp_env(session, saved);
            return Err(format!("invalid env key '{k}'"));
        }
        let sym = session.state.intern(k.as_bytes());
        let prev = session.state.core.scopes.get(sym).cloned();
        saved.push((sym, prev));
        let _ = session.state.core.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(val_str)),
            AssignScope::Export,
            &opts,
        );
    }
    Ok(saved)
}

fn restore_temp_env(session: &mut ShellSession<UnixWorld>, saved: Vec<(Symbol, Option<VarSlot>)>) {
    let opts = session.state.core.options;
    for (sym, prev) in saved.into_iter().rev() {
        let _ = session.state.core.scopes.unset_var(sym);
        if let Some(slot) = prev
            && let Some(val) = slot.value
        {
            let scope = if slot.flags.contains(VarFlags::EXPORT) {
                AssignScope::Export
            } else {
                AssignScope::Global
            };
            let _ = session.state.core.scopes.set_var(sym, val, scope, &opts);
        }
    }
}

fn set_shell_pwd(session: &mut ShellSession<UnixWorld>, dir: &str) {
    let sym = session.state.intern(b"PWD");
    let opts = session.state.core.options;
    let _ = session.state.core.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(dir)),
        AssignScope::Export,
        &opts,
    );
}

fn startup_err(msg: &str) -> i32 {
    let mut world = UnixWorld::new();
    let line = format!("osh: {msg}\n");
    let _ = write_all_raw(&mut world, Fd::STDERR, line.as_bytes());
    2
}

struct PersistentFds {
    proto_in: Fd,
    proto_out: Fd,
    proto_err: Fd,
    cap_out: Fd,
    cap_err: Fd,
    devnull: Fd,
}

impl PersistentFds {
    fn open(world: &mut UnixWorld) -> Result<Self, String> {
        let proto_in = dup_saved_fd(world, Fd::STDIN)?;
        let proto_out = dup_saved_fd(world, Fd::STDOUT).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
        })?;
        let proto_err = dup_saved_fd(world, Fd::STDERR).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
        })?;
        let cap_out = open_anon_capture_fd(world).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
            let _ = world.close_fd(proto_err);
        })?;
        let cap_err = open_anon_capture_fd(world).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
            let _ = world.close_fd(proto_err);
            let _ = world.close_fd(cap_out);
        })?;
        let devnull = open_devnull_high(world).inspect_err(|_| {
            let _ = world.close_fd(proto_in);
            let _ = world.close_fd(proto_out);
            let _ = world.close_fd(proto_err);
            let _ = world.close_fd(cap_out);
            let _ = world.close_fd(cap_err);
        })?;
        Ok(Self {
            proto_in,
            proto_out,
            proto_err,
            cap_out,
            cap_err,
            devnull,
        })
    }

    fn close(self, world: &mut UnixWorld) {
        for fd in [
            self.cap_out,
            self.cap_err,
            self.devnull,
            self.proto_in,
            self.proto_out,
            self.proto_err,
        ] {
            let _ = world.close_fd(fd);
        }
    }
}

/// Runs the persistent stateful NDJSON protocol server (`osh agent`).
#[must_use]
pub fn run_agent_server(cfg: &AgentSessionConfig) -> i32 {
    let env_pairs = capture_initial_env(cfg);
    let (mut session, initial_cwd) = match build_agent_session(cfg, &env_pairs, None) {
        Ok(pair) => pair,
        Err(msg) => return startup_err(&msg),
    };
    let fds = match PersistentFds::open(&mut session.world) {
        Ok(f) => f,
        Err(msg) => return startup_err(&msg),
    };

    let mut snapshots: BTreeMap<String, (ShellState, String)> = BTreeMap::new();
    let mut env_cache: (Option<u64>, BTreeMap<String, String>) = (None, BTreeMap::new());
    let mut reader = ProtoLineReader::new(fds.proto_in);

    while let Some(raw_line) = reader.read_line(&mut session.world) {
        let line_str = String::from_utf8_lossy(&raw_line);
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req = match parse_json(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_proto_error(&mut session.world, fds.proto_out, &JsonValue::Null, &err);
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(JsonValue::Null);
        let Some(op) = req.get("op").and_then(JsonValue::as_str) else {
            write_proto_error(
                &mut session.world,
                fds.proto_out,
                &id,
                "missing or non-string 'op'",
            );
            continue;
        };

        match op {
            "hello" | "ping" => {
                let cwd = current_cwd(&session.world);
                let pid = session.world.pid().0;
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":");
                w.write_str(op);
                w.raw(",\"ok\":true,\"engine\":\"osh-rust\",\"version\":");
                w.write_str(env!("CARGO_PKG_VERSION"));
                w.raw(",\"dialect\":");
                w.write_str(&cfg.dialect_label);
                w.raw(",\"cwd\":");
                w.write_str(&cwd);
                w.raw(",\"pid\":");
                w.write_i64(i64::from(pid));
                w.raw(",\"capabilities\":[\"inspect\",\"exec\",\"state\",\"reset\",\"close\",\"policy\",\"stdin\",\"timeout\",\"truncate\",\"snapshot\",\"audit\"]}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
            }
            "inspect" => {
                let Some(command) = req.get("command").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &id,
                        "missing or non-string 'command'",
                    );
                    continue;
                };
                let (dialect, label) = match req.get("dialect").and_then(JsonValue::as_str) {
                    Some(d) => match parse_dialect_override(d, cfg.dialect, &cfg.dialect_label) {
                        Ok(pair) => pair,
                        Err(msg) => {
                            write_proto_error(&mut session.world, fds.proto_out, &id, &msg);
                            continue;
                        }
                    },
                    None => (cfg.dialect, cfg.dialect_label.clone()),
                };
                let report = inspect_source(command.as_bytes(), dialect, &label, &cfg.policy);
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"inspect\",\"ok\":");
                w.write_bool(report.ok);
                w.raw(",");
                report.write_fields(&mut w);
                w.raw("}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
            }
            "exec" => {
                let Some(command) = req.get("command").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &id,
                        "missing or non-string 'command'",
                    );
                    continue;
                };
                let stdin_data = req.get("stdin").and_then(JsonValue::as_str).unwrap_or("");
                let max_output = req
                    .get("max_output")
                    .and_then(JsonValue::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(cfg.max_output);
                let timeout_ms = req
                    .get("timeout_ms")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(cfg.timeout_ms);
                let truncate = match req.get("truncate") {
                    Some(v) => match v.as_str().and_then(TruncateMode::parse_str) {
                        Some(mode) => mode,
                        None => {
                            write_proto_error(
                                &mut session.world,
                                fds.proto_out,
                                &id,
                                "invalid truncate mode: expected head, tail, or middle",
                            );
                            continue;
                        }
                    },
                    None => cfg.truncate,
                };
                let saved_cwd = match req.get("cwd").and_then(JsonValue::as_str) {
                    Some(dir) => {
                        let prev = current_cwd(&session.world);
                        let nfb = match NulFreeBytes::new(dir.as_bytes()) {
                            Ok(b) => b,
                            Err(_) => {
                                write_proto_error(
                                    &mut session.world,
                                    fds.proto_out,
                                    &id,
                                    "cwd contains NUL byte",
                                );
                                continue;
                            }
                        };
                        if let Err(e) = session.world.chdir(&nfb) {
                            write_proto_error(
                                &mut session.world,
                                fds.proto_out,
                                &id,
                                &format!("cannot enter cwd '{dir}': {}", e.reason()),
                            );
                            continue;
                        }
                        let resolved = current_cwd(&session.world);
                        set_shell_pwd(&mut session, &resolved);
                        Some(prev)
                    }
                    None => None,
                };
                let saved_env = match req.get("env") {
                    Some(v) => match v.as_object() {
                        Some(obj) => match apply_temp_env(&mut session, obj) {
                            Ok(s) => Some(s),
                            Err(msg) => {
                                if let Some(prev) = saved_cwd
                                    && let Ok(nfb) = NulFreeBytes::new(prev.as_bytes())
                                    && session.world.chdir(&nfb).is_ok()
                                {
                                    set_shell_pwd(&mut session, &prev);
                                }
                                write_proto_error(&mut session.world, fds.proto_out, &id, &msg);
                                continue;
                            }
                        },
                        None => {
                            if let Some(prev) = saved_cwd
                                && let Ok(nfb) = NulFreeBytes::new(prev.as_bytes())
                                && session.world.chdir(&nfb).is_ok()
                            {
                                set_shell_pwd(&mut session, &prev);
                            }
                            write_proto_error(
                                &mut session.world,
                                fds.proto_out,
                                &id,
                                "'env' must be an object",
                            );
                            continue;
                        }
                    },
                    None => None,
                };
                if saved_env.is_some() {
                    env_cache.0 = None;
                }
                let outcome = exec_turn_in_session(
                    &mut session,
                    command,
                    &cfg.dialect_label,
                    &cfg.policy,
                    TurnOptions {
                        stdin: Some(stdin_data),
                        max_output,
                        timeout_ms,
                        truncate,
                        reuse_fds: Some((fds.cap_out, fds.cap_err, fds.devnull)),
                        env_cache: Some(&mut env_cache),
                    },
                );
                if let Some(saved) = saved_env {
                    restore_temp_env(&mut session, saved);
                    env_cache.0 = None;
                }
                if let Some(prev) = saved_cwd
                    && let Ok(nfb) = NulFreeBytes::new(prev.as_bytes())
                    && session.world.chdir(&nfb).is_ok()
                {
                    set_shell_pwd(&mut session, &prev);
                }
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"exec\",");
                outcome.write_fields(&mut w, &cfg.dialect_label);
                w.raw("}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
            }
            "state" => {
                let include_env = req
                    .get("include_env")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let cwd = current_cwd(&session.world);
                let exit_code = session.state.core.last_status.code();
                let env_map = snapshot_exported_env(&session);
                let funcs = sorted_function_names(&session);
                let aliases = sorted_alias_names(&session);
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"state\",\"ok\":true,\"dialect\":");
                w.write_str(&cfg.dialect_label);
                w.raw(",\"cwd\":");
                w.write_str(&cwd);
                w.raw(",\"exit_code\":");
                w.write_i64(i64::from(exit_code));
                w.raw(",\"exported_env_count\":");
                w.write_u64(u64::try_from(env_map.len()).unwrap_or(u64::MAX));
                w.raw(",\"functions\":");
                w.write_str_array(&funcs);
                w.raw(",\"aliases\":");
                w.write_str_array(&aliases);
                w.raw(",\"env\":");
                if include_env {
                    w.write_kv_map(&env_map);
                } else {
                    w.write_null();
                }
                w.raw("}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
            }
            "snapshot" => {
                let Some(name) = req.get("name").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &id,
                        "missing or non-string 'name'",
                    );
                    continue;
                };
                if !snapshots.contains_key(name) && snapshots.len() >= MAX_SNAPSHOTS {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &id,
                        "snapshot limit reached (max 16)",
                    );
                    continue;
                }
                let cwd = current_cwd(&session.world);
                snapshots.insert(name.to_owned(), (session.state.clone(), cwd.clone()));
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"snapshot\",\"ok\":true,\"name\":");
                w.write_str(name);
                w.raw(",\"cwd\":");
                w.write_str(&cwd);
                w.raw(",\"snapshot_count\":");
                w.write_u64(u64::try_from(snapshots.len()).unwrap_or(u64::MAX));
                w.raw("}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
            }
            "restore" => {
                let Some(name) = req.get("name").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &id,
                        "missing or non-string 'name'",
                    );
                    continue;
                };
                let Some((saved_state, saved_cwd)) = snapshots.get(name) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &id,
                        &format!("unknown snapshot: {name}"),
                    );
                    continue;
                };
                let nfb = match NulFreeBytes::new(saved_cwd.as_bytes()) {
                    Ok(b) => b,
                    Err(_) => {
                        write_proto_error(
                            &mut session.world,
                            fds.proto_out,
                            &id,
                            "saved cwd contains NUL byte",
                        );
                        continue;
                    }
                };
                if let Err(e) = session.world.chdir(&nfb) {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &id,
                        &format!("cannot restore cwd '{saved_cwd}': {}", e.reason()),
                    );
                    continue;
                }
                session.state = saved_state.clone();
                env_cache = (None, BTreeMap::new());
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"restore\",\"ok\":true,\"name\":");
                w.write_str(name);
                w.raw(",\"cwd\":");
                w.write_str(saved_cwd);
                w.raw("}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
            }
            "snapshots" => {
                let names: Vec<String> = snapshots.keys().cloned().collect();
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"snapshots\",\"ok\":true,\"snapshots\":");
                w.write_str_array(&names);
                w.raw("}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
            }
            "reset" => match build_agent_session(cfg, &env_pairs, Some(&initial_cwd)) {
                Ok((new_session, cwd)) => {
                    session = new_session;
                    snapshots.clear();
                    env_cache = (None, BTreeMap::new());
                    let mut w = JsonWriter::new();
                    w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                    w.write_value(&id);
                    w.raw(",\"op\":\"reset\",\"ok\":true,\"dialect\":");
                    w.write_str(&cfg.dialect_label);
                    w.raw(",\"cwd\":");
                    w.write_str(&cwd);
                    w.raw("}");
                    write_proto_line(&mut session.world, fds.proto_out, w.finish());
                }
                Err(msg) => {
                    write_proto_error(&mut session.world, fds.proto_out, &id, &msg);
                }
            },
            "close" => {
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"close\",\"ok\":true}");
                write_proto_line(&mut session.world, fds.proto_out, w.finish());
                break;
            }
            other => {
                write_proto_error(
                    &mut session.world,
                    fds.proto_out,
                    &id,
                    &format!("unknown op: {other}"),
                );
            }
        }
    }

    fds.close(&mut session.world);
    0
}
