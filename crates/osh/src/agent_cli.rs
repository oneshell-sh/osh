//! CLI parsing and dispatch for host-only `osh mcp`.

mod help;

use osh_core::{DialectId, SmallBytes};
use osh_state::ExecPolicy;

use crate::agent_exec::{
    AgentSessionConfig, DEFAULT_MAX_JOB_OUTPUT, DEFAULT_MAX_OUTPUT, TruncateMode,
};
use crate::agent_mcp::{run_mcp_server, run_mcp_server_and_exit};
use crate::cli::CliError;

/// Parsed host-only `osh mcp` subcommand.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum McpCommand {
    Help(&'static str),
    Serve { session: Box<AgentSessionConfig> },
}

fn cli_err(msg: impl Into<String>) -> CliError {
    CliError {
        message: msg.into(),
        exit_code: 2,
    }
}

/// Resolves an exact agent shell name (`zsh`, `bash`, `sh`, or `dash`) via
/// [`crate::invocation::resolve_applet`].
pub(crate) fn resolve_agent_shell(raw: &str) -> Result<(DialectId, String), String> {
    if !matches!(raw, "zsh" | "bash" | "sh" | "dash") {
        return Err(format!(
            "invalid shell '{raw}': expected zsh, bash, sh, or dash"
        ));
    }
    let id = crate::invocation::resolve_applet(raw.as_bytes()).map_err(|e| e.message)?;
    Ok((id.dialect, raw.to_owned()))
}

fn parse_env_pair(raw: &str) -> Result<(SmallBytes, SmallBytes), CliError> {
    let Some(eq) = raw.find('=') else {
        return Err(cli_err(format!("--env: expected KEY=VAL, got '{raw}'")));
    };
    let key = &raw[..eq];
    if key.is_empty() {
        return Err(cli_err(format!("--env: empty variable name in '{raw}'")));
    }
    Ok((SmallBytes::from(key), SmallBytes::from(&raw[eq + 1..])))
}

fn next_arg(args: &[SmallBytes], idx: &mut usize, flag: &str) -> Result<String, CliError> {
    *idx += 1;
    let Some(val) = args.get(*idx) else {
        return Err(cli_err(format!("{flag}: option requires an argument")));
    };
    Ok(String::from_utf8_lossy(val.as_bytes()).into_owned())
}

fn take_flag_value(
    args: &[SmallBytes],
    idx: &mut usize,
    arg: &str,
    flag: &str,
) -> Result<Option<String>, CliError> {
    if arg == flag {
        return next_arg(args, idx, flag).map(Some);
    }
    if let Some(rest) = arg.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
        if rest.is_empty() {
            return Err(cli_err(format!(
                "{flag}: option requires a non-empty value"
            )));
        }
        return Ok(Some(rest.to_owned()));
    }
    Ok(None)
}

