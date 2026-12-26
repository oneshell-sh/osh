//! Persistent stateful NDJSON protocol server (`osh agent`).

use std::collections::BTreeMap;

use osh_core::{DialectId, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, VarFlags, VarSlot};
use osh_sys::{FdIo, FsOps, HostInfo, UnixWorld};

use super::capture::{TruncateMode, open_anon_capture_fd, open_devnull_high};
use super::proto::{ProtoLineReader, StaticPolicyCache, build_static_policy};
use super::{
    AgentSessionConfig, TurnOptions, build_agent_session, capture_initial_env, current_cwd,
    dup_saved_fd, exec_turn_in_session, resolve_cwd, snapshot_exported_env, write_all_raw,
};
use crate::agent_inspect::inspect_source;
use crate::agent_json::{JsonValue, JsonWriter, parse_json};
use crate::session::ShellSession;

const MAX_SNAPSHOTS: usize = 16;
const WRITER_INIT_CAP: usize = 4096;
const WRITER_MAX_CAP: usize = 65_536;

fn flush_writer(world: &mut UnixWorld, proto_out: Fd, writer: &mut JsonWriter) {
    writer.push_newline();
    let _ = write_all_raw(world, proto_out, writer.as_bytes());
    if writer.out.capacity() > WRITER_MAX_CAP {
        writer.out = String::with_capacity(WRITER_INIT_CAP);
    } else {
        writer.clear();
    }
}

