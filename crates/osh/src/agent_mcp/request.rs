//! Single-pass streaming JSON-RPC 2.0 request parser and strict tool-argument validator.

use std::borrow::Cow;

use crate::agent_exec::runtime::{EnvOverride, ShellSlot};
use crate::agent_json::{JsonParser, JsonValue, JsonWriter};

const ARG_COMMAND: u16 = 1 << 0;
const ARG_SHELL: u16 = 1 << 1;
const ARG_STDIN: u16 = 1 << 2;
const ARG_CWD: u16 = 1 << 3;
const ARG_TRUNCATE: u16 = 1 << 4;
const ARG_NAME: u16 = 1 << 5;
const ARG_MAX_OUTPUT: u16 = 1 << 6;
const ARG_TIMEOUT_MS: u16 = 1 << 7;
const ARG_INCLUDE_ENV: u16 = 1 << 8;
const ARG_ENV: u16 = 1 << 9;

/// Borrowed request `id` preserving exact JSON serialization without allocating for common types.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum IdValue<'a> {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Str(Cow<'a, str>),
    Other(JsonValue),
}

impl IdValue<'_> {
    #[inline]
    pub(super) fn write_to(&self, w: &mut JsonWriter) {
        match self {
            Self::Null => w.write_null(),
            Self::Bool(b) => w.write_bool(*b),
            Self::Int(n) => w.write_i64(*n),
            Self::Str(s) => w.write_str(s),
            Self::Other(v) => w.write_value(v),
        }
    }
}

fn parse_id<'a>(parser: &mut JsonParser<'a>) -> Result<IdValue<'a>, String> {
    parser.skip_ws();
    if parser.peek() == Some(b'"') {
        return parser.parse_string_cow().map(IdValue::Str);
    }
    match parser.parse_value()? {
        JsonValue::Null => Ok(IdValue::Null),
        JsonValue::Bool(b) => Ok(IdValue::Bool(b)),
        JsonValue::Int(n) => Ok(IdValue::Int(n)),
        other => Ok(IdValue::Other(other)),
    }
}

/// Borrowed JSON-RPC 2.0 request fields parsed in a single pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct McpRequest<'a> {
    pub(super) has_id: bool,
    pub(super) id: IdValue<'a>,
    pub(super) jsonrpc_invalid: bool,
    pub(super) method: Option<Cow<'a, str>>,
    pub(super) params_present_non_null: bool,
    pub(super) params_is_object: bool,
    pub(super) protocol_version: Option<Cow<'a, str>>,
    pub(super) protocol_version_invalid: bool,
    pub(super) tool_name: Option<Cow<'a, str>>,
    pub(super) args_present_non_null: bool,
    pub(super) args_is_object: bool,
    pub(super) args: McpToolArgs<'a>,
}

/// Flat borrowed storage for all 10 known MCP tool arguments.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct McpToolArgs<'a> {
    pub(super) seen_mask: u16,
    pub(super) has_unknown_key: bool,
    pub(super) has_dialect_key: bool,
    pub(super) command: Option<Cow<'a, str>>,
    pub(super) shell: Option<Cow<'a, str>>,
    pub(super) stdin: Option<Cow<'a, str>>,
    pub(super) cwd: Option<Cow<'a, str>>,
    pub(super) truncate: Option<Cow<'a, str>>,
    pub(super) name: Option<Cow<'a, str>>,
    pub(super) max_output: Option<u64>,
    pub(super) timeout_ms: Option<u64>,
    pub(super) include_env: Option<bool>,
    pub(super) env: Option<Vec<EnvOverride<'a>>>,
    pub(super) env_err: Option<&'static str>,
}

