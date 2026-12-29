//! Interactive and non-interactive wizard flow for `osh setup`.

use std::io::{self, BufReader};
use std::path::PathBuf;

use crate::invocation::resolve_shims_dir;
use crate::login_shell::{LoginShellAction, detect_default_dialect, run_login_shell};
use crate::shims::install_shims;

use super::args::SetupOptions;
use super::mcp_clients::{ALL_MCP_CLIENTS, McpClient, McpConfigStatus, inspect_client};
use super::rc::{
    apply_rc_path_block, format_preview_block, render_managed_block, shell_quote_if_needed,
    target_rc_path,
};
use super::skill_doc::{default_skill_path, install_skill};
use super::ui::{UiStyle, prompt_choice, prompt_confirm};
use super::{
    env_home, env_xdg_config, env_zdotdir, run_mcp_cmd, run_smoke_test, run_snippet, shims_healthy,
};

pub(super) fn run_wizard(host_argv0: &[u8], opts: SetupOptions, style: UiStyle) -> i32 {
    let explicit = opts.has_explicit_apply_flags();
    let interactive =
        style.interactive && !opts.yes && !opts.no_input && !opts.dry_run && !explicit;
    if !interactive && !opts.yes && !opts.dry_run && !explicit {
        eprintln!(
            "osh setup: non-interactive terminal detected. Pass an explicit flag:\n  \
             osh setup --yes        Apply Tier A setup (shims + smoke test + managed PATH block)\n  \
             osh setup --dry-run    Preview planned changes without writing files\n  \
             osh setup status       Show current setup status\n  \
             osh setup snippet      Print PATH, terminal, and MCP snippets"
        );
        return 2;
    }

    let dialect = opts.dialect.unwrap_or_else(detect_default_dialect);
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(err) => {
            eprintln!("osh: cannot resolve current executable: {err}");
            return 1;
        }
    };
    let shims_dir = match resolve_shims_dir(host_argv0) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("osh: {err}");
            return err.exit_code;
        }
    };
    let shim_path = shims_dir.join(dialect.as_str());

    println!(
        "{}",
        style.bold(&format!(
            "OneShell setup (dialect: {}{})",
            dialect.as_str(),
            if opts.dry_run { ", dry-run" } else { "" }
        ))
    );

    if interactive {
        println!("\n{}", style.bold("1/3 Shims & smoke test"));
    }

    // Step 1: Ensure shims exist and point to this binary.
    if !opts.no_shims {
        if shims_healthy(&shims_dir, &exe) {
            println!(
                "  {} shims already healthy ({})",
                style.ok_badge(),
                shims_dir.display()
            );
        } else if opts.dry_run {
            println!(
                "  {} would install shims in {}",
                style.info_badge(),
                shims_dir.display()
            );
        } else {
            match install_shims(host_argv0, Some(&shims_dir)) {
                Ok(_) => {
                    println!(
                        "  {} installed shims in {}",
                        style.ok_badge(),
                        shims_dir.display()
                    );
                }
                Err(err) => {
                    eprintln!("  {} failed to install shims: {err}", style.fail_badge());
                    return err.exit_code;
                }
            }
        }
    }

    // Step 2: Run real smoke test on the target dialect shim.
    if !opts.no_smoke {
        if opts.dry_run && !shim_path.exists() {
            println!(
                "  {} would smoke-test {} -lic 'exit 0'",
                style.info_badge(),
                shim_path.display()
            );
        } else if shim_path.exists() {
            match run_smoke_test(&shim_path) {
                Ok(ms) => println!(
                    "  {} smoke test ok ({} -lic 'exit 0' in {ms}ms)",
                    style.ok_badge(),
                    shim_path.display()
                ),
                Err(msg) => {
                    eprintln!("  {} smoke test failed: {msg}", style.fail_badge());
                    return 1;
                }
            }
        }
    }

    // Step 3: Decide activation mode.
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stderr = io::stderr();

    let mut do_path = opts.apply_path || (opts.yes && !opts.apply_login_shell);
    let mut do_login = opts.apply_login_shell;
    let mut do_mcp_all = opts.mcp_all_detected;
    let mut do_skill = opts.install_skill.clone();
    let mut mcp_configured = false;
    let mut print_snippet_only = false;

    if interactive {
        let choices = [
            (
                "Shell PATH managed block",
                "Recommended, reversible via `osh setup undo`",
            ),
            (
                "Default login shell (chsh)",
                "Registers dialect shim in /etc/shells and runs chsh",
            ),
            (
                "Print terminal snippet only",
                "No RC or system file changes",
            ),
            ("Skip activation", "Keep shims installed only"),
        ];
        match prompt_choice(
            &mut reader,
            &mut stderr,
            style,
            "\n2/3 Shell activation",
            &choices,
            0,
        ) {
            Ok(0) => do_path = true,
            Ok(1) => do_login = true,
            Ok(2) => print_snippet_only = true,
            Ok(_) => {}
            Err(msg) => {
                eprintln!("osh setup: {msg}");
                return 1;
            }
        }
    }

    let home = env_home();
    let zdotdir = env_zdotdir();
    let xdg = env_xdg_config();
    let mut applied_rc: Option<PathBuf> = None;

    if print_snippet_only {
        return run_snippet(host_argv0, Some(dialect), style);
    }

    if do_path {
        let Some(ref h) = home else {
            eprintln!("osh: HOME is not set; cannot update shell RC file");
            return 1;
        };
        let rc_path = target_rc_path(h, zdotdir.as_deref(), dialect, cfg!(target_os = "macos"));
        let bin_dir = exe.parent();
        let block = render_managed_block(bin_dir, Some(&shims_dir));
        let proceed = if interactive {
            eprintln!(
                "\nWill update {} with:\n{}",
                rc_path.display(),
                format_preview_block(&block, style)
            );
            match prompt_confirm(
                &mut reader,
                &mut stderr,
                style,
                "Write managed block?",
                true,
            ) {
                Ok(v) => v,
                Err(msg) => {
                    eprintln!("osh setup: {msg}");
                    return 1;
                }
            }
        } else {
            true
        };
        if proceed {
            match apply_rc_path_block(&rc_path, &block, opts.dry_run) {
                Ok(outcome) => {
                    let verb = if opts.dry_run {
                        "would be"
                    } else {
                        outcome.label()
                    };
                    println!(
                        "  {} {}: managed block {verb}",
                        style.ok_badge(),
                        rc_path.display()
                    );
                    applied_rc = Some(rc_path);
                }
                Err(msg) => {
                    eprintln!("  {} {msg}", style.fail_badge());
                    return 1;
                }
            }
        }
    }

    if do_login {
        let confirm = if interactive {
            match prompt_confirm(
                &mut reader,
                &mut stderr,
                style,
                &format!("Switch default login shell to {}?", shim_path.display()),
                false,
            ) {
                Ok(v) => v,
                Err(msg) => {
                    eprintln!("osh setup: {msg}");
                    return 1;
                }
            }
        } else {
            true
        };
        if confirm {
            let code = run_login_shell(
                host_argv0,
                LoginShellAction::Set {
                    dialect,
                    dry_run: opts.dry_run,
                },
            );
            if code != 0 {
                return code;
            }
        }
    }

    // Step 4: Optional AI Agent / MCP & Skill (with immediate feedback per prompt).
    if interactive && let Some(ref h) = home {
        let path_env = std::env::var_os("PATH");
        let unconfigured: Vec<&str> = ALL_MCP_CLIENTS
            .into_iter()
            .filter(|c| {
                c.is_detected(h, xdg.as_deref(), path_env.as_deref())
                    && inspect_client(*c, h, xdg.as_deref()) == McpConfigStatus::NotConfigured
            })
            .map(McpClient::display_name)
            .collect();
        let need_skill = do_skill.is_none() && !default_skill_path(h).is_file();
        if !unconfigured.is_empty() || need_skill {
            println!("\n{}", style.bold("3/3 AI tools (optional)"));
        }
        if !unconfigured.is_empty()
            && prompt_confirm(
                &mut reader,
                &mut stderr,
                style,
                &format!(
                    "Configure osh mcp for detected AI clients ({})?",
                    unconfigured.join(", ")
                ),
                false,
            )
            .unwrap_or(false)
        {
            let code = run_mcp_cmd(&opts.mcp_clients, true, false, opts.dry_run, style);
            if code != 0 {
                return code;
            }
            mcp_configured = true;
            do_mcp_all = false;
            if need_skill {
                println!();
            }
        }
        if need_skill
            && prompt_confirm(
                &mut reader,
                &mut stderr,
                style,
                "Install OneShell Agent Skill (~/.agents/skills/osh/SKILL.md)?",
                false,
            )
            .unwrap_or(false)
        {
            do_skill = Some(None);
        }
    }

    if !opts.mcp_clients.is_empty() || do_mcp_all {
        let code = run_mcp_cmd(&opts.mcp_clients, do_mcp_all, false, opts.dry_run, style);
        if code != 0 {
            return code;
        }
        mcp_configured = true;
    }

    if let Some(custom_dir) = do_skill {
        let dest_dir = match custom_dir {
            Some(dir) => dir,
            None => match home.as_deref() {
                Some(h) => h.join(".agents").join("skills").join("osh"),
                None => {
                    eprintln!("osh: HOME is not set; pass --skill <dir>");
                    return 1;
                }
            },
        };
        match install_skill(&dest_dir, opts.dry_run) {
            Ok((path, outcome)) => {
                let verb = if opts.dry_run {
                    "would write"
                } else {
                    outcome.label()
                };
                println!("  {} skill ({verb}): {}", style.ok_badge(), path.display());
            }
            Err(msg) => {
                eprintln!("  {} skill: {msg}", style.fail_badge());
                return 1;
            }
        }
    }

    println!("\n{}", style.bold("Next:"));
    if let Some(rc) = applied_rc {
        let q = shell_quote_if_needed(&rc.to_string_lossy());
        println!("  Reload shell: {}", style.cmd(&format!("source {q}")));
    }
    println!("  Verify setup: {}", style.cmd("osh doctor"));
    let undo_cmd = if mcp_configured {
        "osh setup undo --mcp"
    } else {
        "osh setup undo"
    };
    println!("  Undo anytime: {}", style.cmd(undo_cmd));
    0
}
