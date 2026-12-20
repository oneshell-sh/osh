#![forbid(unsafe_code)]

//! Thin executable entry point for the `osh` shell binary.

use std::io::Write;
use std::process;

use osh::{RunMode, ShellSession, help_text, parse_args, version_banner};
use osh_core::{ExitStatus, Fd, NulFreeBytes};
use osh_state::{CommandSource, EmulationMode, OptId, ShellState};
use osh_sys::{FsOps, TtyOps, UnixWorld, os_environ_count, visit_os_environ};

#[derive(Copy, Clone)]
enum RcStage {
    Zshenv,
    Zprofile,
    Zshrc,
    Zlogin,
    Zlogout,
}

impl RcStage {
    const fn filename(self) -> &'static [u8] {
        match self {
            Self::Zshenv => b".zshenv",
            Self::Zprofile => b".zprofile",
            Self::Zshrc => b".zshrc",
            Self::Zlogin => b".zlogin",
            Self::Zlogout => b".zlogout",
        }
    }

    const fn enabled_for(self, login: bool, interactive: bool) -> bool {
        match self {
            Self::Zshenv => true,
            Self::Zprofile | Self::Zlogin => login,
            Self::Zshrc => interactive,
            Self::Zlogout => login && interactive,
        }
    }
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
        _ => {}
    }

    let world = UnixWorld::new();
    let verified_pwd = resolve_startup_pwd(&world);
    let interactive = match config.interactive_explicit {
        Some(explicit) => explicit,
        None if matches!(config.mode, RunMode::Stdin) => {
            world.isatty(Fd::STDIN) && world.isatty(Fd::STDERR)
        }
        None => false,
    };
    let argv0_emul = (!config.dialect_explicit && config.emulate.is_none())
        .then(|| {
            let raw = config.raw_argv0.as_bytes();
            let base = raw.rsplit(|&b| b == b'/').next().unwrap_or(raw);
            match base.strip_prefix(b"-").unwrap_or(base) {
                b"sh" => Some(EmulationMode::Sh),
                b"ksh" => Some(EmulationMode::Ksh),
                _ => None,
            }
        })
        .flatten();
    let effective_emulate = config.emulate.or(argv0_emul);
    let session_dialect = if argv0_emul.is_some() {
        osh_core::DialectId::Zsh
    } else {
        config.dialect
    };
    let skip_zsh_rcs = config.no_rcs
        || matches!(
            effective_emulate,
            Some(EmulationMode::Sh | EmulationMode::Ksh)
        );
    let mut session = ShellSession::new_fast(world, session_dialect, interactive);
    if interactive {
        session.state.core.has_tty = Some(true);
    }
    session.set_jit_enabled(config.jit_enabled);
    session.set_disk_cache_enabled(true);
    let is_zsh = session_dialect == osh_core::DialectId::Zsh;
    let is_bash = session_dialect == osh_core::DialectId::Bash;
    let mut env_shellopts: Option<Vec<u8>> = None;
    let mut env_bashopts: Option<Vec<u8>> = None;
    let mut env_bash_argv0: Option<Vec<u8>> = None;
    let mut env_bash_funcs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    {
        let env_count = os_environ_count();
        session.state.import_env_bulk(env_count, |insert| {
            let mut saw_pwd = false;
            let mut saw_oldpwd = false;
            visit_os_environ(|kb, vb| {
                if kb.is_empty() {
                    return;
                }
                if is_bash
                    && let Some(rest) = kb.strip_prefix(b"BASH_FUNC_")
                    && let Some(name) = rest.strip_suffix(b"%%")
                {
                    env_bash_funcs.push((name.to_vec(), vb.to_vec()));
                    return;
                }
                if is_bash {
                    match kb {
                        b"SHELLOPTS" => env_shellopts = Some(vb.to_vec()),
                        b"BASHOPTS" => env_bashopts = Some(vb.to_vec()),
                        b"BASH_ARGV0" => env_bash_argv0 = Some(vb.to_vec()),
                        _ => {}
                    }
                }
                if kb == b"PWD" {
                    saw_pwd = true;
                    if let Some(ref pwd) = verified_pwd {
                        insert(kb, pwd);
                    } else {
                        insert(kb, vb);
                    }
                    return;
                }
                if kb == b"OLDPWD" {
                    saw_oldpwd = true;
                    match verified_pwd {
                        Some(ref pwd) if is_zsh => insert(kb, pwd),
                        _ => insert(kb, vb),
                    }
                    return;
                }
                insert(kb, vb);
            });
            if !saw_pwd && let Some(ref pwd) = verified_pwd {
                insert(b"PWD", pwd);
            }
            if is_zsh
                && !saw_oldpwd
                && let Some(ref pwd) = verified_pwd
            {
                insert(b"OLDPWD", pwd);
            }
        });
        session.init_params();
        if interactive {
            session.init_interactive_signals();
            session.init_terminal_size();
        }
        let implicit_cmd_arg0 =
            matches!(config.mode, RunMode::Command(_)) && config.arg0 == config.raw_argv0;
        let effective_arg0 = if is_bash
            && implicit_cmd_arg0
            && let Some(ref a0) = env_bash_argv0
        {
            osh_core::SmallBytes::from_slice(a0)
        } else {
            config.arg0
        };
        session.set_raw_argv0(config.raw_argv0);
        session.set_invocation_args(effective_arg0, config.positional);

        if is_bash {
            if interactive {
                let _ = session.state.set_bash_option("history", true);
                let _ = session.state.set_bash_option("histexpand", true);
            }
            if config.restricted {
                session.state.set_bash_restricted(true);
            }
            if config.login {
                session.state.set_bash_login(true);
            }
            if let Some(ref raw) = env_shellopts {
                for name in raw.split(|&b| b == b':') {
                    if let Ok(s) = std::str::from_utf8(name) {
                        let _ = session.state.set_bash_option(s, true);
                    }
                }
            }
            if let Some(ref raw) = env_bashopts {
                for name in raw.split(|&b| b == b':') {
                    if let Ok(s) = std::str::from_utf8(name) {
                        let _ = session.state.set_bash_shopt(s, true);
                    }
                }
            }
            for (name, body) in env_bash_funcs {
                session.import_bash_func(&name, &body);
            }
        }

        if let Some(mode) = effective_emulate {
            session.state.emulate(mode, false);
        }
        if config.no_rcs {
            let _ = session.state.set_zsh_option("rcs", false);
        }
        if config.no_editing {
            let _ = session.state.set_zsh_option("zle", false);
        }
        let sh_letters = session
            .state
            .get_zsh_option("shoptionletters")
            .unwrap_or(config.dialect == osh_core::DialectId::Posix);
        for (flag, enable) in config.short_opts {
            if is_bash {
                if let Some(opt_name) = ShellState::bash_option_for_letter(flag) {
                    probe_tty_for_cli_monitor(&mut session, interactive, opt_name);
                    let _ = session.state.set_bash_option(opt_name, enable);
                }
            } else if let Some(opt_name) =
                osh_state::zsh_options::resolve_short_option(flag, sh_letters)
            {
                probe_tty_for_cli_monitor(&mut session, interactive, opt_name);
                let _ = session.state.set_zsh_option(opt_name, enable);
            }
        }
        for (opt_name, enable) in config.named_opts {
            if is_bash {
                probe_tty_for_cli_monitor(&mut session, interactive, &opt_name);
                if !session.state.set_bash_option(&opt_name, enable) {
                    let _ = writeln!(
                        std::io::stderr(),
                        "{}: -o: {}: invalid option name",
                        session.prog_basename(),
                        opt_name
                    );
                    process::exit(ExitStatus::MISUSE.code());
                }
            } else {
                probe_tty_for_cli_monitor(&mut session, interactive, &opt_name);
                if let Err(err) = session.state.set_zsh_option(&opt_name, enable) {
                    let _ = writeln!(std::io::stderr(), "{}: {err}", session.prog_basename());
                    process::exit(ExitStatus::FAILURE.code());
                }
            }
        }
        for (opt_name, enable) in config.bash_shopts {
            if session.state.set_bash_shopt(&opt_name, enable).is_err() {
                let _ = writeln!(
                    std::io::stderr(),
                    "{}: line 0: {}: invalid shell option name",
                    session.prog_basename(),
                    opt_name
                );
                process::exit(ExitStatus::MISUSE.code());
            }
        }

        if is_bash
            && !interactive
            && !config.login
            && !config.restricted
            && !session.state.core.options.get(osh_core::OptId::BashPosix)
            && let Some(bash_env) = lookup_non_empty_var(&session.state, b"BASH_ENV")
        {
            session.source_rc_if_exists(&bash_env);
        }

        if is_bash {
            if config.login && !config.no_profile {
                source_bash_login_profiles(&mut session);
            } else if !config.login && interactive && !config.no_rcs {
                if let Some(ref init_file) = config.init_file {
                    session.source_rc_if_exists(init_file.as_bytes());
                } else if let Some(home) = lookup_non_empty_var(&session.state, b"HOME") {
                    session.source_rc_if_exists(&join_rc(&home, b".bashrc"));
                }
            }
        } else {
            for stage in [
                RcStage::Zshenv,
                RcStage::Zprofile,
                RcStage::Zshrc,
                RcStage::Zlogin,
            ] {
                if session.should_exit() {
                    break;
                }
                source_rc_stage(&mut session, stage, skip_zsh_rcs, config.login, interactive);
            }
        }
    }

    if !session.should_exit() {
        let _ = match config.mode {
            RunMode::Command(cmd) => {
                session.state.core.command_source = CommandSource::Argument;
                session.eval_command_string(cmd.as_bytes())
            }
            RunMode::Script(path) if is_bash && config.pretty_print => {
                session.pretty_print_file(path.as_bytes())
            }
            RunMode::Script(path) => session.run_file(path.as_bytes()),
            RunMode::Stdin
                if interactive
                    && !config.no_editing
                    && session.world.isatty(Fd::STDIN)
                    && session.state.get_zsh_option("zle").unwrap_or(true) =>
            {
                session.run_interactive_zle()
            }
            RunMode::Stdin => {
                session.state.core.command_source = CommandSource::Stdin;
                session.run_stdin()
            }
            RunMode::Version | RunMode::Help => ExitStatus::SUCCESS,
        };
    }

    let exit_status = session.state.core.last_status;
    if is_bash {
        if config.login
            && !config.no_rcs
            && let Some(home) = lookup_non_empty_var(&session.state, b"HOME")
        {
            session.source_rc_if_exists(&join_rc(&home, b".bash_logout"));
        }
    } else {
        source_rc_stage(
            &mut session,
            RcStage::Zlogout,
            skip_zsh_rcs,
            config.login,
            interactive,
        );
    }
    session.state.core.last_status = exit_status;

    let final_status = session.run_exit_traps();
    drop(session);
    process::exit(final_status.code());
}

