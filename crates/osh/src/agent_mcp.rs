//! Native built-in multi-shell MCP stdio JSON-RPC 2.0 server (`osh mcp`).

mod request;
mod schema;

use self::request::{IdValue, ValidatedToolCall, parse_mcp_request, validate_tool_call};
use crate::agent_exec::AgentSessionConfig;
use crate::agent_exec::proto::ProtoLineReader;
use crate::agent_exec::runtime::{AgentRuntime, ExecTurnParams, WRITER_INIT_CAP, WRITER_MAX_CAP};
use crate::agent_json::JsonWriter;

fn write_jsonrpc_error(out: &mut JsonWriter, id: &IdValue<'_>, code: i64, message: &str) {
    out.clear();
    out.raw("{\"jsonrpc\":\"2.0\",\"id\":");
    id.write_to(out);
    out.raw(",\"error\":{\"code\":");
    out.write_i64(code);
    out.raw(",\"message\":");
    out.write_str(message);
    out.raw("}}");
}

fn wrap_tool_result(out: &mut JsonWriter, id: &IdValue<'_>, payload: &[u8], is_error: bool) {
    out.clear();
    out.raw("{\"jsonrpc\":\"2.0\",\"id\":");
    id.write_to(out);
    out.raw(",\"result\":{\"content\":[{\"type\":\"text\",\"text\":");
    out.write_utf8_bytes_str(payload);
    out.raw("}],\"structuredContent\":");
    out.raw_bytes(payload);
    out.raw(",\"isError\":");
    out.write_bool(is_error);
    out.raw("}}");
}