/// Parses `osh mcp [zsh|bash|sh|dash] [OPTIONS]` starting with `raw_args[1]`.
///
/// # Errors
///
/// Returns [`CliError`] with exit code `2` on unknown options, missing arguments,
/// empty `--flag=`, removed `--dialect`, disallowed `-c`/`--file`, or invalid shell/numeric/env values.
pub fn parse_mcp_args(raw_args: &[SmallBytes]) -> Result<McpCommand, CliError> {
    let (dialect, shell, mut idx) = match raw_args.get(2) {
        Some(first) if !first.as_bytes().starts_with(b"-") => {
            let raw = String::from_utf8_lossy(first.as_bytes());
            let (d, s) = resolve_agent_shell(&raw).map_err(cli_err)?;
            (d, s, 3usize)
        }
        _ => (DialectId::Bash, "bash".to_owned(), 2usize),
    };
    let mut cwd: Option<String> = None;
    let mut max_output = DEFAULT_MAX_OUTPUT;
    let mut max_job_output = DEFAULT_MAX_JOB_OUTPUT;
    let mut max_response_bytes = 0usize;
    let mut timeout_ms = 0u64;
    let mut truncate = TruncateMode::Middle;
    let mut jit_enabled = true;
    let mut clear_env = false;
    let mut env_overrides: Vec<(SmallBytes, SmallBytes)> = Vec::new();
    let mut audit_log: Option<String> = None;
    let mut policy = ExecPolicy::default();

    while idx < raw_args.len() {
        let arg = String::from_utf8_lossy(raw_args[idx].as_bytes()).into_owned();
        if matches!(arg.as_str(), "--help" | "-h") {
            return Ok(McpCommand::Help(help::MCP_HELP));
        }
        if arg == "--dialect" || arg.starts_with("--dialect=") {
            return Err(cli_err(
                "--dialect is removed; pass 'shell' per MCP tool call or optionally as 'osh mcp <shell> ...'",
            ));
        }
        if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--allow-cmd")? {
            policy.allow_cmds.push(SmallBytes::from(val));
        } else if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--deny-cmd")? {
            policy.deny_cmds.push(SmallBytes::from(val));
        } else if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--allow-write-dir")? {
            policy.allow_write_dirs.push(SmallBytes::from(val));
        } else if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--cwd")? {
            cwd = Some(val);
        } else if let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--max-output")? {
            max_output = raw
                .parse::<usize>()
                .map_err(|_| cli_err(format!("--max-output: invalid byte count '{raw}'")))?;
        } else if let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--max-job-output")? {
            max_job_output = raw
                .parse::<usize>()
                .map_err(|_| cli_err(format!("--max-job-output: invalid byte count '{raw}'")))?;
        } else if let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--max-response-bytes")?
        {
            let cap = raw.parse::<usize>().map_err(|_| {
                cli_err(format!("--max-response-bytes: invalid byte count '{raw}'"))
            })?;
            if cap != 0 && cap < 256 {
                return Err(cli_err(
                    "--max-response-bytes must be 0 or at least 256",
                ));
            }
            max_response_bytes = cap;
        } else if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--audit-log")? {
            audit_log = Some(val);
        } else if let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--timeout-ms")? {
            timeout_ms = raw
                .parse::<u64>()
                .map_err(|_| cli_err(format!("--timeout-ms: invalid duration '{raw}'")))?;
        } else if let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--truncate")? {
            truncate = TruncateMode::parse_str(&raw).ok_or_else(|| {
                cli_err(format!(
                    "--truncate: invalid mode '{raw}': expected head, tail, or middle"
                ))
            })?;
        } else if let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--env")? {
            env_overrides.push(parse_env_pair(&raw)?);
        } else {
            match arg.as_str() {
                "--no-external" => policy.no_external = true,
                "--no-write-redir" => policy.no_write_redir = true,
                "--no-network" => policy.no_network = true,
                "--no-jit" => jit_enabled = false,
                "--clear-env" => clear_env = true,
                other => {
                    return Err(cli_err(format!("mcp: unknown option '{other}'")));
                }
            }
        }
        idx += 1;
    }

    if audit_log.is_none() {
        audit_log = std::env::var("OSH_MCP_AUDIT_LOG")
            .ok()
            .filter(|s| !s.is_empty());
    }

    Ok(McpCommand::Serve {
        session: Box::new(AgentSessionConfig {
            dialect,
            shell,
            cwd,
            max_output,
            max_job_output,
            max_response_bytes,
            timeout_ms,
            truncate,
            jit_enabled,
            clear_env,
            env_overrides,
            audit_log,
            policy,
        }),
    })
}

/// Executes a parsed [`McpCommand`] and returns its process exit code.
#[must_use]
pub fn run_mcp_command(cmd: McpCommand) -> i32 {
    match cmd {
        McpCommand::Help(text) => {
            print!("{text}");
            0
        }
        McpCommand::Serve { session } => run_mcp_server(&session),
    }
}

