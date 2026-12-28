//! CLI argument parsing and help text for `osh setup`.

use std::path::PathBuf;

use osh_core::SmallBytes;

use crate::cli::CliError;
use crate::login_shell::LoginDialect;

use super::mcp_clients::McpClient;

/// Options accepted by the top-level `osh setup` wizard.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct SetupOptions {
    pub dialect: Option<LoginDialect>,
    pub apply_path: bool,
    pub apply_login_shell: bool,
    pub no_shims: bool,
    pub no_smoke: bool,
    pub mcp_clients: Vec<McpClient>,
    pub mcp_all_detected: bool,
    pub install_skill: Option<Option<PathBuf>>,
    pub yes: bool,
    pub no_input: bool,
    pub dry_run: bool,
}

impl SetupOptions {
    pub(super) fn has_explicit_apply_flags(&self) -> bool {
        self.apply_path
            || self.apply_login_shell
            || !self.mcp_clients.is_empty()
            || self.mcp_all_detected
            || self.install_skill.is_some()
    }
}

/// Action selected by `osh setup [status|mcp|snippet|undo]`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum SetupAction {
    Wizard(SetupOptions),
    Status,
    Mcp {
        clients: Vec<McpClient>,
        all_detected: bool,
        print_only: bool,
        dry_run: bool,
    },
    Snippet {
        dialect: Option<LoginDialect>,
    },
    Undo {
        include_mcp: bool,
        dry_run: bool,
    },
    Help,
}

pub(super) const SETUP_HELP: &str = "\
Usage: osh setup [OPTIONS]
       osh setup status
       osh setup mcp [--all|<client>...] [--print] [--dry-run]
       osh setup snippet [--shell zsh|bash]
       osh setup undo [--mcp] [--dry-run]

Guided, idempotent setup for OneShell (osh). Uses reversible Tier A activation
(managed shell PATH block) by default and never changes your login shell unless
explicitly requested and confirmed.

Options:
  --shell <zsh|bash>    Target shell dialect (default: auto-detected from $SHELL)
  --path                Add/update managed `# >>> osh >>>` PATH block in shell RC
  --login-shell         Run `osh login-shell set <dialect>` (requires confirmation)
  --no-shims            Skip installing multicall shims
  --no-smoke            Skip `<shim> -lic 'exit 0'` smoke test
  --mcp <client|all>    Configure osh mcp (claude, codex, cursor, antigravity, opencode)
  --skill [dir]         Install bundled Agent Skill (default: ~/.agents/skills/osh)
  -y, --yes             Accept Tier A defaults non-interactively (never triggers chsh)
  --no-input            Disable interactive prompts (fail if choices are required)
  --dry-run             Preview planned changes without writing files
  -h, --help            Show this help message and exit
";

fn parse_dialect(raw: &str) -> Result<LoginDialect, CliError> {
    match raw.to_ascii_lowercase().as_str() {
        "zsh" => Ok(LoginDialect::Zsh),
        "bash" => Ok(LoginDialect::Bash),
        other => Err(CliError {
            message: format!("setup: unsupported shell '{other}' (expected 'zsh' or 'bash')"),
            exit_code: 2,
        }),
    }
}

fn push_mcp_target(
    raw: &str,
    clients: &mut Vec<McpClient>,
    all_detected: &mut bool,
) -> Result<(), CliError> {
    if raw.eq_ignore_ascii_case("all") {
        *all_detected = true;
        return Ok(());
    }
    let Some(client) = McpClient::parse(raw) else {
        return Err(CliError {
            message: format!(
                "setup: unknown MCP client '{raw}' (expected claude, codex, cursor, antigravity, opencode, or all)"
            ),
            exit_code: 2,
        });
    };
    if !clients.contains(&client) {
        clients.push(client);
    }
    Ok(())
}