fn handle_mcp_bytes(
    runtime: &mut AgentRuntime<'_>,
    raw_line: &[u8],
    payload_buf: &mut JsonWriter,
    out_buf: &mut JsonWriter,
) -> bool {
    let trimmed = match std::str::from_utf8(raw_line) {
        Ok(s) => s.trim(),
        Err(_) => {
            write_jsonrpc_error(
                out_buf,
                &IdValue::Null,
                -32700,
                "Parse error: invalid UTF-8",
            );
            return true;
        }
    };
    if trimmed.is_empty() {
        return false;
    }

    let req = match parse_mcp_request(trimmed) {
        Ok(None) => {
            write_jsonrpc_error(
                out_buf,
                &IdValue::Null,
                -32600,
                "Invalid Request: expected JSON object",
            );
            return true;
        }
        Ok(Some(req)) => req,
        Err(err) => {
            write_jsonrpc_error(
                out_buf,
                &IdValue::Null,
                -32700,
                &format!("Parse error: {err}"),
            );
            return true;
        }
    };

    if req.jsonrpc_invalid {
        let id = if req.has_id { &req.id } else { &IdValue::Null };
        write_jsonrpc_error(
            out_buf,
            id,
            -32600,
            "Invalid Request: jsonrpc must be '2.0'",
        );
        return true;
    }

    let Some(method) = req.method.as_deref().filter(|m| !m.is_empty()) else {
        let id = if req.has_id { &req.id } else { &IdValue::Null };
        write_jsonrpc_error(
            out_buf,
            id,
            -32600,
            "Invalid Request: missing string method",
        );
        return true;
    };

    if req.params_present_non_null && !req.params_is_object {
        if req.has_id {
            write_jsonrpc_error(
                out_buf,
                &req.id,
                -32602,
                "Invalid params: params must be an object",
            );
            return true;
        }
        return false;
    }

    if !req.has_id {
        return false;
    }

    match method {
        "initialize" => {
            if req.protocol_version_invalid {
                write_jsonrpc_error(
                    out_buf,
                    &req.id,
                    -32602,
                    "Invalid params: protocolVersion must be a string",
                );
                return true;
            }
            let negotiated = match req.protocol_version.as_deref() {
                Some(ver) if schema::PROTOCOL_VERSIONS.contains(&ver) => ver,
                _ => schema::DEFAULT_PROTOCOL_VERSION,
            };
            out_buf.clear();
            out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
            req.id.write_to(out_buf);
            out_buf.raw(",\"result\":{\"protocolVersion\":");
            out_buf.write_str(negotiated);
            out_buf.raw(
                ",\"capabilities\":{\"tools\":{\"listChanged\":false}},\"serverInfo\":{\"name\":",
            );
            out_buf.write_str(schema::SERVER_NAME);
            out_buf.raw(",\"version\":");
            out_buf.write_str(env!("CARGO_PKG_VERSION"));
            out_buf.raw("}}}");
        }
        "ping" => {
            out_buf.clear();
            out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
            req.id.write_to(out_buf);
            out_buf.raw(",\"result\":{}}");
        }
        "tools/list" => {
            out_buf.clear();
            out_buf.raw("{\"jsonrpc\":\"2.0\",\"id\":");
            req.id.write_to(out_buf);
            out_buf.raw(",\"result\":");
            out_buf.raw(schema::TOOLS_LIST_RESULT_JSON);
            out_buf.raw("}");
        }
        "tools/call" => {
            let call = match validate_tool_call(&req) {
                Ok(c) => c,
                Err(msg) => {
                    write_jsonrpc_error(
                        out_buf,
                        &req.id,
                        -32602,
                        &format!("Invalid params: {msg}"),
                    );
                    return true;
                }
            };
            let is_error = match call {
                ValidatedToolCall::Inspect { command, shell } => {
                    !runtime.write_inspect(payload_buf, command, shell)
                }
                ValidatedToolCall::Exec {
                    command,
                    shell,
                    stdin,
                    max_output,
                    timeout_ms,
                    truncate,
                    cwd,
                    env,
                } => !runtime.write_exec(
                    payload_buf,
                    ExecTurnParams {
                        command,
                        shell,
                        stdin,
                        max_output,
                        timeout_ms,
                        truncate,
                        cwd,
                        env,
                    },
                ),
                ValidatedToolCall::Snapshot { name, shell } => {
                    !runtime.write_snapshot(payload_buf, shell, name)
                }
                ValidatedToolCall::Restore { name, shell } => {
                    !runtime.write_restore(payload_buf, shell, name)
                }
                ValidatedToolCall::State { include_env, shell } => {
                    !runtime.write_state(payload_buf, shell, include_env)
                }
                ValidatedToolCall::Snapshots { shell } => {
                    runtime.write_snapshots(payload_buf, shell);
                    false
                }
                ValidatedToolCall::Reset { shell } => !runtime.write_reset(payload_buf, shell),
            };
            wrap_tool_result(out_buf, &req.id, payload_buf.as_bytes(), is_error);
            if payload_buf.out.capacity() > WRITER_MAX_CAP {
                payload_buf.out = Vec::with_capacity(WRITER_INIT_CAP);
            } else {
                payload_buf.clear();
            }
        }
        other => {
            write_jsonrpc_error(
                out_buf,
                &req.id,
                -32601,
                &format!("Method not found: {other}"),
            );
        }
    }
    true
}

fn run_mcp_server_inner(cfg: &AgentSessionConfig, fast_exit: bool) -> i32 {
    let mut runtime = match AgentRuntime::open(cfg) {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    let Some(proto_in) = runtime.proto_in() else {
        runtime.finish(false);
        return 2;
    };
    let mut reader = ProtoLineReader::new(proto_in);
    let mut payload_buf = JsonWriter::with_capacity(WRITER_INIT_CAP);
    let mut out_buf = JsonWriter::with_capacity(WRITER_INIT_CAP);

    while let Some(world) = runtime.world_mut() {
        let Some(raw_line) = reader.read_line(world) else {
            break;
        };
        if handle_mcp_bytes(&mut runtime, raw_line, &mut payload_buf, &mut out_buf)
            && !runtime.write_line(&mut out_buf)
        {
            break;
        }
    }

    runtime.finish(fast_exit);
    0
}

/// Runs the native persistent MCP stdio JSON-RPC 2.0 server (`osh mcp`).
#[must_use]
pub fn run_mcp_server(cfg: &AgentSessionConfig) -> i32 {
    run_mcp_server_inner(cfg, false)
}

/// Runs the native persistent MCP stdio JSON-RPC 2.0 server and exits without recursive teardown.
pub fn run_mcp_server_and_exit(cfg: &AgentSessionConfig) -> ! {
    let code = run_mcp_server_inner(cfg, true);
    std::process::exit(code);
}

#[cfg(test)]
mod tests;