/// Executes a parsed [`McpCommand`] and exits immediately for host CLI fast paths.
pub fn run_mcp_command_and_exit(cmd: McpCommand) -> ! {
    match cmd {
        McpCommand::Serve { session } => run_mcp_server_and_exit(&session),
        other => std::process::exit(run_mcp_command(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<SmallBytes> {
        items.iter().map(|&s| SmallBytes::from(s)).collect()
    }

    #[test]
    fn parses_valid_mcp_variants_and_help() {
        assert!(matches!(
            parse_mcp_args(&args(&["osh", "mcp", "--help"])),
            Ok(McpCommand::Help(_))
        ));
        assert!(matches!(
            parse_mcp_args(&args(&["osh", "mcp", "-h"])),
            Ok(McpCommand::Help(_))
        ));
        assert!(matches!(
            parse_mcp_args(&args(&["osh", "mcp", "bash", "--help"])),
            Ok(McpCommand::Help(_))
        ));
        assert!(matches!(
            parse_mcp_args(&args(&["osh", "mcp", "zsh", "-h"])),
            Ok(McpCommand::Help(_))
        ));

        let default_cmd = parse_mcp_args(&args(&["osh", "mcp"])).expect("default mcp");
        match default_cmd {
            McpCommand::Serve { session } => {
                assert_eq!(session.shell, "bash");
                assert_eq!(session.dialect, DialectId::Bash);
                assert_eq!(session.max_job_output, DEFAULT_MAX_JOB_OUTPUT);
                assert_eq!(session.truncate, TruncateMode::Middle);
            }
            McpCommand::Help(_) => panic!("expected serve"),
        }

        let full = parse_mcp_args(&args(&[
            "osh",
            "mcp",
            "zsh",
            "--cwd=/tmp",
            "--max-output=256",
            "--max-job-output=1024",
            "--timeout-ms=500",
            "--truncate=tail",
            "--no-jit",
            "--clear-env",
            "--env=K=V",
            "--env",
            "A=B",
            "--no-external",
            "--no-write-redir",
            "--no-network",
            "--allow-cmd=echo",
            "--deny-cmd=rm",
            "--allow-write-dir=/tmp",
        ]))
        .expect("full mcp args");
        match full {
            McpCommand::Serve { session } => {
                assert_eq!(session.shell, "zsh");
                assert_eq!(session.dialect, DialectId::Zsh);
                assert_eq!(session.cwd.as_deref(), Some("/tmp"));
                assert_eq!(session.max_output, 256);
                assert_eq!(session.max_job_output, 1024);
                assert_eq!(session.timeout_ms, 500);
                assert_eq!(session.truncate, TruncateMode::Tail);
                assert!(!session.jit_enabled);
                assert!(session.clear_env);
                assert_eq!(session.env_overrides.len(), 2);
                assert!(session.policy.no_external);
                assert!(session.policy.no_write_redir);
                assert!(session.policy.no_network);
                assert_eq!(session.policy.allow_cmds, vec![SmallBytes::from("echo")]);
                assert_eq!(session.policy.deny_cmds, vec![SmallBytes::from("rm")]);
                assert_eq!(
                    session.policy.allow_write_dirs,
                    vec![SmallBytes::from("/tmp")]
                );
            }
            McpCommand::Help(_) => panic!("expected serve"),
        }
    }

    #[test]
    fn rejects_dialect_and_invalid_mcp_flags() {
        for bad in [
            &["osh", "mcp", "--dialect", "bash"][..],
            &["osh", "mcp", "--dialect=bash"],
            &["osh", "mcp", "--dialect="],
            &["osh", "mcp", "--dialect"],
            &["osh", "mcp", "zsh", "--dialect", "bash"],
        ] {
            let err = parse_mcp_args(&args(bad)).expect_err("expected --dialect error");
            assert_eq!(err.exit_code, 2, "unexpected exit code for {bad:?}");
            assert_eq!(
                err.message,
                "--dialect is removed; pass 'shell' per MCP tool call or optionally as 'osh mcp <shell> ...'"
            );
        }

        for bad in [
            &["osh", "mcp", "fish"][..],
            &["osh", "mcp", "BASH"],
            &["osh", "mcp", "rbash"],
            &["osh", "mcp", "ksh"],
            &["osh", "mcp", ""],
            &["osh", "mcp", "bash", "zsh"],
            &["osh", "mcp", "-c", "echo hi"],
            &["osh", "mcp", "--file", "a.sh"],
            &["osh", "mcp", "--file=a.sh"],
            &["osh", "mcp", "--max-output=-1"],
            &["osh", "mcp", "--max-output=nope"],
            &["osh", "mcp", "--max-output="],
            &["osh", "mcp", "--max-output"],
            &["osh", "mcp", "--max-job-output=-1"],
            &["osh", "mcp", "--max-job-output=nope"],
            &["osh", "mcp", "--max-job-output="],
            &["osh", "mcp", "--max-job-output"],
            &["osh", "mcp", "--max-response-bytes=1"],
            &["osh", "mcp", "--max-response-bytes=255"],
            &["osh", "mcp", "--max-response-bytes=nope"],
            &["osh", "mcp", "--max-response-bytes="],
            &["osh", "mcp", "--audit-log="],
            &["osh", "mcp", "--timeout-ms=-1"],
            &["osh", "mcp", "--timeout-ms=nope"],
            &["osh", "mcp", "--truncate=bogus"],
            &["osh", "mcp", "--env=NOEQ"],
            &["osh", "mcp", "--env==val"],
            &["osh", "mcp", "--cwd="],
            &["osh", "mcp", "--unknown"],
        ] {
            let err = parse_mcp_args(&args(bad)).expect_err("expected error");
            assert_eq!(err.exit_code, 2, "unexpected exit code for {bad:?}");
        }
    }

    #[test]
    fn parses_response_cap_and_audit_log_flags() {
        let cmd = parse_mcp_args(&args(&[
            "osh",
            "mcp",
            "--max-response-bytes",
            "2048",
            "--audit-log=/tmp/osh-audit.jsonl",
        ]))
        .expect("parse");
        match cmd {
            McpCommand::Serve { session } => {
                assert_eq!(session.max_response_bytes, 2048);
                assert_eq!(session.audit_log.as_deref(), Some("/tmp/osh-audit.jsonl"));
            }
            McpCommand::Help(_) => panic!("expected serve"),
        }
        let err = parse_mcp_args(&args(&["osh", "mcp", "--max-response-bytes=100"]))
            .expect_err("expected min cap error");
        assert_eq!(err.exit_code, 2);
        assert!(err.message.contains("at least 256"));
    }

    #[test]
    fn run_mcp_command_handles_help() {
        assert_eq!(run_mcp_command(McpCommand::Help("ok")), 0);
    }
}
