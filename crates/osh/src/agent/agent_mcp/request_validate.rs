//! Strict `tools/call` schema validation for the 8 `osh mcp` tools.

use super::request::{
    ARG_ACTION, ARG_BACKGROUND, ARG_COMMAND, ARG_CWD, ARG_ENV, ARG_INCLUDE_ENV, ARG_JOB_ID,
    ARG_MAX_BYTES, ARG_MAX_OUTPUT, ARG_NAME, ARG_SHELL, ARG_STDERR_OFFSET, ARG_STDIN,
    ARG_STDOUT_OFFSET, ARG_TIMEOUT_MS, ARG_TRUNCATE, ARG_WAIT_MS, DEFAULT_JOB_MAX_BYTES, JobAction,
    McpRequest, McpToolArgs, ValidatedToolCall,
};
use crate::agent_exec::runtime::ShellSlot;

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

fn req_u64_if_present(
    args: &McpToolArgs<'_>,
    flag: u32,
    val: Option<u64>,
    name: &str,
) -> Result<Option<u64>, String> {
    if (args.seen_mask & flag) == 0 {
        return Ok(None);
    }
    val.map(Some)
        .ok_or_else(|| format!("{name} must be a non-negative integer"))
}

fn req_str_if_present<'a>(
    args: &'a McpToolArgs<'a>,
    flag: u32,
    val: Option<&'a str>,
    name: &str,
) -> Result<Option<&'a str>, String> {
    if (args.seen_mask & flag) == 0 {
        return Ok(None);
    }
    val.map(Some)
        .ok_or_else(|| format!("{name} must be a string"))
}

fn validate_job_call<'a>(args: &'a McpToolArgs<'a>) -> Result<ValidatedToolCall<'a>, String> {
    let action = match args.action.as_deref() {
        Some("list") => JobAction::List,
        Some("status") => JobAction::Status,
        Some("output") => JobAction::Output,
        Some("kill") => JobAction::Kill,
        _ => return Err("job.action must be one of list, status, output, kill".to_owned()),
    };
    let job_id = req_u64_if_present(args, ARG_JOB_ID, args.job_id, "job.job_id")?;
    let stdout_offset = req_u64_if_present(
        args,
        ARG_STDOUT_OFFSET,
        args.stdout_offset,
        "job.stdout_offset",
    )?;
    let stderr_offset = req_u64_if_present(
        args,
        ARG_STDERR_OFFSET,
        args.stderr_offset,
        "job.stderr_offset",
    )?;
    let max_bytes = req_u64_if_present(args, ARG_MAX_BYTES, args.max_bytes, "job.max_bytes")?;
    let wait_ms = req_u64_if_present(args, ARG_WAIT_MS, args.wait_ms, "job.wait_ms")?;

    if matches!(job_id, Some(0)) {
        return Err("job.job_id must be >= 1".to_owned());
    }
    match action {
        JobAction::List => {
            if (args.seen_mask
                & (ARG_JOB_ID
                    | ARG_STDOUT_OFFSET
                    | ARG_STDERR_OFFSET
                    | ARG_MAX_BYTES
                    | ARG_WAIT_MS))
                != 0
            {
                return Err(
                    "job(list) does not accept job_id, offsets, max_bytes, or wait_ms".to_owned(),
                );
            }
        }
        JobAction::Status => {
            if job_id.is_none() {
                return Err("job(status) requires job_id".to_owned());
            }
            if (args.seen_mask & (ARG_STDOUT_OFFSET | ARG_STDERR_OFFSET | ARG_MAX_BYTES)) != 0 {
                return Err(
                    "job(status) does not accept stdout_offset, stderr_offset, or max_bytes"
                        .to_owned(),
                );
            }
        }
        JobAction::Output => {
            if job_id.is_none() {
                return Err("job(output) requires job_id".to_owned());
            }
        }
        JobAction::Kill => {
            if job_id.is_none() {
                return Err("job(kill) requires job_id".to_owned());
            }
            if (args.seen_mask
                & (ARG_STDOUT_OFFSET | ARG_STDERR_OFFSET | ARG_MAX_BYTES | ARG_WAIT_MS))
                != 0
            {
                return Err("job(kill) does not accept offsets, max_bytes, or wait_ms".to_owned());
            }
        }
    }
    Ok(ValidatedToolCall::Job {
        action,
        job_id,
        stdout_offset: stdout_offset.unwrap_or(0),
        stderr_offset: stderr_offset.unwrap_or(0),
        max_bytes: max_bytes
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(DEFAULT_JOB_MAX_BYTES),
        wait_ms: wait_ms.unwrap_or(0),
    })
}

/// Strictly validates `tools/call` parameters and arguments against the 8 MCP tool schemas.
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
                | ARG_BACKGROUND
        }
        "snapshot" | "restore" => ARG_NAME | ARG_SHELL,
        "state" => ARG_INCLUDE_ENV | ARG_SHELL,
        "snapshots" | "reset" => ARG_SHELL,
        "job" => {
            ARG_ACTION
                | ARG_JOB_ID
                | ARG_STDOUT_OFFSET
                | ARG_STDERR_OFFSET
                | ARG_MAX_BYTES
                | ARG_WAIT_MS
        }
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

    if tool_name == "job" {
        return validate_job_call(args);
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
            let stdin = req_str_if_present(args, ARG_STDIN, args.stdin.as_deref(), "exec.stdin")?;
            let cwd = req_str_if_present(args, ARG_CWD, args.cwd.as_deref(), "exec.cwd")?;
            let max_output =
                req_u64_if_present(args, ARG_MAX_OUTPUT, args.max_output, "exec.max_output")?;
            let timeout_ms =
                req_u64_if_present(args, ARG_TIMEOUT_MS, args.timeout_ms, "exec.timeout_ms")?;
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
            let background = if (args.seen_mask & ARG_BACKGROUND) != 0 {
                args.background
                    .ok_or_else(|| "exec.background must be a boolean".to_owned())?
            } else {
                false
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
                background,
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
