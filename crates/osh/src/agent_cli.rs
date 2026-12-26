//! CLI parsing and dispatch for host-only `osh inspect`, `osh exec`, and `osh agent`.

mod help;

use std::io::Read;

use osh_core::{DialectId, SmallBytes};
use osh_state::ExecPolicy;

use crate::agent_exec::{
    AgentSessionConfig, DEFAULT_MAX_OUTPUT, TruncateMode, run_agent_server,
    run_agent_server_and_exit, run_exec_cli, run_exec_cli_and_exit,
};
use crate::agent_inspect::inspect_source;
use crate::cli::CliError;

/// Source script input for `osh inspect` and `osh exec`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum AgentInput {
    Command(String),
    File(String),
    Stdin,
}

/// Parsed host-only agent subcommand.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum AgentCommand {
    Help(&'static str),
    Inspect {
        dialect: DialectId,
        dialect_label: String,
        policy: ExecPolicy,
        input: AgentInput,
    },
    Exec {
        session: AgentSessionConfig,
        input: AgentInput,
    },
    Agent {
        session: AgentSessionConfig,
    },
}

fn cli_err(msg: impl Into<String>) -> CliError {
    CliError {
        message: msg.into(),
        exit_code: 2,
    }
}

fn parse_dialect_flag(raw: &str) -> Result<(DialectId, String), CliError> {
    match raw {
        "zsh" => Ok((DialectId::Zsh, "zsh".to_owned())),
        "bash" => Ok((DialectId::Bash, "bash".to_owned())),
        "sh" => Ok((DialectId::Posix, "sh".to_owned())),
        "dash" => Ok((DialectId::Posix, "dash".to_owned())),
        other => Err(cli_err(format!(
            "invalid dialect '{other}': expected zsh, bash, sh, or dash"
        ))),
    }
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

/// Parses `osh inspect|exec|agent ...` arguments starting with `raw_args[1]`.
///
/// # Errors
///
/// Returns [`CliError`] with exit code `2` on unknown options, missing arguments,
/// empty `--flag=`, invalid dialect/numeric/env values, or conflicting `-c` and `--file` inputs.
pub fn parse_agent_args(raw_args: &[SmallBytes]) -> Result<AgentCommand, CliError> {
    let sub = raw_args
        .get(1)
        .map(SmallBytes::as_bytes)
        .unwrap_or_default();
    let is_inspect = sub == b"inspect";
    let is_exec = sub == b"exec";
    let is_agent = sub == b"agent";
    let help_text = if is_inspect {
        help::INSPECT_HELP
    } else if is_exec {
        help::EXEC_HELP
    } else {
        help::AGENT_HELP
    };

    let mut dialect = DialectId::Bash;
    let mut dialect_label = "bash".to_owned();
    let mut cwd: Option<String> = None;
    let mut max_output = DEFAULT_MAX_OUTPUT;
    let mut timeout_ms = 0u64;
    let mut truncate = TruncateMode::Head;
    let mut jit_enabled = true;
    let mut clear_env = false;
    let mut env_overrides: Vec<(SmallBytes, SmallBytes)> = Vec::new();
    let mut policy = ExecPolicy::default();
    let mut cmd_arg: Option<String> = None;
    let mut file_arg: Option<String> = None;

    let mut idx = 2usize;
    while idx < raw_args.len() {
        let arg = String::from_utf8_lossy(raw_args[idx].as_bytes()).into_owned();
        if matches!(arg.as_str(), "--help" | "-h") {
            return Ok(AgentCommand::Help(help_text));
        }
        if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--dialect")? {
            let (d, label) = parse_dialect_flag(&val)?;
            dialect = d;
            dialect_label = label;
        } else if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--allow-cmd")? {
            policy.allow_cmds.push(SmallBytes::from(val));
        } else if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--deny-cmd")? {
            policy.deny_cmds.push(SmallBytes::from(val));
        } else if let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--allow-write-dir")? {
            policy.allow_write_dirs.push(SmallBytes::from(val));
        } else if (is_exec || is_agent)
            && let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--cwd")?
        {
            cwd = Some(val);
        } else if (is_exec || is_agent)
            && let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--max-output")?
        {
            max_output = raw
                .parse::<usize>()
                .map_err(|_| cli_err(format!("--max-output: invalid byte count '{raw}'")))?;
        } else if (is_exec || is_agent)
            && let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--timeout-ms")?
        {
            timeout_ms = raw
                .parse::<u64>()
                .map_err(|_| cli_err(format!("--timeout-ms: invalid duration '{raw}'")))?;
        } else if (is_exec || is_agent)
            && let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--truncate")?
        {
            truncate = TruncateMode::parse_str(&raw).ok_or_else(|| {
                cli_err(format!(
                    "--truncate: invalid mode '{raw}': expected head, tail, or middle"
                ))
            })?;
        } else if (is_exec || is_agent)
            && let Some(raw) = take_flag_value(raw_args, &mut idx, &arg, "--env")?
        {
            env_overrides.push(parse_env_pair(&raw)?);
        } else if (is_inspect || is_exec)
            && let Some(val) = take_flag_value(raw_args, &mut idx, &arg, "--file")?
        {
            if file_arg.is_some() {
                return Err(cli_err("--file specified more than once"));
            }
            file_arg = Some(val);
        } else {
            match arg.as_str() {
                "--no-external" => policy.no_external = true,
                "--no-write-redir" => policy.no_write_redir = true,
                "--no-network" => policy.no_network = true,
                "--no-jit" if is_exec || is_agent => jit_enabled = false,
                "--clear-env" if is_exec || is_agent => clear_env = true,
                "-c" if is_inspect || is_exec => {
                    if cmd_arg.is_some() {
                        return Err(cli_err("-c specified more than once"));
                    }
                    cmd_arg = Some(next_arg(raw_args, &mut idx, "-c")?);
                }
                other => {
                    let name = String::from_utf8_lossy(sub);
                    return Err(cli_err(format!("{name}: unknown option '{other}'")));
                }
            }
        }
        idx += 1;
    }

    if is_agent {
        return Ok(AgentCommand::Agent {
            session: AgentSessionConfig {
                dialect,
                dialect_label,
                cwd,
                max_output,
                timeout_ms,
                truncate,
                jit_enabled,
                clear_env,
                env_overrides,
                policy,
            },
        });
    }

    let input = match (cmd_arg, file_arg) {
        (Some(_), Some(_)) => return Err(cli_err("cannot specify both -c and --file")),
        (Some(c), None) => AgentInput::Command(c),
        (None, Some(f)) => AgentInput::File(f),
        (None, None) => AgentInput::Stdin,
    };

    if is_inspect {
        Ok(AgentCommand::Inspect {
            dialect,
            dialect_label,
            policy,
            input,
        })
    } else {
        Ok(AgentCommand::Exec {
            session: AgentSessionConfig {
                dialect,
                dialect_label,
                cwd,
                max_output,
                timeout_ms,
                truncate,
                jit_enabled,
                clear_env,
                env_overrides,
                policy,
            },
            input,
        })
    }
}