/// Parses arguments for `osh setup`.
///
/// # Errors
///
/// Returns [`CliError`] with exit code `2` on invalid subcommands, flags, or values.
pub fn parse_setup_args(raw_args: &[SmallBytes]) -> Result<SetupAction, CliError> {
    let args = &raw_args[2.min(raw_args.len())..];
    match args.first().map(SmallBytes::as_bytes) {
        Some(b"help" | b"-h" | b"--help") => {
            if args.len() > 1 {
                return Err(CliError {
                    message: "setup help takes no arguments".to_owned(),
                    exit_code: 2,
                });
            }
            Ok(SetupAction::Help)
        }
        Some(b"status") => {
            if args.len() > 1 {
                return Err(CliError {
                    message: "setup status takes no arguments".to_owned(),
                    exit_code: 2,
                });
            }
            Ok(SetupAction::Status)
        }
        Some(b"mcp") => parse_mcp_subcmd(&args[1..]),
        Some(b"snippet") => parse_snippet_subcmd(&args[1..]),
        Some(b"undo") => parse_undo_subcmd(&args[1..]),
        _ => parse_wizard_args(args),
    }
}

fn parse_mcp_subcmd(args: &[SmallBytes]) -> Result<SetupAction, CliError> {
    let mut clients = Vec::new();
    let mut all_detected = false;
    let mut print_only = false;
    let mut dry_run = false;
    for arg in args {
        let s = String::from_utf8_lossy(arg.as_bytes());
        match s.as_ref() {
            "--all" => all_detected = true,
            "--print" => print_only = true,
            "--dry-run" => dry_run = true,
            "-h" | "--help" => return Ok(SetupAction::Help),
            other if other.starts_with('-') => {
                return Err(CliError {
                    message: format!("setup mcp: unknown option '{other}'"),
                    exit_code: 2,
                });
            }
            name => push_mcp_target(name, &mut clients, &mut all_detected)?,
        }
    }
    if clients.is_empty() && !all_detected && !print_only {
        all_detected = true;
    }
    Ok(SetupAction::Mcp {
        clients,
        all_detected,
        print_only,
        dry_run,
    })
}

fn parse_snippet_subcmd(args: &[SmallBytes]) -> Result<SetupAction, CliError> {
    let mut dialect = None;
    let mut i = 0;
    while i < args.len() {
        let s = String::from_utf8_lossy(args[i].as_bytes());
        if s == "--shell" {
            let Some(val) = args.get(i + 1) else {
                return Err(CliError {
                    message: "setup snippet: --shell requires 'zsh' or 'bash'".to_owned(),
                    exit_code: 2,
                });
            };
            dialect = Some(parse_dialect(&String::from_utf8_lossy(val.as_bytes()))?);
            i += 2;
        } else if let Some(val) = s.strip_prefix("--shell=") {
            dialect = Some(parse_dialect(val)?);
            i += 1;
        } else if s == "-h" || s == "--help" {
            return Ok(SetupAction::Help);
        } else {
            return Err(CliError {
                message: format!("setup snippet: unknown argument '{s}'"),
                exit_code: 2,
            });
        }
    }
    Ok(SetupAction::Snippet { dialect })
}

fn parse_undo_subcmd(args: &[SmallBytes]) -> Result<SetupAction, CliError> {
    let mut include_mcp = false;
    let mut dry_run = false;
    for arg in args {
        let s = String::from_utf8_lossy(arg.as_bytes());
        match s.as_ref() {
            "--mcp" => include_mcp = true,
            "--dry-run" => dry_run = true,
            "-h" | "--help" => return Ok(SetupAction::Help),
            other => {
                return Err(CliError {
                    message: format!("setup undo: unknown option '{other}'"),
                    exit_code: 2,
                });
            }
        }
    }
    Ok(SetupAction::Undo {
        include_mcp,
        dry_run,
    })
}

