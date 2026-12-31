//! Single-pass streaming JSON-RPC 2.0 request parser and strict tool-argument validator.

use std::borrow::Cow;

pub(super) use super::request_validate::validate_tool_call;
use crate::agent_exec::runtime::{EnvOverride, ShellSlot};
use crate::agent_json::{JsonParser, JsonValue, JsonWriter};

pub(super) const ARG_COMMAND: u32 = 1 << 0;
pub(super) const ARG_SHELL: u32 = 1 << 1;
pub(super) const ARG_STDIN: u32 = 1 << 2;
pub(super) const ARG_CWD: u32 = 1 << 3;
pub(super) const ARG_TRUNCATE: u32 = 1 << 4;
pub(super) const ARG_NAME: u32 = 1 << 5;
pub(super) const ARG_MAX_OUTPUT: u32 = 1 << 6;
pub(super) const ARG_TIMEOUT_MS: u32 = 1 << 7;
pub(super) const ARG_INCLUDE_ENV: u32 = 1 << 8;
pub(super) const ARG_ENV: u32 = 1 << 9;
pub(super) const ARG_BACKGROUND: u32 = 1 << 10;
pub(super) const ARG_ACTION: u32 = 1 << 11;
pub(super) const ARG_JOB_ID: u32 = 1 << 12;
pub(super) const ARG_STDOUT_OFFSET: u32 = 1 << 13;
pub(super) const ARG_STDERR_OFFSET: u32 = 1 << 14;
pub(super) const ARG_MAX_BYTES: u32 = 1 << 15;
pub(super) const ARG_WAIT_MS: u32 = 1 << 16;

pub(super) const DEFAULT_JOB_MAX_BYTES: usize = 65_536;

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

    pub(super) fn to_owned_id(&self) -> OwnedId {
        match self {
            Self::Null => OwnedId::Null,
            Self::Bool(b) => OwnedId::Bool(*b),
            Self::Int(n) => OwnedId::Int(*n),
            Self::Str(s) => OwnedId::Str(s.as_ref().to_owned()),
            Self::Other(v) => OwnedId::Other(v.clone()),
        }
    }
}

/// Owned JSON-RPC request `id` stored for queued/in-flight requests and cancellation lookup.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum OwnedId {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Other(JsonValue),
}

impl OwnedId {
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

/// Owned MCP progress token from `params._meta.progressToken` (string or integer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProgressToken {
    Str(String),
    Int(i64),
}

impl ProgressToken {
    #[inline]
    pub(super) fn write_to(&self, w: &mut JsonWriter) {
        match self {
            Self::Str(s) => w.write_str(s),
            Self::Int(n) => w.write_i64(*n),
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
    pub(super) task_id: Option<Cow<'a, str>>,
    pub(super) meta_tasks_enabled: bool,
    pub(super) cancel_request_id: Option<OwnedId>,
    pub(super) progress_token: Option<ProgressToken>,
    pub(super) tool_name: Option<Cow<'a, str>>,
    pub(super) args_present_non_null: bool,
    pub(super) args_is_object: bool,
    pub(super) args: McpToolArgs<'a>,
}

/// Flat borrowed storage for all known MCP tool arguments.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct McpToolArgs<'a> {
    pub(super) seen_mask: u32,
    pub(super) has_unknown_key: bool,
    pub(super) has_dialect_key: bool,
    pub(super) command: Option<Cow<'a, str>>,
    pub(super) shell: Option<Cow<'a, str>>,
    pub(super) stdin: Option<Cow<'a, str>>,
    pub(super) cwd: Option<Cow<'a, str>>,
    pub(super) truncate: Option<Cow<'a, str>>,
    pub(super) name: Option<Cow<'a, str>>,
    pub(super) action: Option<Cow<'a, str>>,
    pub(super) max_output: Option<u64>,
    pub(super) timeout_ms: Option<u64>,
    pub(super) include_env: Option<bool>,
    pub(super) background: Option<bool>,
    pub(super) job_id: Option<u64>,
    pub(super) stdout_offset: Option<u64>,
    pub(super) stderr_offset: Option<u64>,
    pub(super) max_bytes: Option<u64>,
    pub(super) wait_ms: Option<u64>,
    pub(super) env: Option<Vec<EnvOverride<'a>>>,
    pub(super) env_err: Option<&'static str>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum JobAction {
    List,
    Status,
    Output,
    Kill,
}

/// Validated MCP tool invocation ready for reactor dispatch.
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
        background: bool,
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
    Job {
        action: JobAction,
        job_id: Option<u64>,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: usize,
        wait_ms: u64,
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

fn parse_meta_object(parser: &mut JsonParser<'_>, req: &mut McpRequest<'_>) -> Result<(), String> {
    parser.skip_ws();
    if parser.peek() != Some(b'{') {
        parser.skip_value()?;
        return Ok(());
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
        if key.as_ref() == "progressToken" {
            parser.skip_ws();
            if parser.peek() == Some(b'"') {
                let s = parser.parse_string_cow()?;
                req.progress_token = Some(ProgressToken::Str(s.into_owned()));
            } else {
                match parser.parse_value()? {
                    JsonValue::Int(n) => req.progress_token = Some(ProgressToken::Int(n)),
                    _ => req.progress_token = None,
                }
            }
        } else if key.as_ref() == "io.modelcontextprotocol/clientCapabilities" {
            let caps = parser.parse_value()?;
            if let Some(exts) = caps.get("extensions").and_then(JsonValue::as_object)
                && exts.contains_key(super::schema::TASKS_EXTENSION)
            {
                req.meta_tasks_enabled = true;
            }
        } else {
            parser.skip_value()?;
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
            "action" => {
                req.args.seen_mask |= ARG_ACTION;
                req.args.action = parse_opt_str(parser)?;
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
            "background" => {
                req.args.seen_mask |= ARG_BACKGROUND;
                req.args.background = parse_opt_bool(parser)?;
            }
            "job_id" => {
                req.args.seen_mask |= ARG_JOB_ID;
                req.args.job_id = parse_opt_nonneg_u64(parser)?;
            }
            "stdout_offset" => {
                req.args.seen_mask |= ARG_STDOUT_OFFSET;
                req.args.stdout_offset = parse_opt_nonneg_u64(parser)?;
            }
            "stderr_offset" => {
                req.args.seen_mask |= ARG_STDERR_OFFSET;
                req.args.stderr_offset = parse_opt_nonneg_u64(parser)?;
            }
            "max_bytes" => {
                req.args.seen_mask |= ARG_MAX_BYTES;
                req.args.max_bytes = parse_opt_nonneg_u64(parser)?;
            }
            "wait_ms" => {
                req.args.seen_mask |= ARG_WAIT_MS;
                req.args.wait_ms = parse_opt_nonneg_u64(parser)?;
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
    req.task_id = None;
    req.meta_tasks_enabled = false;
    req.cancel_request_id = None;
    req.progress_token = None;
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
            "requestId" => {
                let id = parse_id(parser)?;
                req.cancel_request_id = Some(id.to_owned_id());
            }
            "taskId" => req.task_id = parse_opt_str(parser)?,
            "_meta" => parse_meta_object(parser, req)?,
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
