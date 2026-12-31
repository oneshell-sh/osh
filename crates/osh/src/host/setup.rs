//! Guided onboarding command (`osh setup [status|mcp|snippet|undo]`).

mod args;
pub mod mcp_clients;
pub mod rc;
pub mod skill_doc;
pub mod ui;
mod wizard;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::invocation::resolve_shims_dir;
use crate::login_shell::{
    LoginDialect, detect_account_login_shell, detect_default_dialect, is_osh_shell_path,
};
use crate::shims::SHIM_NAMES;

use args::SETUP_HELP;
pub use args::{SetupAction, SetupOptions, parse_setup_args};
use mcp_clients::{
    ALL_MCP_CLIENTS, McpClient, McpConfigStatus, configure_client, inspect_client,
    remove_client_config, render_client_snippet,
};
use rc::{
    RcEditOutcome, find_managed_rc_files, is_standard_system_bin_dir, remove_rc_path_blocks,
    shell_single_quote, terminal_snippet,
};
use skill_doc::default_skill_path;
use ui::UiStyle;
use wizard::run_wizard;

pub(super) fn env_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(super) fn env_zdotdir() -> Option<PathBuf> {
    std::env::var_os("ZDOTDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(super) fn env_xdg_config() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn same_unix_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
            return false;
        };
        crate::invocation::file_dev_ino(&ma) == crate::invocation::file_dev_ino(&mb)
    }
    #[cfg(not(unix))]
    {
        a == b
    }
}

pub(super) fn shims_healthy(shims_dir: &Path, exe: &Path) -> bool {
    SHIM_NAMES.iter().all(|name| {
        let p = shims_dir.join(name);
        std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink())
            && same_unix_file(&p, exe)
    })
}

pub(super) fn run_smoke_test(shim: &Path) -> Result<u128, String> {
    let start = Instant::now();
    let out = Command::new(shim)
        .args(["-lic", "exit 0"])
        .output()
        .map_err(|e| format!("failed to run {}: {e}", shim.display()))?;
    let elapsed_ms = start.elapsed().as_millis();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!(
                "{} -lic 'exit 0' exited with {}",
                shim.display(),
                out.status
            )
        } else {
            format!(
                "{} -lic 'exit 0' exited with {}: {detail}",
                shim.display(),
                out.status
            )
        });
    }
    Ok(elapsed_ms)
}

fn resolve_mcp_command(exe: &Path) -> String {
    let on_path = std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|dir| {
            let cand = dir.join("osh");
            same_unix_file(&cand, exe)
        })
    });
    if on_path {
        "osh".to_owned()
    } else {
        exe.display().to_string()
    }
}