/// Validated MCP tool invocation ready for [`crate::agent_exec::runtime::AgentRuntime`].
#[derive(Clone, Debug, PartialEq)]
pub(super) enum ValidatedToolCall<'a> {
    Inspect {
        command: &'a str,
        shell: Option<ShellSlot>,
    },
    Exec {
        command: &'a str,
        shell: Option<ShellSlot>,
        stdin: Option<&'a str>,
        max_output: Option<u64>,
        timeout_ms: Option<u64>,
        truncate: Option<&'a str>,
        cwd: Option<&'a str>,
        env: Option<&'a [EnvOverride<'a>]>,
    },
    Snapshot {
        name: &'a str,
        shell: Option<ShellSlot>,
    },
    Restore {
        name: &'a str,
        shell: Option<ShellSlot>,
    },
    State {
        include_env: bool,
        shell: Option<ShellSlot>,
    },
    Snapshots {
        shell: Option<ShellSlot>,
    },
    Reset {
        shell: Option<ShellSlot>,
    },
}

fn parse_opt_str<'a>(parser: &mut JsonParser<'a>) -> Result<Option<Cow<'a, str>>, String> {
    parser.skip_ws();
    if parser.peek() == Some(b'"') {
        parser.parse_string_cow().map(Some)
    } else {
        parser.skip_value()?;
        Ok(None)
    }
}

fn parse_opt_nonneg_u64(parser: &mut JsonParser<'_>) -> Result<Option<u64>, String> {
    parser.skip_ws();
    if matches!(parser.peek(), Some(b'0'..=b'9')) {
        let val = parser.parse_value()?;
        Ok(val.as_u64())
    } else {
        parser.skip_value()?;
        Ok(None)
    }
}

fn parse_opt_bool(parser: &mut JsonParser<'_>) -> Result<Option<bool>, String> {
    parser.skip_ws();
    match parser.peek() {
        Some(b't') => {
            parser.skip_value()?;
            Ok(Some(true))
        }
        Some(b'f') => {
            parser.skip_value()?;
            Ok(Some(false))
        }
        _ => {
            parser.skip_value()?;
            Ok(None)
        }
    }
}

fn parse_env_object<'a>(
    parser: &mut JsonParser<'a>,
    args: &mut McpToolArgs<'a>,
) -> Result<(), String> {
    parser.skip_ws();
    if parser.peek() != Some(b'{') {
        parser.skip_value()?;
        args.env = None;
        args.env_err = Some("exec.env must be an object");
        return Ok(());
    }
    parser.enter_nested()?;
    parser.expect_byte(b'{')?;
    let mut entries = Vec::new();
    let mut err: Option<&'static str> = None;
    parser.skip_ws();
    if parser.peek() == Some(b'}') {
        parser.expect_byte(b'}')?;
        parser.leave_nested();
        args.env = Some(entries);
        args.env_err = None;
        return Ok(());
    }
    loop {
        parser.skip_ws();
        let key = parser.parse_string_cow()?;
        if (key.is_empty() || key.contains('=')) && err.is_none() {
            err = Some("exec.env keys must be non-empty strings without '='");
        }
        parser.skip_ws();
        parser.expect_byte(b':')?;
        parser.skip_ws();
        if parser.peek() == Some(b'"') {
            let val = parser.parse_string_cow()?;
            if err.is_none() {
                entries.push((key, val));
            }
        } else {
            parser.skip_value()?;
            if err.is_none() {
                err = Some("exec.env values must be strings");
            }
        }
        parser.skip_ws();
        match parser.peek() {
            Some(b',') => parser.expect_byte(b',')?,
            Some(b'}') => {
                parser.expect_byte(b'}')?;
                parser.leave_nested();
                args.env = Some(entries);
                args.env_err = err;
                return Ok(());
            }
            _ => return Err(format!("expected ',' or '}}' at byte {}", parser.pos())),
        }
    }
}