fn read_input_bytes(input: &AgentInput) -> Result<Vec<u8>, String> {
    match input {
        AgentInput::Command(s) => Ok(s.as_bytes().to_vec()),
        AgentInput::File(path) => {
            std::fs::read(path).map_err(|e| format!("cannot read '{path}': {e}"))
        }
        AgentInput::Stdin => {
            let mut buf = Vec::new();
            std::io::stdin()
                .read_to_end(&mut buf)
                .map_err(|e| format!("cannot read stdin: {e}"))?;
            Ok(buf)
        }
    }
}

/// Executes a parsed [`AgentCommand`] and returns its process exit code.
#[must_use]
pub fn run_agent_command(cmd: AgentCommand) -> i32 {
    match cmd {
        AgentCommand::Help(text) => {
            print!("{text}");
            0
        }
        AgentCommand::Inspect {
            dialect,
            dialect_label,
            policy,
            input,
        } => {
            let source = match read_input_bytes(&input) {
                Ok(b) => b,
                Err(msg) => {
                    eprintln!("osh: {msg}");
                    return 2;
                }
            };
            let report = inspect_source(&source, dialect, &dialect_label, &policy);
            println!("{}", report.to_json());
            if report.ok && report.policy.allowed {
                0
            } else {
                1
            }
        }
        AgentCommand::Exec { session, input } => {
            let source = match read_input_bytes(&input) {
                Ok(b) => b,
                Err(msg) => {
                    eprintln!("osh: {msg}");
                    return 2;
                }
            };
            let text = String::from_utf8_lossy(&source);
            run_exec_cli(&session, &text)
        }
        AgentCommand::Agent { session } => run_agent_server(&session),
    }
}

