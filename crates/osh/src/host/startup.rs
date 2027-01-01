//! Startup orchestration for [`ShellSession`]: environment import, `argv[0]` emulation,
//! option application, RC file staging, TTY probing, and exit trap execution.

use std::io::Write;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, OptId, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{CommandSource, EmulationMode, ShellState, Value};
use osh_sys::{OpenFlags, OsWorld, TtyOps, UnixWorld, os_environ_count, visit_os_environ};

use crate::cli::{CliConfig, CliOption, RunMode};
use crate::session::ShellSession;

/// Zsh/POSIX RC startup file stages executed in order around the main command stream.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum RcStage {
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

/// Runs a parsed [`CliConfig`] against a live [`UnixWorld`], returning the final exit code.
#[must_use]
pub fn run_cli(config: CliConfig) -> i32 {
    run_cli_inner(config, false)
}

/// Runs a parsed [`CliConfig`] and exits the process directly after logout scripts, `EXIT` traps,
/// and stdio flushes, skipping recursive heap destructors so the kernel reclaims pages in bulk.
pub fn run_cli_and_exit(config: CliConfig) -> ! {
    let code = run_cli_inner(config, true);
    std::process::exit(code);
}

fn run_cli_inner(mut config: CliConfig, fast_exit: bool) -> i32 {
    let world = UnixWorld::new();
    let verified_pwd = resolve_startup_pwd(&world);
    let interactive = config.resolve_interactive(world.isatty(Fd::STDIN), world.isatty(Fd::STDERR));
    let (session_dialect, effective_emulate) = resolve_argv0_emulation(&config);
    let skip_zsh_rcs = config.no_rcs
        || session_dialect == DialectId::Posix
        || matches!(
            effective_emulate,
            Some(EmulationMode::Sh | EmulationMode::Ksh)
        );
    let mut session = ShellSession::new_fast(world, session_dialect, interactive);
    session.state.core.options.profile = config.invocation.profile;
    session.vm.allow_exec_replace = fast_exit;
    if interactive {
        session.state.core.has_tty = Some(true);
    }
    session.set_jit_enabled(config.jit_enabled && !crate::invocation::env_disables_jit());
    session.set_disk_cache_enabled(true);

    let is_zsh = session_dialect == DialectId::Zsh;
    let is_bash = session_dialect == DialectId::Bash;
    let env_bash = import_process_env(&mut session, verified_pwd.as_deref(), is_zsh, is_bash);

    session.set_host_argv0(config.host_argv0.clone());
    session.set_raw_argv0(config.raw_argv0.clone());
    session.init_params_with_pwd(verified_pwd.as_deref());
    if interactive {
        let _ = osh_state::reap_all_nonblocking(&mut session.state, &mut session.world);
        session.init_interactive_signals();
        session.init_terminal_size();
        if is_zsh {
            session.state.seed_zle_bracketed_paste();
        }
    }

    let implicit_cmd_arg0 =
        matches!(config.mode, RunMode::Command(_)) && config.arg0 == config.raw_argv0;
    let effective_arg0 = if is_bash
        && implicit_cmd_arg0
        && let Some(ref a0) = env_bash.argv0
    {
        SmallBytes::from_slice(a0)
    } else {
        config.arg0.clone()
    };
    session.set_invocation_args(effective_arg0, std::mem::take(&mut config.positional));

    if is_bash {
        apply_bash_startup_env(&mut session, &config, interactive, &env_bash);
        if let RunMode::Command(ref cmd) = config.mode {
            let sym = session.state.intern(b"BASH_EXECUTION_STRING");
            let policy = session.state.core.options;
            let _ = session.state.core.scopes.set_var(
                sym,
                Value::Scalar(cmd.clone()),
                AssignScope::Global,
                &policy,
            );
        }
    }
    if session_dialect == DialectId::Zsh
        && let Some(mode) = effective_emulate
    {
        session.state.emulate(mode, false);
    }
    if config.no_rcs {
        let _ = session.state.set_zsh_option("rcs", false);
    }
    if config.no_editing {
        let _ = session.state.set_zsh_option("zle", false);
    }
    if !is_bash && config.login {
        let _ = session.state.set_zsh_option("login", true);
    }
    if let Err(code) = apply_cli_options(&mut session, &config, interactive, is_bash) {
        return code;
    }

    if is_bash {
        source_bash_startup_rcs(&mut session, &config, interactive);
        if config.restricted && config.login {
            session.state.set_bash_restricted(true);
        }
    } else if interactive
        && !config.no_rcs
        && (session_dialect == DialectId::Posix || effective_emulate == Some(EmulationMode::Sh))
    {
        source_posix_env(&mut session);
    } else {
        source_zsh_startup_rcs(&mut session, skip_zsh_rcs, config.login, interactive);
    }

    if !session.should_exit() {
        let _ = dispatch_mode(&mut session, &config.mode, is_bash, &config);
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
        session.source_rc_stage(RcStage::Zlogout, skip_zsh_rcs, config.login, interactive);
    }
    session.state.core.last_status = exit_status;

    let final_status = session.run_exit_traps();
    if fast_exit {
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // Drop `UnixWorld` so `SeekableReadBufCache::drop` flushes inherited seekable stdin
        // offsets back to the OS fd, while still skipping recursive `ShellState`/VM teardown.
        drop(std::mem::replace(&mut session.world, UnixWorld::new()));
        std::mem::forget(session);
        std::process::exit(final_status.code());
    }
    drop(session);
    final_status.code()
}