fn run_status(host_argv0: &[u8], style: UiStyle) -> i32 {
    let exe = std::env::current_exe().ok();
    let shims_dir = resolve_shims_dir(host_argv0).ok();
    let home = env_home();
    let zdotdir = env_zdotdir();
    let xdg = env_xdg_config();
    let path_env = std::env::var_os("PATH");

    println!("{}", style.bold("OneShell (osh) setup status"));
    if let (Some(e), Some(s)) = (exe.as_deref(), shims_dir.as_deref()) {
        if shims_healthy(s, e) {
            println!("  {} shims: healthy ({})", style.ok_badge(), s.display());
        } else {
            println!(
                "  {} shims: incomplete or stale ({})",
                style.warn_badge(),
                s.display()
            );
        }
    }
    if let Some(ref h) = home {
        let rcs = find_managed_rc_files(h, zdotdir.as_deref());
        if rcs.is_empty() {
            println!("  {} managed RC block: none", style.info_badge());
        } else {
            let list: Vec<String> = rcs.iter().map(|p| p.display().to_string()).collect();
            println!(
                "  {} managed RC block: {}",
                style.ok_badge(),
                list.join(", ")
            );
        }
        let skill = default_skill_path(h);
        if skill.is_file() {
            println!("  {} agent skill: {}", style.ok_badge(), skill.display());
        } else {
            println!("  {} agent skill: not installed", style.info_badge());
        }
        let mut mcp_summary = Vec::new();
        for c in ALL_MCP_CLIENTS {
            let status = inspect_client(c, h, xdg.as_deref());
            if status == McpConfigStatus::Configured {
                mcp_summary.push(format!("{}(configured)", c.slug()));
            } else if c.is_detected(h, xdg.as_deref(), path_env.as_deref()) {
                mcp_summary.push(format!("{}(detected)", c.slug()));
            }
        }
        if mcp_summary.is_empty() {
            println!("  {} mcp clients: none detected", style.info_badge());
        } else {
            println!(
                "  {} mcp clients: {}",
                style.info_badge(),
                mcp_summary.join(", ")
            );
        }
    }
    let account = detect_account_login_shell();
    let env_shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    let (shell_display, shell_candidate) = match (&account, &env_shell) {
        (Some(acc), _) => (acc.clone(), Some(acc.as_str())),
        (None, Some(env)) => (format!("{env} (from $SHELL)"), Some(env.as_str())),
        (None, None) => ("unknown".to_owned(), None),
    };
    let uses_osh = shell_candidate
        .is_some_and(|a| is_osh_shell_path(Path::new(a), exe.as_deref(), shims_dir.as_deref()));
    println!(
        "  {} login shell: {} ({})",
        style.info_badge(),
        shell_display,
        if uses_osh { "osh" } else { "system" }
    );
    0
}

pub(super) fn run_snippet(host_argv0: &[u8], dialect: Option<LoginDialect>, style: UiStyle) -> i32 {
    let chosen = dialect.unwrap_or_else(detect_default_dialect);
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("osh"));
    let shims_dir = match resolve_shims_dir(host_argv0) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("osh: {err}");
            return err.exit_code;
        }
    };
    let shim_path = shims_dir.join(chosen.as_str());
    let bin_dir = exe.parent();
    println!("{}", style.bold("# Shell PATH activation (reversible)"));
    if let Some(d) = bin_dir
        && !is_standard_system_bin_dir(d)
    {
        let q = shell_single_quote(&d.to_string_lossy());
        println!("export PATH={q}:\"$PATH\"");
    }
    let qs = shell_single_quote(&shims_dir.to_string_lossy());
    println!("export PATH={qs}:\"$PATH\"\n");

    let term_program = std::env::var("TERM_PROGRAM").ok();
    let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    let (label, snippet) = terminal_snippet(term_program.as_deref(), in_tmux, &shim_path);
    println!("{}", style.bold(&format!("# Terminal emulator: {label}")));
    println!("{snippet}\n");

    let mcp_cmd = resolve_mcp_command(&exe);
    println!(
        "{}",
        style.bold("# MCP config (Claude / Cursor / Antigravity)")
    );
    print!("{}", render_client_snippet(McpClient::Claude, &mcp_cmd));
    0
}