/// Executes a parsed [`AgentCommand`] and exits immediately for host CLI fast paths.
pub fn run_agent_command_and_exit(cmd: AgentCommand) -> ! {
    match cmd {
        AgentCommand::Exec { session, input } => {
            let source = match read_input_bytes(&input) {
                Ok(b) => b,
                Err(msg) => {
                    eprintln!("osh: {msg}");
                    std::process::exit(2);
                }
            };
            let text = String::from_utf8_lossy(&source);
            run_exec_cli_and_exit(&session, &text)
        }
        AgentCommand::Agent { session } => run_agent_server_and_exit(&session),
        other => std::process::exit(run_agent_command(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<SmallBytes> {
        items.iter().map(|&s| SmallBytes::from(s)).collect()
    }

    #[test]
    fn parses_valid_variants_and_help() {
        assert!(matches!(
            parse_agent_args(&args(&["osh", "inspect", "--help"])),
            Ok(AgentCommand::Help(_))
        ));
        assert!(matches!(
            parse_agent_args(&args(&["osh", "exec", "-h"])),
            Ok(AgentCommand::Help(_))
        ));
        assert!(matches!(
            parse_agent_args(&args(&["osh", "agent", "--help"])),
            Ok(AgentCommand::Help(_))
        ));

        let cmd = parse_agent_args(&args(&[
            "osh",
            "exec",
            "--dialect=zsh",
            "--cwd=/tmp",
            "--max-output=128",
            "--timeout-ms=500",
            "--truncate=middle",
            "--no-jit",
            "--clear-env",
            "--env=K=V",
            "--no-external",
            "--no-write-redir",
            "--no-network",
            "--allow-cmd=echo",
            "--deny-cmd=rm",
            "--allow-write-dir=/tmp",
            "-c",
            "echo hi",
        ]))
        .expect("valid exec args");
        assert!(matches!(cmd, AgentCommand::Exec { .. }));

        let ins_file = parse_agent_args(&args(&["osh", "inspect", "--file=/tmp/a.sh"]))
            .expect("valid inspect file");
        assert!(matches!(
            ins_file,
            AgentCommand::Inspect {
                input: AgentInput::File(_),
                ..
            }
        ));

        let ins_stdin = parse_agent_args(&args(&["osh", "inspect"])).expect("valid inspect stdin");
        assert!(matches!(
            ins_stdin,
            AgentCommand::Inspect {
                input: AgentInput::Stdin,
                ..
            }
        ));
    }

    #[test]
    fn rejects_invalid_flags_and_values() {
        for bad in [
            &["osh", "inspect", "--dialect=fish"][..],
            &["osh", "inspect", "--dialect="],
            &["osh", "inspect", "--dialect"],
            &["osh", "inspect", "-c", "a", "-c", "b"],
            &["osh", "inspect", "--file", "a", "--file", "b"],
            &["osh", "inspect", "-c", "a", "--file", "b"],
            &["osh", "exec", "--max-output=nope"],
            &["osh", "exec", "--timeout-ms=nope"],
            &["osh", "exec", "--truncate=bogus"],
            &["osh", "exec", "--env=NOEQ"],
            &["osh", "exec", "--env==val"],
            &["osh", "exec", "--unknown"],
            &["osh", "agent", "-c", "echo hi"],
        ] {
            let err = parse_agent_args(&args(bad)).expect_err("expected error");
            assert_eq!(err.exit_code, 2, "unexpected exit code for {bad:?}");
        }
    }

    #[test]
    fn run_agent_command_handles_help_and_missing_file() {
        assert_eq!(run_agent_command(AgentCommand::Help("ok")), 0);
        assert_eq!(
            run_agent_command(AgentCommand::Inspect {
                dialect: DialectId::Bash,
                dialect_label: "bash".to_owned(),
                policy: ExecPolicy::default(),
                input: AgentInput::File("/nonexistent/osh_agent_test_missing.sh".to_owned()),
            }),
            2
        );
        assert_eq!(
            run_agent_command(AgentCommand::Exec {
                session: AgentSessionConfig {
                    dialect: DialectId::Bash,
                    dialect_label: "bash".to_owned(),
                    cwd: None,
                    max_output: DEFAULT_MAX_OUTPUT,
                    timeout_ms: 0,
                    truncate: TruncateMode::Head,
                    jit_enabled: true,
                    clear_env: false,
                    env_overrides: Vec::new(),
                    policy: ExecPolicy::default(),
                },
                input: AgentInput::File("/nonexistent/osh_agent_test_missing.sh".to_owned()),
            }),
            2
        );
    }
}