struct BashStartupEnv {
    shellopts: Option<Vec<u8>>,
    bashopts: Option<Vec<u8>>,
    argv0: Option<Vec<u8>>,
    funcs: Vec<(Vec<u8>, Vec<u8>)>,
}

fn import_process_env(
    session: &mut ShellSession<UnixWorld>,
    verified_pwd: Option<&[u8]>,
    is_zsh: bool,
    is_bash: bool,
) -> BashStartupEnv {
    let mut env_shellopts: Option<Vec<u8>> = None;
    let mut env_bashopts: Option<Vec<u8>> = None;
    let mut env_bash_argv0: Option<Vec<u8>> = None;
    let mut env_posixly_correct = false;
    let mut env_bash_funcs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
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
                    b"POSIXLY_CORRECT" => env_posixly_correct = true,
                    _ => {}
                }
            }
            if kb == b"PWD" {
                saw_pwd = true;
                if let Some(pwd) = verified_pwd {
                    insert(kb, pwd);
                } else {
                    insert(kb, vb);
                }
                return;
            }
            if kb == b"OLDPWD" {
                saw_oldpwd = true;
                match verified_pwd {
                    Some(pwd) if is_zsh => insert(kb, pwd),
                    _ => insert(kb, vb),
                }
                return;
            }
            insert(kb, vb);
        });
        if !saw_pwd && let Some(pwd) = verified_pwd {
            insert(b"PWD", pwd);
        }
        if is_zsh
            && !saw_oldpwd
            && let Some(pwd) = verified_pwd
        {
            insert(b"OLDPWD", pwd);
        }
    });
    if is_bash && env_posixly_correct {
        session.state.set_bash_option("posix", true);
    }
    BashStartupEnv {
        shellopts: env_shellopts,
        bashopts: env_bashopts,
        argv0: env_bash_argv0,
        funcs: env_bash_funcs,
    }
}

fn apply_bash_startup_env(
    session: &mut ShellSession<UnixWorld>,
    config: &CliConfig,
    interactive: bool,
    env_bash: &BashStartupEnv,
) {
    if interactive {
        let _ = session.state.set_bash_option("history", true);
        let _ = session.state.set_bash_option("histexpand", true);
        set_default_bash_prompt(&mut session.state, "PS1", b"\\s-\\v\\$ ");
        set_default_bash_prompt(&mut session.state, "PS2", b"> ");
    }
    if config.restricted && !config.login {
        session.state.set_bash_restricted(true);
    }
    if config.login {
        session.state.set_bash_login(true);
    }
    if let Some(ref raw) = env_bash.shellopts {
        for name in raw.split(|&b| b == b':') {
            if let Ok(s) = std::str::from_utf8(name) {
                let _ = session.state.set_bash_option(s, true);
            }
        }
    }
    if let Some(ref raw) = env_bash.bashopts {
        for name in raw.split(|&b| b == b':') {
            if let Ok(s) = std::str::from_utf8(name) {
                let _ = session.state.set_bash_shopt(s, true);
            }
        }
    }
    for (name, body) in &env_bash.funcs {
        session.import_bash_func(name, body);
    }
}

