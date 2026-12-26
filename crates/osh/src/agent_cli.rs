//! CLI parsing and dispatch for host-only `osh inspect`, `osh exec`, and `osh agent`.

use std::io::Read;

use osh_core::{DialectId, SmallBytes};
use osh_state::ExecPolicy;

use crate::agent_exec::{AgentSessionConfig, DEFAULT_MAX_OUTPUT, run_agent_server, run_exec_cli};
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

fn next_arg(args: &[SmallBytes], idx: &mut usize, flag: &str) -> Result<String, CliError> {
    *idx += 1;
    let Some(val) = args.get(*idx) else {
        return Err(cli_err(format!("{flag}: option requires an argument")));
    };
    Ok(String::from_utf8_lossy(val.as_bytes()).into_owned())
}

/// Parses `osh inspect|exec|agent ...` arguments starting with `raw_args[1]`.
///
/// # Errors
///
/// Returns [`CliError`] with exit code `2` on unknown options, missing arguments,
/// invalid dialect/numeric values, or conflicting `-c` and `--file` inputs.
pub fn parse_agent_args(raw_args: &[SmallBytes]) -> Result<AgentCommand, CliError> {
    let sub = raw_args
        .get(1)
        .map(SmallBytes::as_bytes)
        .unwrap_or_default();
    let is_inspect = sub == b"inspect";
    let is_exec = sub == b"exec";
    let is_agent = sub == b"agent";

    let mut dialect = DialectId::Bash;
    let mut dialect_label = "bash".to_owned();
    let mut cwd: Option<String> = None;
    let mut max_output = DEFAULT_MAX_OUTPUT;
    let mut jit_enabled = true;
    let mut policy = ExecPolicy::default();
    let mut cmd_arg: Option<String> = None;
    let mut file_arg: Option<String> = None;

    let mut idx = 2usize;
    while idx < raw_args.len() {
        let arg = String::from_utf8_lossy(raw_args[idx].as_bytes()).into_owned();
        match arg.as_str() {
            "--dialect" => {
                let val = next_arg(raw_args, &mut idx, "--dialect")?;
                let (d, label) = parse_dialect_flag(&val)?;
                dialect = d;
                dialect_label = label;
            }
            "--no-external" => policy.no_external = true,
            "--no-write-redir" => policy.no_write_redir = true,
            "--no-network" => policy.no_network = true,
            "--allow-cmd" => {
                let val = next_arg(raw_args, &mut idx, "--allow-cmd")?;
                policy.allow_cmds.push(SmallBytes::from(val));
            }
            "--deny-cmd" => {
                let val = next_arg(raw_args, &mut idx, "--deny-cmd")?;
                policy.deny_cmds.push(SmallBytes::from(val));
            }
            "--cwd" if is_exec || is_agent => {
                cwd = Some(next_arg(raw_args, &mut idx, "--cwd")?);
            }
            "--max-output" if is_exec || is_agent => {
                let raw = next_arg(raw_args, &mut idx, "--max-output")?;
                max_output = raw
                    .parse::<usize>()
                    .map_err(|_| cli_err(format!("--max-output: invalid byte count '{raw}'")))?;
            }
            "--no-jit" if is_exec || is_agent => {
                jit_enabled = false;
            }
            "-c" if is_inspect || is_exec => {
                if cmd_arg.is_some() {
                    return Err(cli_err("-c specified more than once"));
                }
                cmd_arg = Some(next_arg(raw_args, &mut idx, "-c")?);
            }
            "--file" if is_inspect || is_exec => {
                if file_arg.is_some() {
                    return Err(cli_err("--file specified more than once"));
                }
                file_arg = Some(next_arg(raw_args, &mut idx, "--file")?);
            }
            other if other.starts_with("--dialect=") => {
                let (d, label) = parse_dialect_flag(&other["--dialect=".len()..])?;
                dialect = d;
                dialect_label = label;
            }
            other if other.starts_with("--allow-cmd=") => {
                policy
                    .allow_cmds
                    .push(SmallBytes::from(&other["--allow-cmd=".len()..]));
            }
            other if other.starts_with("--deny-cmd=") => {
                policy
                    .deny_cmds
                    .push(SmallBytes::from(&other["--deny-cmd=".len()..]));
            }
            other if (is_exec || is_agent) && other.starts_with("--cwd=") => {
                cwd = Some(other["--cwd=".len()..].to_owned());
            }
            other if (is_exec || is_agent) && other.starts_with("--max-output=") => {
                let raw = &other["--max-output=".len()..];
                max_output = raw
                    .parse::<usize>()
                    .map_err(|_| cli_err(format!("--max-output: invalid byte count '{raw}'")))?;
            }
            other if (is_inspect || is_exec) && other.starts_with("--file=") => {
                if file_arg.is_some() {
                    return Err(cli_err("--file specified more than once"));
                }
                file_arg = Some(other["--file=".len()..].to_owned());
            }
            other => {
                let name = String::from_utf8_lossy(sub);
                return Err(cli_err(format!("{name}: unknown option '{other}'")));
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
                jit_enabled,
                policy,
            },
        });
    }

    let input = match (cmd_arg, file_arg) {
        (Some(_), Some(_)) => {
            return Err(cli_err("cannot specify both -c and --file"));
        }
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
                jit_enabled,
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
