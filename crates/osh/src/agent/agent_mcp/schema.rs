//! Static MCP protocol constants and pre-encoded `tools/list` schema for `osh mcp`.

/// Supported MCP protocol versions in negotiation preference order.
pub(super) const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-03-26", "2024-11-05"];

/// Modern MCP protocol version advertised by `server/discover`.
pub(super) const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";

/// MCP Tasks extension capability identifier.
pub(super) const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";

/// Default MCP protocol version returned when the client requests an unsupported version.
pub(super) const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

/// MCP `serverInfo.name` reported in `initialize`.
pub(super) const SERVER_NAME: &str = "osh-mcp";

/// Concise server usage instructions returned in MCP `initialize`.
pub(super) const SERVER_INSTRUCTIONS: &str = "Persistent non-blocking multi-shell reactor with four isolated shell slots (bash, zsh, sh, dash via \"shell\"). Use inspect to statically check complex/risky scripts before running; exec keeps cwd, variables, and functions across turns (override timeout_ms or max_output/truncate per call); snapshot/restore checkpoint and roll back shell state; exec(background=true) + job(list/status/output/kill, wait_ms) manage detached async tasks without blocking the server.";

/// Pre-encoded JSON payload for the `tools/list` response `result` object.
pub(super) const TOOLS_LIST_RESULT_JSON: &str = r#"{"tools":[{"name":"inspect","description":"Statically parse a shell command and evaluate ExecPolicy without executing it.","inputSchema":{"type":"object","properties":{"command":{"type":"string","description":"Shell command string to inspect."},"shell":{"type":"string","enum":["zsh","bash","sh","dash"],"description":"Shell parser to use (defaults to server default)."}},"required":["command"],"additionalProperties":false}},{"name":"exec","description":"Execute a shell command in a persistent stateful osh shell session (or detached background job).","inputSchema":{"type":"object","properties":{"command":{"type":"string","description":"Shell command string to execute."},"shell":{"type":"string","enum":["zsh","bash","sh","dash"],"description":"Target shell session (defaults to server default)."},"stdin":{"type":"string","description":"Optional standard input payload."},"max_output":{"type":"integer","minimum":0,"description":"Maximum captured bytes per stream."},"timeout_ms":{"type":"integer","minimum":0,"description":"Per-turn timeout in milliseconds (0 disables)."},"truncate":{"type":"string","enum":["head","tail","middle"],"description":"Truncation strategy when output exceeds max_output."},"cwd":{"type":"string","description":"Temporary working directory for this turn."},"env":{"type":"object","additionalProperties":{"type":"string"},"description":"Temporary environment variables for this turn."},"background":{"type":"boolean","description":"Run detached in the background inheriting shell state and return a job_id immediately."}},"required":["command"],"additionalProperties":false}},{"name":"snapshot","description":"Save a named in-memory checkpoint of shell state, variables, and cwd.","inputSchema":{"type":"object","properties":{"name":{"type":"string","minLength":1,"description":"Snapshot name."},"shell":{"type":"string","enum":["zsh","bash","sh","dash"],"description":"Target shell session (defaults to server default)."}},"required":["name"],"additionalProperties":false}},{"name":"restore","description":"Restore shell state, variables, and cwd from a named snapshot.","inputSchema":{"type":"object","properties":{"name":{"type":"string","minLength":1,"description":"Snapshot name."},"shell":{"type":"string","enum":["zsh","bash","sh","dash"],"description":"Target shell session (defaults to server default)."}},"required":["name"],"additionalProperties":false}},{"name":"state","description":"Return current shell, cwd, last exit code, functions, aliases, and optional env.","inputSchema":{"type":"object","properties":{"include_env":{"type":"boolean","description":"Whether to include exported environment variables."},"shell":{"type":"string","enum":["zsh","bash","sh","dash"],"description":"Target shell session (defaults to server default)."}},"required":[],"additionalProperties":false}},{"name":"snapshots","description":"List saved snapshot names in sorted order.","inputSchema":{"type":"object","properties":{"shell":{"type":"string","enum":["zsh","bash","sh","dash"],"description":"Target shell session (defaults to server default)."}},"required":[],"additionalProperties":false}},{"name":"reset","description":"Reset a shell session (or all active shell sessions when shell is omitted) back to startup defaults.","inputSchema":{"type":"object","properties":{"shell":{"type":"string","enum":["zsh","bash","sh","dash"],"description":"Target shell session to reset (omitting resets all active shells)."}},"required":[],"additionalProperties":false}},{"name":"job","description":"List, inspect, read incremental output from, or kill background jobs started with exec(background=true).","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["list","status","output","kill"],"description":"Job management action."},"job_id":{"type":"integer","minimum":1,"description":"Target job id (required for status, output, kill)."},"stdout_offset":{"type":"integer","minimum":0,"description":"Byte offset into stdout for incremental output reads."},"stderr_offset":{"type":"integer","minimum":0,"description":"Byte offset into stderr for incremental output reads."},"max_bytes":{"type":"integer","minimum":0,"description":"Maximum bytes to read per stream for output action (default 65536)."},"wait_ms":{"type":"integer","minimum":0,"description":"Wait non-blockingly up to this many ms for job completion or new output."}},"required":["action"],"additionalProperties":false}}]}"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_json::{JsonValue, parse_json};

    #[test]
    fn tools_list_schema_is_valid_json_with_eight_strict_tools() {
        assert!(!SERVER_INSTRUCTIONS.is_empty());
        let parsed = parse_json(TOOLS_LIST_RESULT_JSON).expect("valid TOOLS_LIST_RESULT_JSON");
        let tools = match parsed.get("tools") {
            Some(JsonValue::Array(items)) => items,
            other => panic!("expected tools array, got {other:?}"),
        };
        assert_eq!(tools.len(), 8);
        let names: Vec<&str> = tools
            .iter()
            .map(|t| {
                t.get("name")
                    .and_then(JsonValue::as_str)
                    .expect("tool name")
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "inspect",
                "exec",
                "snapshot",
                "restore",
                "state",
                "snapshots",
                "reset",
                "job",
            ]
        );
        for tool in tools {
            let name = tool
                .get("name")
                .and_then(JsonValue::as_str)
                .expect("tool name");
            let schema = tool.get("inputSchema").expect("inputSchema");
            assert_eq!(
                schema.get("type").and_then(JsonValue::as_str),
                Some("object")
            );
            assert_eq!(
                schema
                    .get("additionalProperties")
                    .and_then(JsonValue::as_bool),
                Some(false)
            );
            if name != "job" {
                assert!(
                    schema
                        .get("properties")
                        .and_then(|p| p.get("shell"))
                        .is_some(),
                    "tool {name} missing shell property"
                );
            }
        }
    }
}