fn probe_tty_for_cli_monitor(session: &mut ShellSession<UnixWorld>, interactive: bool, name: &str) {
    if interactive || session.state.core.has_tty.is_some() {
        return;
    }
    let norm: String = name
        .chars()
        .filter(|&c| c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if norm.strip_prefix("no").unwrap_or(&norm) != "monitor" {
        return;
    }
    session.state.core.has_tty = Some(
        session.world.isatty(Fd::STDIN)
            || session.world.isatty(Fd::STDERR)
            || std::fs::File::open("/dev/tty").is_ok(),
    );
}

fn source_bash_login_profiles(session: &mut ShellSession<UnixWorld>) {
    session.source_rc_if_exists(b"/etc/profile");
    if session.should_exit() {
        return;
    }
    let Some(home) = lookup_non_empty_var(&session.state, b"HOME") else {
        return;
    };
    for candidate in [
        b".bash_profile".as_slice(),
        b".bash_login".as_slice(),
        b".profile".as_slice(),
    ] {
        let path = join_rc(&home, candidate);
        if let Ok(nfb) = NulFreeBytes::new(path.as_slice())
            && session.world.stat(&nfb).is_ok_and(|m| !m.is_dir)
        {
            session.source_rc_if_exists(&path);
            break;
        }
    }
}

fn source_rc_stage(
    session: &mut ShellSession<UnixWorld>,
    stage: RcStage,
    no_rcs: bool,
    login: bool,
    interactive: bool,
) {
    if no_rcs
        || !stage.enabled_for(login, interactive)
        || !session.state.core.options.get(OptId::Rcs)
    {
        return;
    }
    if let Some(dir) = rc_dir(&session.state) {
        session.source_rc_if_exists(&join_rc(&dir, stage.filename()));
    }
}

fn lookup_non_empty_var(state: &ShellState, name: &[u8]) -> Option<Vec<u8>> {
    let sym = state.core.interner.lookup(name)?;
    let val = state.core.scopes.get(sym)?.value.as_ref()?;
    let bytes = val.to_scalar_bytes(b' ');
    (!bytes.is_empty()).then(|| bytes.as_bytes().to_vec())
}

fn rc_dir(state: &ShellState) -> Option<Vec<u8>> {
    lookup_non_empty_var(state, b"ZDOTDIR")
        .or_else(|| lookup_non_empty_var(state, b"HOME"))
        .or_else(|| {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|v| v.as_bytes().to_vec())
            }
            #[cfg(not(unix))]
            {
                None
            }
        })
}

fn join_rc(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dir.len() + 1 + name.len());
    out.extend_from_slice(dir);
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

fn resolve_startup_pwd(world: &UnixWorld) -> Option<Vec<u8>> {
    #[cfg(unix)]
    if let Some(env_pwd) = std::env::var_os("PWD") {
        use std::os::unix::ffi::OsStrExt;
        let bytes = env_pwd.as_bytes();
        let clean = bytes.starts_with(b"/")
            && !bytes.split(|&b| b == b'/').any(|c| c == b"." || c == b"..");
        if clean
            && let Ok(pwd_nfb) = NulFreeBytes::new(bytes)
            && let Ok(dot_nfb) = NulFreeBytes::new(b".")
            && let (Ok(pm), Ok(dm)) = (world.stat(&pwd_nfb), world.stat(&dot_nfb))
            && pm.dev == dm.dev
            && pm.ino == dm.ino
        {
            return Some(bytes.to_vec());
        }
    }
    world.getcwd().ok().map(|c| c.as_bytes().to_vec())
}