fn parse_tool_args_object<'a>(
    parser: &mut JsonParser<'a>,
    req: &mut McpRequest<'a>,
) -> Result<(), String> {
    parser.skip_ws();
    req.args = McpToolArgs::default();
    match parser.peek() {
        Some(b'n') => {
            parser.skip_value()?;
            req.args_present_non_null = false;
            req.args_is_object = false;
            return Ok(());
        }
        Some(b'{') => {
            req.args_present_non_null = true;
            req.args_is_object = true;
        }
        _ => {
            parser.skip_value()?;
            req.args_present_non_null = true;
            req.args_is_object = false;
            return Ok(());
        }
    }
    parser.enter_nested()?;
    parser.expect_byte(b'{')?;
    parser.skip_ws();
    if parser.peek() == Some(b'}') {
        parser.expect_byte(b'}')?;
        parser.leave_nested();
        return Ok(());
    }
    loop {
        parser.skip_ws();
        let key = parser.parse_string_cow()?;
        parser.skip_ws();
        parser.expect_byte(b':')?;
        match key.as_ref() {
            "command" => {
                req.args.seen_mask |= ARG_COMMAND;
                req.args.command = parse_opt_str(parser)?;
            }
            "shell" => {
                req.args.seen_mask |= ARG_SHELL;
                req.args.shell = parse_opt_str(parser)?;
            }
            "stdin" => {
                req.args.seen_mask |= ARG_STDIN;
                req.args.stdin = parse_opt_str(parser)?;
            }
            "cwd" => {
                req.args.seen_mask |= ARG_CWD;
                req.args.cwd = parse_opt_str(parser)?;
            }
            "truncate" => {
                req.args.seen_mask |= ARG_TRUNCATE;
                req.args.truncate = parse_opt_str(parser)?;
            }
            "name" => {
                req.args.seen_mask |= ARG_NAME;
                req.args.name = parse_opt_str(parser)?;
            }
            "max_output" => {
                req.args.seen_mask |= ARG_MAX_OUTPUT;
                req.args.max_output = parse_opt_nonneg_u64(parser)?;
            }
            "timeout_ms" => {
                req.args.seen_mask |= ARG_TIMEOUT_MS;
                req.args.timeout_ms = parse_opt_nonneg_u64(parser)?;
            }
            "include_env" => {
                req.args.seen_mask |= ARG_INCLUDE_ENV;
                req.args.include_env = parse_opt_bool(parser)?;
            }
            "env" => {
                req.args.seen_mask |= ARG_ENV;
                parse_env_object(parser, &mut req.args)?;
            }
            "dialect" => {
                req.args.has_dialect_key = true;
                req.args.has_unknown_key = true;
                parser.skip_value()?;
            }
            _ => {
                req.args.has_unknown_key = true;
                parser.skip_value()?;
            }
        }
        parser.skip_ws();
        match parser.peek() {
            Some(b',') => parser.expect_byte(b',')?,
            Some(b'}') => {
                parser.expect_byte(b'}')?;
                parser.leave_nested();
                return Ok(());
            }
            _ => return Err(format!("expected ',' or '}}' at byte {}", parser.pos())),
        }
    }
}

fn reset_params(req: &mut McpRequest<'_>) {
    req.params_present_non_null = false;
    req.params_is_object = false;
    req.protocol_version = None;
    req.protocol_version_invalid = false;
    req.tool_name = None;
    req.args_present_non_null = false;
    req.args_is_object = false;
    req.args = McpToolArgs::default();
}

fn parse_params_object<'a>(
    parser: &mut JsonParser<'a>,
    req: &mut McpRequest<'a>,
) -> Result<(), String> {
    reset_params(req);
    parser.skip_ws();
    match parser.peek() {
        Some(b'n') => {
            parser.skip_value()?;
            return Ok(());
        }
        Some(b'{') => {
            req.params_present_non_null = true;
            req.params_is_object = true;
        }
        _ => {
            parser.skip_value()?;
            req.params_present_non_null = true;
            req.params_is_object = false;
            return Ok(());
        }
    }
    parser.enter_nested()?;
    parser.expect_byte(b'{')?;
    parser.skip_ws();
    if parser.peek() == Some(b'}') {
        parser.expect_byte(b'}')?;
        parser.leave_nested();
        return Ok(());
    }
    loop {
        parser.skip_ws();
        let key = parser.parse_string_cow()?;
        parser.skip_ws();
        parser.expect_byte(b':')?;
        match key.as_ref() {
            "protocolVersion" => {
                parser.skip_ws();
                match parser.peek() {
                    Some(b'"') => {
                        req.protocol_version = Some(parser.parse_string_cow()?);
                        req.protocol_version_invalid = false;
                    }
                    Some(b'n') => {
                        parser.skip_value()?;
                        req.protocol_version = None;
                        req.protocol_version_invalid = false;
                    }
                    _ => {
                        parser.skip_value()?;
                        req.protocol_version = None;
                        req.protocol_version_invalid = true;
                    }
                }
            }
            "name" => req.tool_name = parse_opt_str(parser)?,
            "arguments" => parse_tool_args_object(parser, req)?,
            _ => parser.skip_value()?,
        }
        parser.skip_ws();
        match parser.peek() {
            Some(b',') => parser.expect_byte(b',')?,
            Some(b'}') => {
                parser.expect_byte(b'}')?;
                parser.leave_nested();
                return Ok(());
            }
            _ => return Err(format!("expected ',' or '}}' at byte {}", parser.pos())),
        }
    }
}