fn parse_wizard_args(args: &[SmallBytes]) -> Result<SetupAction, CliError> {
    let mut opts = SetupOptions::default();
    let mut i = 0;
    while i < args.len() {
        let s = String::from_utf8_lossy(args[i].as_bytes());
        match s.as_ref() {
            "--shell" => {
                let Some(val) = args.get(i + 1) else {
                    return Err(CliError {
                        message: "setup: --shell requires 'zsh' or 'bash'".to_owned(),
                        exit_code: 2,
                    });
                };
                opts.dialect = Some(parse_dialect(&String::from_utf8_lossy(val.as_bytes()))?);
                i += 2;
            }
            other if other.starts_with("--shell=") => {
                opts.dialect = Some(parse_dialect(&other["--shell=".len()..])?);
                i += 1;
            }
            "--path" => {
                opts.apply_path = true;
                i += 1;
            }
            "--login-shell" => {
                opts.apply_login_shell = true;
                i += 1;
            }
            "--no-shims" => {
                opts.no_shims = true;
                i += 1;
            }
            "--no-smoke" => {
                opts.no_smoke = true;
                i += 1;
            }
            "--mcp" => {
                let Some(val) = args.get(i + 1) else {
                    return Err(CliError {
                        message: "setup: --mcp requires a client name or 'all'".to_owned(),
                        exit_code: 2,
                    });
                };
                push_mcp_target(
                    &String::from_utf8_lossy(val.as_bytes()),
                    &mut opts.mcp_clients,
                    &mut opts.mcp_all_detected,
                )?;
                i += 2;
            }
            other if other.starts_with("--mcp=") => {
                push_mcp_target(
                    &other["--mcp=".len()..],
                    &mut opts.mcp_clients,
                    &mut opts.mcp_all_detected,
                )?;
                i += 1;
            }
            "--skill" => {
                if let Some(next) = args.get(i + 1)
                    && !next.as_bytes().starts_with(b"-")
                {
                    opts.install_skill = Some(Some(PathBuf::from(
                        String::from_utf8_lossy(next.as_bytes()).as_ref(),
                    )));
                    i += 2;
                } else {
                    opts.install_skill = Some(None);
                    i += 1;
                }
            }
            other if other.starts_with("--skill=") => {
                let val = &other["--skill=".len()..];
                if val.is_empty() {
                    return Err(CliError {
                        message: "setup: --skill= requires a directory path".to_owned(),
                        exit_code: 2,
                    });
                }
                opts.install_skill = Some(Some(PathBuf::from(val)));
                i += 1;
            }
            "-y" | "--yes" => {
                opts.yes = true;
                i += 1;
            }
            "--no-input" => {
                opts.no_input = true;
                i += 1;
            }
            "--dry-run" => {
                opts.dry_run = true;
                i += 1;
            }
            "-h" | "--help" => return Ok(SetupAction::Help),
            other => {
                return Err(CliError {
                    message: format!("setup: unknown option or subcommand '{other}'"),
                    exit_code: 2,
                });
            }
        }
    }
    Ok(SetupAction::Wizard(opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb(items: &[&str]) -> Vec<SmallBytes> {
        items.iter().map(|s| SmallBytes::from(*s)).collect()
    }

    #[test]
    fn parses_setup_subcommands_and_flags() {
        assert_eq!(
            parse_setup_args(&sb(&["osh", "setup", "status"])).unwrap(),
            SetupAction::Status
        );
        assert_eq!(
            parse_setup_args(&sb(&["osh", "setup", "undo", "--mcp", "--dry-run"])).unwrap(),
            SetupAction::Undo {
                include_mcp: true,
                dry_run: true
            }
        );
        assert_eq!(
            parse_setup_args(&sb(&["osh", "setup", "mcp", "--print", "claude"])).unwrap(),
            SetupAction::Mcp {
                clients: vec![McpClient::Claude],
                all_detected: false,
                print_only: true,
                dry_run: false
            }
        );
        assert_eq!(
            parse_setup_args(&sb(&[
                "osh", "setup", "--yes", "--shell", "bash", "--skill"
            ]))
            .unwrap(),
            SetupAction::Wizard(SetupOptions {
                dialect: Some(LoginDialect::Bash),
                yes: true,
                install_skill: Some(None),
                ..SetupOptions::default()
            })
        );
        assert_eq!(
            parse_setup_args(&sb(&["osh", "setup", "--mcp=codex", "--dry-run"])).unwrap(),
            SetupAction::Wizard(SetupOptions {
                mcp_clients: vec![McpClient::Codex],
                dry_run: true,
                ..SetupOptions::default()
            })
        );
        assert_eq!(
            parse_setup_args(&sb(&["osh", "setup", "snippet", "--shell=zsh"])).unwrap(),
            SetupAction::Snippet {
                dialect: Some(LoginDialect::Zsh)
            }
        );
        assert!(parse_setup_args(&sb(&["osh", "setup", "--shell", "fish"])).is_err());
        assert!(parse_setup_args(&sb(&["osh", "setup", "--mcp", "unknown"])).is_err());
    }
}
