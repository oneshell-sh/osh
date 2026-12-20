#![forbid(unsafe_code)]

//! Thin executable entry point for the `osh` shell binary.

use std::io::Write;
use std::process;

use osh::{RunMode, help_text, parse_args, run_cli, version_banner};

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
            let prog = std::env::args_os()
                .next()
                .and_then(|s| s.into_string().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "osh".to_owned());
            let _ = writeln!(std::io::stderr(), "{prog}: {err}");
            process::exit(err.exit_code);
        }
    };

    match config.mode {
        RunMode::Version => {
            let _ = std::io::stdout().write_all(version_banner().as_bytes());
            process::exit(0);
        }
        RunMode::Help => {
            let _ = std::io::stdout().write_all(help_text().as_bytes());
            process::exit(0);
        }
        _ => process::exit(run_cli(config)),
    }
}