/// Parses a single JSON-RPC 2.0 request line completely before returning `Ok`.
///
/// Returns `Ok(None)` for valid non-object JSON values. Any syntax, escape, surrogate,
/// depth, or trailing-byte error yields `Err`, guaranteeing callers always emit `-32700`
/// Parse error rather than `-32600` or `-32602`.
pub(super) fn parse_mcp_request(input: &str) -> Result<Option<McpRequest<'_>>, String> {
    let mut parser = JsonParser::new(input);
    parser.skip_ws();
    if parser.peek() != Some(b'{') {
        parser.skip_value()?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(format!("trailing characters at byte {}", parser.pos()));
        }
        return Ok(None);
    }

    parser.enter_nested()?;
    parser.expect_byte(b'{')?;
    let mut req = McpRequest::default();
    parser.skip_ws();
    if parser.peek() == Some(b'}') {
        parser.expect_byte(b'}')?;
        parser.leave_nested();
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(format!("trailing characters at byte {}", parser.pos()));
        }
        return Ok(Some(req));
    }

    loop {
        parser.skip_ws();
        let key = parser.parse_string_cow()?;
        parser.skip_ws();
        parser.expect_byte(b':')?;
        match key.as_ref() {
            "jsonrpc" => {
                parser.skip_ws();
                if parser.peek() == Some(b'"') {
                    let ver = parser.parse_string_cow()?;
                    req.jsonrpc_invalid = ver.as_ref() != "2.0";
                } else {
                    parser.skip_value()?;
                    req.jsonrpc_invalid = true;
                }
            }
            "id" => {
                req.has_id = true;
                req.id = parse_id(&mut parser)?;
            }
            "method" => req.method = parse_opt_str(&mut parser)?,
            "params" => parse_params_object(&mut parser, &mut req)?,
            _ => parser.skip_value()?,
        }
        parser.skip_ws();
        match parser.peek() {
            Some(b',') => parser.expect_byte(b',')?,
            Some(b'}') => {
                parser.expect_byte(b'}')?;
                parser.leave_nested();
                break;
            }
            _ => return Err(format!("expected ',' or '}}' at byte {}", parser.pos())),
        }
    }

    parser.skip_ws();
    if !parser.is_eof() {
        return Err(format!("trailing characters at byte {}", parser.pos()));
    }
    Ok(Some(req))
}

fn parse_opt_shell(tool_name: &str, args: &McpToolArgs<'_>) -> Result<Option<ShellSlot>, String> {
    if (args.seen_mask & ARG_SHELL) == 0 {
        return Ok(None);
    }
    match args.shell.as_deref() {
        Some(s) => ShellSlot::parse(s)
            .map(Some)
            .map_err(|_| format!("{tool_name}.shell must be one of zsh, bash, sh, dash")),
        None => Err(format!(
            "{tool_name}.shell must be one of zsh, bash, sh, dash"
        )),
    }
}

