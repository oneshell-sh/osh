#![forbid(unsafe_code)]

//! Thin executable entry point for the `osh` shell binary.

use std::io::Write;
use std::process;

use osh::{
    RunMode, argv0_basename, help_text_for, install_shims, parse_args, resolve_shims_dir,
    run_cache, run_cli_and_exit, run_doctor, version_banner_for,
};

fn prog_name() -> String {
    std::env::args_os()
        .next()
        .map(|s| {
            let (base, _) = argv0_basename(s.as_encoded_bytes());
            String::from_utf8_lossy(base).into_owned()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "osh".to_owned())
}

fn main() {
    osh_sys::register_bash_strmatch(osh_builtins::bash_strmatch);
    osh_builtins::modules::register_bash_hist_expander(|line, history, cwd, hc| {
        osh_zle::history_expand::expand_bash_history_line_mut(line, history, cwd, hc)
            .map(|r| (r.line, r.expanded, r.print_only))
            .map_err(|e| e.message)
    });
    let config = match parse_args(std::env::args_os()) {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "{}: {err}", prog_name());
            process::exit(err.exit_code);
        }
    };

    match config.mode {
        RunMode::Version => {
            let _ = std::io::stdout().write_all(version_banner_for(&config).as_bytes());
            process::exit(0);
        }
        RunMode::Help => {
            let _ = std::io::stdout().write_all(help_text_for(&config).as_bytes());
            process::exit(0);
        }
        RunMode::ShimsDir => match resolve_shims_dir(config.host_argv0.as_bytes()) {
            Ok(dir) => {
                let _ = writeln!(std::io::stdout(), "{}", dir.display());
                process::exit(0);
            }
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "{}: {err}", prog_name());
                process::exit(err.exit_code);
            }
        },
        RunMode::InstallShims(ref dir) => {
            match install_shims(config.host_argv0.as_bytes(), dir.as_deref()) {
                Ok(installed) => {
                    let _ = writeln!(
                        std::io::stdout(),
                        "Installed shims in {}: zsh bash rbash sh dash",
                        installed.display()
                    );
                    process::exit(0);
                }
                Err(err) => {
                    let _ = writeln!(std::io::stderr(), "{}: {err}", prog_name());
                    process::exit(err.exit_code);
                }
            }
        }
        RunMode::Doctor => process::exit(run_doctor(config.host_argv0.as_bytes())),
        RunMode::Cache(action) => process::exit(run_cache(action)),
        _ => run_cli_and_exit(config),
    }
}