fn set_default_bash_prompt(state: &mut ShellState, name: &str, default_val: &[u8]) {
    let is_set = state
        .core
        .interner
        .lookup(name.as_bytes())
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .is_some();
    if is_set {
        return;
    }
    let sym = state.intern_str(name);
    let policy = state.core.options;
    let _ = state.core.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from_slice(default_val)),
        AssignScope::Global,
        &policy,
    );
}

fn apply_cli_options(
    session: &mut ShellSession<UnixWorld>,
    config: &CliConfig,
    interactive: bool,
    is_bash: bool,
) -> Result<(), i32> {
    let sh_letters = config.sh_letters;
    for opt in &config.cli_opts {
        match opt {
            CliOption::Short(flag, enable) => {
                if is_bash {
                    if let Some(opt_name) = ShellState::bash_option_for_letter(*flag) {
                        session.probe_tty_for_cli_monitor(interactive, opt_name);
                        let _ = session.state.set_bash_option(opt_name, *enable);
                    }
                } else if let Some(opt_name) =
                    osh_state::zsh_options::resolve_short_option(*flag, sh_letters)
                {
                    session.probe_tty_for_cli_monitor(interactive, opt_name);
                    let _ = session.state.set_zsh_option(opt_name, *enable);
                }
            }
            CliOption::Named(opt_name, enable) => {
                if is_bash {
                    session.probe_tty_for_cli_monitor(interactive, opt_name);
                    if !session.state.set_bash_option(opt_name, *enable) {
                        let _ = writeln!(
                            std::io::stderr(),
                            "{}: -o: {}: invalid option name",
                            session.prog_basename(),
                            opt_name
                        );
                        return Err(ExitStatus::MISUSE.code());
                    }
                } else {
                    session.probe_tty_for_cli_monitor(interactive, opt_name);
                    if let Err(err) = session.state.set_zsh_option(opt_name, *enable) {
                        let _ = writeln!(std::io::stderr(), "{}: {err}", session.prog_basename());
                        let status = if session.state.core.options.dialect == DialectId::Posix {
                            ExitStatus::MISUSE
                        } else {
                            ExitStatus::FAILURE
                        };
                        return Err(status.code());
                    }
                }
            }
        }
    }
    for (opt_name, enable) in &config.bash_shopts {
        if session.state.set_bash_shopt(opt_name, *enable).is_err() {
            let _ = writeln!(
                std::io::stderr(),
                "{}: line 0: {}: invalid shell option name",
                session.prog_basename(),
                opt_name
            );
            return Err(ExitStatus::MISUSE.code());
        }
    }
    Ok(())
}

fn source_bash_startup_rcs(
    session: &mut ShellSession<UnixWorld>,
    config: &CliConfig,
    interactive: bool,
) {
    if !interactive
        && !config.login
        && !config.restricted
        && !session.state.core.options.get(OptId::BashPosix)
        && let Some(bash_env) = lookup_non_empty_var(&session.state, b"BASH_ENV")
    {
        session.source_rc_if_exists(&bash_env);
    }
    if config.login && !config.no_profile {
        session.source_bash_login_profiles();
    } else if !config.login && interactive && !config.no_rcs {
        if let Some(ref init_file) = config.init_file {
            session.source_rc_if_exists(init_file.as_bytes());
        } else if let Some(home) = lookup_non_empty_var(&session.state, b"HOME") {
            session.source_rc_if_exists(&join_rc(&home, b".bashrc"));
        }
    }
}

fn source_posix_env(session: &mut ShellSession<UnixWorld>) {
    let Some(env_path) = lookup_non_empty_var(&session.state, b"ENV") else {
        return;
    };
    if session.state.core.options.get(OptId::Restricted) && env_path.contains(&b'/') {
        return;
    }
    session.source_rc_if_exists(&env_path);
}