/// Strictly validates `tools/call` parameters and arguments against the 7 MCP tool schemas.
pub(super) fn validate_tool_call<'a>(
    req: &'a McpRequest<'a>,
) -> Result<ValidatedToolCall<'a>, String> {
    if !req.params_is_object {
        return Err("tools/call requires params object".to_owned());
    }
    let Some(tool_name) = req.tool_name.as_deref().filter(|s| !s.is_empty()) else {
        return Err("tools/call requires string name".to_owned());
    };
    let allowed = match tool_name {
        "inspect" => ARG_COMMAND | ARG_SHELL,
        "exec" => {
            ARG_COMMAND
                | ARG_SHELL
                | ARG_STDIN
                | ARG_MAX_OUTPUT
                | ARG_TIMEOUT_MS
                | ARG_TRUNCATE
                | ARG_CWD
                | ARG_ENV
        }
        "snapshot" | "restore" => ARG_NAME | ARG_SHELL,
        "state" => ARG_INCLUDE_ENV | ARG_SHELL,
        "snapshots" | "reset" => ARG_SHELL,
        _ => return Err(format!("unknown tool: {tool_name}")),
    };
    if req.args_present_non_null && !req.args_is_object {
        return Err("tool arguments must be an object".to_owned());
    }
    let args = &req.args;
    if args.has_dialect_key {
        return Err("dialect is removed; pass 'shell'".to_owned());
    }
    if args.has_unknown_key || (args.seen_mask & !allowed) != 0 {
        return Err(format!("unexpected argument(s) for {tool_name}"));
    }

    let shell = parse_opt_shell(tool_name, args)?;

    match tool_name {
        "inspect" => {
            let Some(command) = args.command.as_deref() else {
                return Err("inspect.command must be a string".to_owned());
            };
            Ok(ValidatedToolCall::Inspect { command, shell })
        }
        "exec" => {
            let Some(command) = args.command.as_deref() else {
                return Err("exec.command must be a string".to_owned());
            };
            let stdin = if (args.seen_mask & ARG_STDIN) != 0 {
                Some(
                    args.stdin
                        .as_deref()
                        .ok_or_else(|| "exec.stdin must be a string".to_owned())?,
                )
            } else {
                None
            };
            let cwd = if (args.seen_mask & ARG_CWD) != 0 {
                Some(
                    args.cwd
                        .as_deref()
                        .ok_or_else(|| "exec.cwd must be a string".to_owned())?,
                )
            } else {
                None
            };
            let max_output =
                if (args.seen_mask & ARG_MAX_OUTPUT) != 0 {
                    Some(args.max_output.ok_or_else(|| {
                        "exec.max_output must be a non-negative integer".to_owned()
                    })?)
                } else {
                    None
                };
            let timeout_ms =
                if (args.seen_mask & ARG_TIMEOUT_MS) != 0 {
                    Some(args.timeout_ms.ok_or_else(|| {
                        "exec.timeout_ms must be a non-negative integer".to_owned()
                    })?)
                } else {
                    None
                };
            let truncate = if (args.seen_mask & ARG_TRUNCATE) != 0 {
                match args.truncate.as_deref() {
                    Some(t @ ("head" | "tail" | "middle")) => Some(t),
                    _ => return Err("exec.truncate must be one of head, tail, middle".to_owned()),
                }
            } else {
                None
            };
            let env = if (args.seen_mask & ARG_ENV) != 0 {
                if let Some(msg) = args.env_err {
                    return Err(msg.to_owned());
                }
                args.env.as_deref()
            } else {
                None
            };
            Ok(ValidatedToolCall::Exec {
                command,
                shell,
                stdin,
                max_output,
                timeout_ms,
                truncate,
                cwd,
                env,
            })
        }
        "snapshot" => {
            let Some(name) = args.name.as_deref().filter(|s| !s.is_empty()) else {
                return Err("snapshot.name must be a non-empty string".to_owned());
            };
            Ok(ValidatedToolCall::Snapshot { name, shell })
        }
        "restore" => {
            let Some(name) = args.name.as_deref().filter(|s| !s.is_empty()) else {
                return Err("restore.name must be a non-empty string".to_owned());
            };
            Ok(ValidatedToolCall::Restore { name, shell })
        }
        "state" => {
            let include_env = if (args.seen_mask & ARG_INCLUDE_ENV) != 0 {
                args.include_env
                    .ok_or_else(|| "state.include_env must be a boolean".to_owned())?
            } else {
                false
            };
            Ok(ValidatedToolCall::State { include_env, shell })
        }
        "snapshots" => Ok(ValidatedToolCall::Snapshots { shell }),
        "reset" => Ok(ValidatedToolCall::Reset { shell }),
        _ => Err(format!("unknown tool: {tool_name}")),
    }
}