fn write_proto_error(
    world: &mut UnixWorld,
    proto_out: Fd,
    writer: &mut JsonWriter,
    id: &JsonValue,
    msg: &str,
) {
    writer.clear();
    writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
    writer.write_value(id);
    writer.raw(",\"op\":\"error\",\"ok\":false,\"error\":");
    writer.write_str(msg);
    writer.raw("}");
    flush_writer(world, proto_out, writer);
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

fn restore_saved_cwd(
    session: &mut ShellSession<UnixWorld>,
    prev: &str,
    cwd_cache: &mut (u64, String),
) {
    if let Ok(nfb) = NulFreeBytes::new(prev.as_bytes())
        && session.world.chdir(&nfb).is_ok()
    {
        set_shell_pwd(session, prev);
        cwd_cache.0 = session.world.cwd_epoch();
        cwd_cache.1 = prev.to_owned();
    }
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

    fn bind_stdio(&self, world: &mut UnixWorld) {
        let _ = world.dup2(self.devnull, Fd::STDIN);
        let _ = world.dup2(self.cap_out, Fd::STDOUT);
        let _ = world.dup2(self.cap_err, Fd::STDERR);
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

fn run_agent_server_inner(cfg: &AgentSessionConfig, fast_exit: bool) -> i32 {
    let env_pairs = capture_initial_env(cfg);
    let (mut session, initial_cwd) = match build_agent_session(cfg, &env_pairs, None) {
        Ok(pair) => pair,
        Err(msg) => return startup_err(&msg),
    };
    let fds = match PersistentFds::open(&mut session.world) {
        Ok(f) => f,
        Err(msg) => return startup_err(&msg),
    };
    fds.bind_stdio(&mut session.world);

    let static_policy = build_static_policy(&cfg.policy);
    let mut static_policy_cache = StaticPolicyCache::new();
    let mut cwd_cache = (session.world.cwd_epoch(), initial_cwd.clone());
    let mut snapshots: BTreeMap<String, (ShellState, String)> = BTreeMap::new();
    let mut reader = ProtoLineReader::new(fds.proto_in);
    let mut writer = JsonWriter::with_capacity(WRITER_INIT_CAP);

    while let Some(raw_line) = reader.read_line(&mut session.world) {
        let trimmed = match std::str::from_utf8(raw_line) {
            Ok(s) => s.trim(),
            Err(_) => {
                write_proto_error(
                    &mut session.world,
                    fds.proto_out,
                    &mut writer,
                    &JsonValue::Null,
                    "invalid UTF-8 in request line",
                );
                continue;
            }
        };
        if trimmed.is_empty() {
            continue;
        }
        let req = match parse_json(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_proto_error(
                    &mut session.world,
                    fds.proto_out,
                    &mut writer,
                    &JsonValue::Null,
                    &err,
                );
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(JsonValue::Null);
        let Some(op) = req.get("op").and_then(JsonValue::as_str) else {
            write_proto_error(
                &mut session.world,
                fds.proto_out,
                &mut writer,
                &id,
                "missing or non-string 'op'",
            );
            continue;
        };

        match op {
            "hello" | "ping" => {
                let cwd = resolve_cwd(&session.world, Some(&mut cwd_cache));
                let pid = session.world.pid().0;
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":");
                writer.write_str(op);
                writer.raw(",\"ok\":true,\"engine\":\"osh-rust\",\"version\":");
                writer.write_str(env!("CARGO_PKG_VERSION"));
                writer.raw(",\"dialect\":");
                writer.write_str(&cfg.dialect_label);
                writer.raw(",\"cwd\":");
                writer.write_str(&cwd);
                writer.raw(",\"pid\":");
                writer.write_i64(i64::from(pid));
                writer.raw(",\"capabilities\":[\"inspect\",\"exec\",\"state\",\"reset\",\"close\",\"policy\",\"stdin\",\"timeout\",\"truncate\",\"snapshot\",\"audit\"]}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
            }
            "inspect" => {
                let Some(command) = req.get("command").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &mut writer,
                        &id,
                        "missing or non-string 'command'",
                    );
                    continue;
                };
                let (dialect, label) = match req.get("dialect").and_then(JsonValue::as_str) {
                    Some(d) => match parse_dialect_override(d, cfg.dialect, &cfg.dialect_label) {
                        Ok(pair) => pair,
                        Err(msg) => {
                            write_proto_error(
                                &mut session.world,
                                fds.proto_out,
                                &mut writer,
                                &id,
                                &msg,
                            );
                            continue;
                        }
                    },
                    None => (cfg.dialect, cfg.dialect_label.clone()),
                };
                let report = inspect_source(command.as_bytes(), dialect, &label, &cfg.policy);
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":\"inspect\",\"ok\":");
                writer.write_bool(report.ok);
                writer.raw(",");
                report.write_fields(&mut writer);
                writer.raw("}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
            }
            "exec" => {
                let Some(command) = req.get("command").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &mut writer,
                        &id,
                        "missing or non-string 'command'",
                    );
                    continue;
                };
                let stdin_data = req
                    .get("stdin")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty());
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
                                &mut writer,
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
                        let prev = resolve_cwd(&session.world, Some(&mut cwd_cache));
                        let nfb = match NulFreeBytes::new(dir.as_bytes()) {
                            Ok(b) => b,
                            Err(_) => {
                                write_proto_error(
                                    &mut session.world,
                                    fds.proto_out,
                                    &mut writer,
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
                                &mut writer,
                                &id,
                                &format!("cannot enter cwd '{dir}': {}", e.reason()),
                            );
                            continue;
                        }
                        let resolved = current_cwd(&session.world);
                        cwd_cache.0 = session.world.cwd_epoch();
                        cwd_cache.1.clone_from(&resolved);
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
                                if let Some(prev) = saved_cwd {
                                    restore_saved_cwd(&mut session, &prev, &mut cwd_cache);
                                }
                                write_proto_error(
                                    &mut session.world,
                                    fds.proto_out,
                                    &mut writer,
                                    &id,
                                    &msg,
                                );
                                continue;
                            }
                        },
                        None => {
                            if let Some(prev) = saved_cwd {
                                restore_saved_cwd(&mut session, &prev, &mut cwd_cache);
                            }
                            write_proto_error(
                                &mut session.world,
                                fds.proto_out,
                                &mut writer,
                                &id,
                                "'env' must be an object",
                            );
                            continue;
                        }
                    },
                    None => None,
                };
                let outcome = exec_turn_in_session(
                    &mut session,
                    command,
                    &cfg.dialect_label,
                    &cfg.policy,
                    TurnOptions {
                        stdin: stdin_data,
                        max_output,
                        timeout_ms,
                        truncate,
                        persistent_stdio: true,
                        reuse_fds: Some((fds.cap_out, fds.cap_err, fds.devnull)),
                        cached_cwd: Some(&mut cwd_cache),
                        static_policy: static_policy.as_ref(),
                        static_policy_cache: Some(&mut static_policy_cache),
                    },
                );
                if let Some(saved) = saved_env {
                    restore_temp_env(&mut session, saved);
                }
                if let Some(prev) = saved_cwd {
                    restore_saved_cwd(&mut session, &prev, &mut cwd_cache);
                }
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":\"exec\",");
                outcome.write_fields(&mut writer, &cfg.dialect_label);
                writer.raw("}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
            }
            "state" => {
                let include_env = req
                    .get("include_env")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let cwd = resolve_cwd(&session.world, Some(&mut cwd_cache));
                let exit_code = session.state.core.last_status.code();
                let env_map = snapshot_exported_env(&session);
                let funcs = sorted_function_names(&session);
                let aliases = sorted_alias_names(&session);
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":\"state\",\"ok\":true,\"dialect\":");
                writer.write_str(&cfg.dialect_label);
                writer.raw(",\"cwd\":");
                writer.write_str(&cwd);
                writer.raw(",\"exit_code\":");
                writer.write_i64(i64::from(exit_code));
                writer.raw(",\"exported_env_count\":");
                writer.write_u64(u64::try_from(env_map.len()).unwrap_or(u64::MAX));
                writer.raw(",\"functions\":");
                writer.write_str_array(&funcs);
                writer.raw(",\"aliases\":");
                writer.write_str_array(&aliases);
                writer.raw(",\"env\":");
                if include_env {
                    writer.write_kv_map(&env_map);
                } else {
                    writer.write_null();
                }
                writer.raw("}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
            }
            "snapshot" => {
                let Some(name) = req.get("name").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &mut writer,
                        &id,
                        "missing or non-string 'name'",
                    );
                    continue;
                };
                if !snapshots.contains_key(name) && snapshots.len() >= MAX_SNAPSHOTS {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &mut writer,
                        &id,
                        "snapshot limit reached (max 16)",
                    );
                    continue;
                }
                let cwd = resolve_cwd(&session.world, Some(&mut cwd_cache));
                snapshots.insert(name.to_owned(), (session.state.clone(), cwd.clone()));
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":\"snapshot\",\"ok\":true,\"name\":");
                writer.write_str(name);
                writer.raw(",\"cwd\":");
                writer.write_str(&cwd);
                writer.raw(",\"snapshot_count\":");
                writer.write_u64(u64::try_from(snapshots.len()).unwrap_or(u64::MAX));
                writer.raw("}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
            }
            "restore" => {
                let Some(name) = req.get("name").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &mut writer,
                        &id,
                        "missing or non-string 'name'",
                    );
                    continue;
                };
                let Some((saved_state, saved_cwd)) = snapshots.get(name) else {
                    write_proto_error(
                        &mut session.world,
                        fds.proto_out,
                        &mut writer,
                        &id,
                        &format!("unknown snapshot: {name}"),
                    );
                    continue;
                };
                if *saved_cwd != cwd_cache.1 {
                    let nfb = match NulFreeBytes::new(saved_cwd.as_bytes()) {
                        Ok(b) => b,
                        Err(_) => {
                            write_proto_error(
                                &mut session.world,
                                fds.proto_out,
                                &mut writer,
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
                            &mut writer,
                            &id,
                            &format!("cannot restore cwd '{saved_cwd}': {}", e.reason()),
                        );
                        continue;
                    }
                    cwd_cache.0 = session.world.cwd_epoch();
                    cwd_cache.1.clone_from(saved_cwd);
                }
                session.state = saved_state.clone();
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":\"restore\",\"ok\":true,\"name\":");
                writer.write_str(name);
                writer.raw(",\"cwd\":");
                writer.write_str(saved_cwd);
                writer.raw("}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
            }
            "snapshots" => {
                let names: Vec<String> = snapshots.keys().cloned().collect();
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":\"snapshots\",\"ok\":true,\"snapshots\":");
                writer.write_str_array(&names);
                writer.raw("}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
            }
            "reset" => match build_agent_session(cfg, &env_pairs, Some(&initial_cwd)) {
                Ok((new_session, cwd)) => {
                    session = new_session;
                    cwd_cache = (session.world.cwd_epoch(), cwd.clone());
                    snapshots.clear();
                    writer.clear();
                    writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                    writer.write_value(&id);
                    writer.raw(",\"op\":\"reset\",\"ok\":true,\"dialect\":");
                    writer.write_str(&cfg.dialect_label);
                    writer.raw(",\"cwd\":");
                    writer.write_str(&cwd);
                    writer.raw("}");
                    flush_writer(&mut session.world, fds.proto_out, &mut writer);
                }
                Err(msg) => {
                    write_proto_error(&mut session.world, fds.proto_out, &mut writer, &id, &msg);
                }
            },
            "close" => {
                writer.clear();
                writer.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                writer.write_value(&id);
                writer.raw(",\"op\":\"close\",\"ok\":true}");
                flush_writer(&mut session.world, fds.proto_out, &mut writer);
                break;
            }
            other => {
                write_proto_error(
                    &mut session.world,
                    fds.proto_out,
                    &mut writer,
                    &id,
                    &format!("unknown op: {other}"),
                );
            }
        }
    }

    if fast_exit {
        std::mem::forget(session);
        std::process::exit(0);
    }
    fds.close(&mut session.world);
    0
}

/// Runs the persistent stateful NDJSON protocol server (`osh agent`).
#[must_use]
pub fn run_agent_server(cfg: &AgentSessionConfig) -> i32 {
    run_agent_server_inner(cfg, false)
}

/// Runs the persistent stateful NDJSON protocol server and exits without recursive teardown.
pub fn run_agent_server_and_exit(cfg: &AgentSessionConfig) -> ! {
    let code = run_agent_server_inner(cfg, true);
    std::process::exit(code);
}