pub(super) fn run_mcp_cmd(
    clients: &[McpClient],
    all_detected: bool,
    print_only: bool,
    dry_run: bool,
    style: UiStyle,
) -> i32 {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("osh"));
    let mcp_cmd = resolve_mcp_command(&exe);
    let Some(home) = env_home() else {
        eprintln!("osh: HOME is not set; cannot locate MCP client configs");
        return 1;
    };
    let xdg = env_xdg_config();
    let path_env = std::env::var_os("PATH");

    let targets: Vec<McpClient> = if !clients.is_empty() {
        clients.to_vec()
    } else if all_detected {
        ALL_MCP_CLIENTS
            .into_iter()
            .filter(|c| c.is_detected(&home, xdg.as_deref(), path_env.as_deref()))
            .collect()
    } else {
        vec![McpClient::Claude, McpClient::Codex]
    };

    if print_only {
        for c in &targets {
            println!(
                "{}",
                style.bold(&format!(
                    "# {} ({})",
                    c.display_name(),
                    c.config_path(&home, xdg.as_deref()).display()
                ))
            );
            print!("{}", render_client_snippet(*c, &mcp_cmd));
        }
        return 0;
    }

    if targets.is_empty() {
        println!(
            "{} No AI MCP clients detected. Run {} to inspect snippets.",
            style.info_badge(),
            style.cmd("osh setup mcp --print")
        );
        return 0;
    }

    let mut failed = false;
    for c in targets {
        match configure_client(c, &home, xdg.as_deref(), &mcp_cmd, dry_run) {
            Ok((path, outcome)) => {
                let prefix = if dry_run {
                    "would update"
                } else {
                    outcome.label()
                };
                println!(
                    "  {} {}: {} ({})",
                    style.ok_badge(),
                    c.display_name(),
                    prefix,
                    path.display()
                );
            }
            Err(msg) => {
                eprintln!("  {} {}: {msg}", style.fail_badge(), c.display_name());
                failed = true;
            }
        }
    }
    i32::from(failed)
}

fn run_undo(host_argv0: &[u8], include_mcp: bool, dry_run: bool, style: UiStyle) -> i32 {
    let Some(home) = env_home() else {
        eprintln!("osh: HOME is not set; cannot locate shell RC files");
        return 1;
    };
    let zdotdir = env_zdotdir();
    let xdg = env_xdg_config();
    let mut failed = false;

    match remove_rc_path_blocks(&home, zdotdir.as_deref(), dry_run) {
        Ok(results) if results.is_empty() => {
            println!("  {} no managed shell RC blocks found", style.info_badge());
        }
        Ok(results) => {
            for (path, _) in results {
                let verb = if dry_run {
                    "would remove managed block from"
                } else {
                    "removed managed block from"
                };
                println!("  {} {verb} {}", style.ok_badge(), path.display());
            }
        }
        Err(msg) => {
            eprintln!("  {} {msg}", style.fail_badge());
            failed = true;
        }
    }

    if include_mcp {
        for c in ALL_MCP_CLIENTS {
            match remove_client_config(c, &home, xdg.as_deref(), dry_run) {
                Ok((path, RcEditOutcome::Removed)) => {
                    let verb = if dry_run { "would remove" } else { "removed" };
                    println!(
                        "  {} {verb} osh MCP entry from {}",
                        style.ok_badge(),
                        path.display()
                    );
                }
                Ok(_) => {}
                Err(msg) => {
                    eprintln!("  {} {msg}", style.fail_badge());
                    failed = true;
                }
            }
        }
    }

    let exe = std::env::current_exe().ok();
    let shims_dir = resolve_shims_dir(host_argv0).ok();
    if let Some(account) = detect_account_login_shell()
        && is_osh_shell_path(Path::new(&account), exe.as_deref(), shims_dir.as_deref())
    {
        println!(
            "  {} login shell ({account}) still points to osh; revert with: {}",
            style.warn_badge(),
            style.cmd("osh login-shell revert")
        );
    }
    i32::from(failed)
}

pub fn run_setup(host_argv0: &[u8], action: SetupAction) -> i32 {
    let style = UiStyle::detect();
    match action {
        SetupAction::Help => {
            print!("{SETUP_HELP}");
            0
        }
        SetupAction::Status => run_status(host_argv0, style),
        SetupAction::Snippet { dialect } => run_snippet(host_argv0, dialect, style),
        SetupAction::Mcp {
            clients,
            all_detected,
            print_only,
            dry_run,
        } => run_mcp_cmd(&clients, all_detected, print_only, dry_run, style),
        SetupAction::Undo {
            include_mcp,
            dry_run,
        } => run_undo(host_argv0, include_mcp, dry_run, style),
        SetupAction::Wizard(opts) => run_wizard(host_argv0, opts, style),
    }
}