fn source_zsh_startup_rcs(
    session: &mut ShellSession<UnixWorld>,
    skip_zsh_rcs: bool,
    login: bool,
    interactive: bool,
) {
    for stage in [
        RcStage::Zshenv,
        RcStage::Zprofile,
        RcStage::Zshrc,
        RcStage::Zlogin,
    ] {
        if session.should_exit() {
            break;
        }
        session.source_rc_stage(stage, skip_zsh_rcs, login, interactive);
    }
}

fn dispatch_mode(
    session: &mut ShellSession<UnixWorld>,
    mode: &RunMode,
    is_bash: bool,
    config: &CliConfig,
) -> ExitStatus {
    match mode {
        RunMode::Command(cmd) => {
            session.state.core.command_source = CommandSource::Argument;
            session.eval_command_string(cmd.as_bytes())
        }
        RunMode::Script(path) if is_bash && config.pretty_print => {
            session.pretty_print_file(path.as_bytes())
        }
        RunMode::Script(path) => session.run_file(path.as_bytes()),
        RunMode::Stdin
            if session.state.core.interactive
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
        RunMode::Version
        | RunMode::Help
        | RunMode::ShimsDir
        | RunMode::InstallShims(_)
        | RunMode::Doctor
        | RunMode::Setup(_)
        | RunMode::LoginShell(_)
        | RunMode::Cache(_)
        | RunMode::Mcp(_) => ExitStatus::SUCCESS,
    }
}

/// Resolves effective dialect and emulation mode from `argv[0]` when not overridden by flags.
#[must_use]
pub fn resolve_argv0_emulation(config: &CliConfig) -> (DialectId, Option<EmulationMode>) {
    let effective_emulate = config.emulate.or(config.invocation.argv0_emulate);
    (config.dialect, effective_emulate)
}

/// Resolves the startup working directory, trusting `$PWD` only when it is clean and matches `.`.
#[must_use]
pub fn resolve_startup_pwd<W: OsWorld>(world: &W) -> Option<Vec<u8>> {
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

impl<W: OsWorld> ShellSession<W> {
    /// Probes controlling-TTY availability via [`OsWorld`] when `-m`/`-o monitor` is requested
    /// on a non-interactive shell invocation.
    pub fn probe_tty_for_cli_monitor(&mut self, interactive: bool, name: &str) {
        if interactive || self.state.core.has_tty.is_some() {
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
        let tty_openable = NulFreeBytes::new(b"/dev/tty").ok().is_some_and(|path| {
            match self.world.open_fd(&path, OpenFlags::READ_ONLY_NONBLOCK, 0) {
                Ok(fd) => {
                    let _ = self.world.close_fd(fd);
                    true
                }
                Err(_) => false,
            }
        });
        self.state.core.has_tty =
            Some(self.world.isatty(Fd::STDIN) || self.world.isatty(Fd::STDERR) || tty_openable);
    }

    /// Sources Bash login profile files (`/etc/profile`, then first existing home profile).
    pub fn source_bash_login_profiles(&mut self) {
        self.source_rc_if_exists(b"/etc/profile");
        if self.should_exit() {
            return;
        }
        let Some(home) = lookup_non_empty_var(&self.state, b"HOME") else {
            return;
        };
        for candidate in [
            b".bash_profile".as_slice(),
            b".bash_login".as_slice(),
            b".profile".as_slice(),
        ] {
            let path = join_rc(&home, candidate);
            if let Ok(nfb) = NulFreeBytes::new(path.as_slice())
                && self.world.stat(&nfb).is_ok_and(|m| !m.is_dir)
            {
                self.source_rc_if_exists(&path);
                break;
            }
        }
    }

    /// Sources one Zsh RC stage (`.zshenv`, `.zprofile`, `.zshrc`, `.zlogin`, `.zlogout`).
    pub fn source_rc_stage(
        &mut self,
        stage: RcStage,
        no_rcs: bool,
        login: bool,
        interactive: bool,
    ) {
        if no_rcs
            || !stage.enabled_for(login, interactive)
            || !self.state.core.options.get(OptId::Rcs)
        {
            return;
        }
        if let Some(dir) = rc_dir(&self.state) {
            self.source_rc_if_exists(&join_rc(&dir, stage.filename()));
        }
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
