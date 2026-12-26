//! Persistent stateful NDJSON protocol server (`osh agent`).

use osh_core::{DialectId, Fd};
use osh_sys::{FdIo, HostInfo, UnixWorld};

use super::{
    AgentSessionConfig, build_agent_session, capture_process_env, current_cwd, dup_saved_fd,
    exec_in_session, snapshot_exported_env, write_all_raw,
};
use crate::agent_inspect::inspect_source;
use crate::agent_json::{JsonValue, JsonWriter, parse_json};
use crate::session::ShellSession;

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

/// Runs the persistent stateful NDJSON protocol server (`osh agent`).
#[must_use]
pub fn run_agent_server(cfg: &AgentSessionConfig) -> i32 {
    let env_pairs = capture_process_env();
    let (mut session, initial_cwd) = match build_agent_session(cfg, &env_pairs, None) {
        Ok(pair) => pair,
        Err(msg) => {
            let mut world = UnixWorld::new();
            let line = format!("osh: {msg}\n");
            let _ = write_all_raw(&mut world, Fd::STDERR, line.as_bytes());
            return 2;
        }
    };

    let proto_in = match dup_saved_fd(&mut session.world, Fd::STDIN) {
        Ok(fd) => fd,
        Err(msg) => {
            let line = format!("osh: {msg}\n");
            let _ = write_all_raw(&mut session.world, Fd::STDERR, line.as_bytes());
            return 2;
        }
    };
    let proto_out = match dup_saved_fd(&mut session.world, Fd::STDOUT) {
        Ok(fd) => fd,
        Err(msg) => {
            let _ = session.world.close_fd(proto_in);
            let line = format!("osh: {msg}\n");
            let _ = write_all_raw(&mut session.world, Fd::STDERR, line.as_bytes());
            return 2;
        }
    };
    let proto_err = match dup_saved_fd(&mut session.world, Fd::STDERR) {
        Ok(fd) => fd,
        Err(msg) => {
            let _ = session.world.close_fd(proto_in);
            let _ = session.world.close_fd(proto_out);
            let line = format!("osh: {msg}\n");
            let _ = write_all_raw(&mut session.world, Fd::STDERR, line.as_bytes());
            return 2;
        }
    };

    let mut reader = ProtoLineReader::new(proto_in);
    while let Some(raw_line) = reader.read_line(&mut session.world) {
        let line_str = String::from_utf8_lossy(&raw_line);
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req = match parse_json(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_proto_error(&mut session.world, proto_out, &JsonValue::Null, &err);
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(JsonValue::Null);
        let Some(op) = req.get("op").and_then(JsonValue::as_str) else {
            write_proto_error(
                &mut session.world,
                proto_out,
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
                w.raw(",\"capabilities\":[\"inspect\",\"exec\",\"state\",\"reset\",\"close\",\"policy\",\"stdin\"]}");
                write_proto_line(&mut session.world, proto_out, w.finish());
            }
            "inspect" => {
                let Some(command) = req.get("command").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        proto_out,
                        &id,
                        "missing or non-string 'command'",
                    );
                    continue;
                };
                let (dialect, label) = match req.get("dialect").and_then(JsonValue::as_str) {
                    Some(d) => match parse_dialect_override(d, cfg.dialect, &cfg.dialect_label) {
                        Ok(pair) => pair,
                        Err(msg) => {
                            write_proto_error(&mut session.world, proto_out, &id, &msg);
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
                write_proto_line(&mut session.world, proto_out, w.finish());
            }
            "exec" => {
                let Some(command) = req.get("command").and_then(JsonValue::as_str) else {
                    write_proto_error(
                        &mut session.world,
                        proto_out,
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
                let outcome = exec_in_session(
                    &mut session,
                    command,
                    &cfg.dialect_label,
                    &cfg.policy,
                    Some(stdin_data),
                    max_output,
                );
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"exec\",");
                outcome.write_fields(&mut w, &cfg.dialect_label);
                w.raw("}");
                write_proto_line(&mut session.world, proto_out, w.finish());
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
                write_proto_line(&mut session.world, proto_out, w.finish());
            }
            "reset" => match build_agent_session(cfg, &env_pairs, Some(&initial_cwd)) {
                Ok((new_session, cwd)) => {
                    session = new_session;
                    let mut w = JsonWriter::new();
                    w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                    w.write_value(&id);
                    w.raw(",\"op\":\"reset\",\"ok\":true,\"dialect\":");
                    w.write_str(&cfg.dialect_label);
                    w.raw(",\"cwd\":");
                    w.write_str(&cwd);
                    w.raw("}");
                    write_proto_line(&mut session.world, proto_out, w.finish());
                }
                Err(msg) => {
                    write_proto_error(&mut session.world, proto_out, &id, &msg);
                }
            },
            "close" => {
                let mut w = JsonWriter::new();
                w.raw("{\"schema\":\"osh.agent.v1\",\"id\":");
                w.write_value(&id);
                w.raw(",\"op\":\"close\",\"ok\":true}");
                write_proto_line(&mut session.world, proto_out, w.finish());
                break;
            }
            other => {
                write_proto_error(
                    &mut session.world,
                    proto_out,
                    &id,
                    &format!("unknown op: {other}"),
                );
            }
        }
    }

    let _ = session.world.close_fd(proto_in);
    let _ = session.world.close_fd(proto_out);
    let _ = session.world.close_fd(proto_err);
    0
}
