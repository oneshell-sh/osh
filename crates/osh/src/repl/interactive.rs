//! Interactive ZLE session driver for [`ShellSession`].

use osh_core::{DialectId, ExitStatus, Fd, Pgid, Signal, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{HistFileTracker, ShellState, Value};
use osh_sys::{OsWorld, SavedTermios, SigDisp, SignalSet};
use osh_zle::{ReadLineResult, ZleEditor, ZleHost};

use crate::{preexec_alias, session::ShellSession, zle_host::SessionZleHost};

/// Exit status recorded when the interactive line editor is interrupted by `Ctrl-C`/`Signal::INT`.
const EXIT_INTERRUPTED: ExitStatus = ExitStatus(130);

impl<W: OsWorld> ShellSession<W> {
    /// Initializes `$COLUMNS` and `$LINES` from the attached terminal (`STDOUT`, `STDIN`,
    /// or `STDERR`), falling back to `80x24` when unset so startup scripts (e.g. `starship`)
    /// see accurate dimensions before the first prompt.
    pub fn init_terminal_size(&mut self) {
        sync_terminal_size_impl(&mut self.state, &self.world, true);
    }

    /// Installs interactive shell signal dispositions (`Signal::INT`/`Signal::CHLD`/`Signal::WINCH` caught,
    /// `Signal::QUIT`/`Signal::TSTP`/`Signal::TTIN`/`Signal::TTOU` ignored) before sourcing startup rc files so
    /// foreground jobs launched during `.zshrc` can always reclaim the controlling TTY.
    pub fn init_interactive_signals(&mut self) {
        install_interactive_signals(&self.state, &mut self.world);
    }

    pub(crate) fn run_bash_prompt_commands(&mut self) -> Option<ExitStatus> {
        if !self.state.core.options.dialect.caps().bash_ext {
            return None;
        }
        let commands = collect_bash_prompt_commands(&self.state);
        if commands.is_empty() {
            return None;
        }
        let saved_status = self.state.core.last_status;
        for cmd in commands {
            self.state.core.last_status = saved_status;
            let _ = self.eval_source(cmd.as_bytes());
            if self.should_exit() {
                return Some(self.state.core.last_status);
            }
            if self.state.core.sigint_abort {
                self.state.core.sigint_abort = false;
                break;
            }
        }
        self.state.core.last_status = saved_status;
        None
    }

    /// Runs the interactive ZLE REPL loop until `exit`, EOF (`^D`), or fatal read termination.
    ///
    /// Lazily constructs [`ZleEditor`] only when called, keeping non-interactive startup
    /// (`osh -fc ':'`) completely free of ZLE allocations.
    pub fn run_interactive_zle(&mut self) -> ExitStatus {
        let _ = osh_state::reap_all_nonblocking(&mut self.state, &mut self.world);
        install_interactive_signals(&self.state, &mut self.world);

        let is_tty = self.world.isatty(Fd::STDIN);
        let shell_pgid = capture_shell_pgid(&mut self.world, is_tty);
        let initial_termios = capture_cooked_termios(&mut self.world, is_tty);
        sync_terminal_size(&mut self.state, &self.world);

        let is_zsh = self.state.core.options.dialect == DialectId::Zsh;
        let is_bash = self.state.core.options.dialect == DialectId::Bash;
        if is_bash {
            osh_builtins::modules::load_bash_histfile_on_startup(&mut self.state, &mut self.world);
        } else if is_zsh {
            self.state.session.histfile = HistFileTracker::default();
            self.state
                .session
                .histfile
                .set_observer(self.host.hist_observer.0.clone());
            self.state.session.histfile.set_interactive_enabled(true);
        }
        let mut last_periodic_sec = self.world.realtime_now().0;
        let mut exit_override: Option<ExitStatus> = None;
        let mut editor = ZleEditor::new();

        loop {
            self.state.core.sigint_abort = false;
            osh_state::reap_and_notify_bg_jobs(&mut self.state, &mut self.world);
            if is_zsh {
                self.state.session.histfile.on_pre_prompt(
                    &self.state.core,
                    &mut self.state.session.history,
                    &mut self.world,
                );
            }
            let precmd_exit = if is_bash {
                crate::zle_host::sync_bash_winsize(&mut self.state, &self.world);
                self.run_bash_prompt_commands()
            } else if is_zsh {
                let mut zle_host =
                    SessionZleHost::new(&mut self.vm, &mut self.builtins, &mut self.host);
                zle_host.run_due_sched_events(&mut self.state, &mut self.world);
                if zle_host.exit_requested().is_none()
                    && let Some(period) = read_period_secs(&self.state)
                {
                    let now = self.world.realtime_now().0;
                    if now.saturating_sub(last_periodic_sec) >= period {
                        last_periodic_sec = now;
                        zle_host.run_hook_list(&mut self.state, &mut self.world, b"periodic", &[]);
                    }
                }
                if zle_host.exit_requested().is_none() {
                    zle_host.run_hook_list(&mut self.state, &mut self.world, b"precmd", &[]);
                }
                zle_host.exit_requested()
            } else {
                None
            };
            if let Some(status) = precmd_exit {
                self.request_exit(status);
                exit_override = Some(status);
                break;
            }
            let prev_history = is_zsh.then(|| self.state.session.history.clone());
            let (read_result, read_exit) = {
                let mut h = SessionZleHost::new(&mut self.vm, &mut self.builtins, &mut self.host);
                (
                    editor.read_line(&mut self.state, &mut self.world, &mut h),
                    h.exit_requested(),
                )
            };
            if let Some(status) = read_exit {
                self.request_exit(status);
                exit_override = Some(status);
                break;
            }
            match read_result {
                ReadLineResult::Line(line) => {
                    let mut skip_persist = false;
                    if !line.as_bytes().trim_ascii().is_empty() {
                        if is_zsh {
                            let hist_pushed = prev_history.as_ref().is_some_and(|p| {
                                self.state.session.history.last_id() > p.last_id()
                            });
                            let (addhist_rc, addhist_exit) = {
                                let mut h = SessionZleHost::new(
                                    &mut self.vm,
                                    &mut self.builtins,
                                    &mut self.host,
                                );
                                (
                                    h.run_zshaddhistory(&mut self.state, &mut self.world, &line),
                                    h.exit_requested(),
                                )
                            };
                            if let Some(status) = addhist_exit {
                                self.request_exit(status);
                                exit_override = Some(status);
                                break;
                            }
                            if addhist_rc == 2 {
                                skip_persist = true;
                                if hist_pushed {
                                    self.state
                                        .session
                                        .histfile
                                        .mark_ephemeral(self.state.session.history.last_id());
                                }
                            } else if addhist_rc != 0
                                && hist_pushed
                                && let Some(mut restored) = prev_history
                            {
                                if let Some((l, r)) = self.state.session.history.last_subst() {
                                    restored.set_last_subst(l.into(), r.into());
                                }
                                self.state.session.history = restored;
                            }
                            let preexec_args =
                                preexec_alias::args(&self.state, &mut self.host.aliases, &line);
                            let preexec_exit = {
                                let mut h = SessionZleHost::new(
                                    &mut self.vm,
                                    &mut self.builtins,
                                    &mut self.host,
                                );
                                h.run_hook_list(
                                    &mut self.state,
                                    &mut self.world,
                                    b"preexec",
                                    &preexec_args,
                                );
                                h.exit_requested()
                            };
                            if let Some(status) = preexec_exit {
                                self.request_exit(status);
                                exit_override = Some(status);
                                break;
                            }
                        }
                        osh_zle::emit_osc133_cmd_start(&self.state, &mut self.world, Fd::STDERR);
                        let _ = osh_state::reap_detached_procsubs(&mut self.state, &mut self.world);
                        let _ = self.eval_source(line.as_bytes());
                        osh_zle::emit_osc133_cmd_end(
                            &self.state,
                            &mut self.world,
                            Fd::STDERR,
                            self.state.core.last_status.code(),
                        );
                        self.state.session.jobs.finish_command_turn();
                        restore_interactive_tty(
                            &mut self.state,
                            &mut self.world,
                            shell_pgid,
                            initial_termios.as_ref(),
                        );
                        if self.should_exit() {
                            break;
                        }
                    }
                    if is_zsh && !skip_persist {
                        self.state.session.histfile.on_post_command(
                            &self.state.core,
                            &mut self.state.session.history,
                            &mut self.world,
                        );
                    }
                }
                ReadLineResult::Interrupted => {
                    if let Some(saved) = initial_termios.as_ref() {
                        let _ = self.world.raw_mode_restore(Fd::STDIN, saved);
                    }
                    self.state.core.last_status = EXIT_INTERRUPTED;
                }
                ReadLineResult::Eof => {
                    let _ = osh_state::check_interactive_exit_jobs(
                        &mut self.state,
                        &mut self.world,
                        false,
                    );
                    break;
                }
            }
        }

        // Best-effort final cooked termios restore across all exit paths (EOF, `exit`, error).
        if let Some(saved) = initial_termios.as_ref() {
            let _ = self.world.raw_mode_restore(Fd::STDIN, saved);
        }
        if is_bash {
            osh_builtins::modules::save_bash_histfile_on_exit(&self.state, &mut self.world);
        } else if is_zsh {
            self.state.session.histfile.on_exit(
                &self.state.core,
                &mut self.state.session.history,
                &mut self.world,
            );
            self.state.session.histfile.set_interactive_enabled(false);
        }
        exit_override.unwrap_or(self.state.core.last_status)
    }
}

fn read_period_secs(state: &ShellState) -> Option<i64> {
    let sym = state.core.interner.lookup(b"PERIOD")?;
    let val = state.core.scopes.get(sym)?.value.as_ref()?;
    let n = val.to_int();
    (n > 0).then_some(n)
}

fn collect_bash_prompt_commands(state: &ShellState) -> Vec<SmallBytes> {
    let Some(sym) = state.core.interner.lookup(b"PROMPT_COMMAND") else {
        return Vec::new();
    };
    let Some(val) = state.core.scopes.get(sym).and_then(|s| s.value.as_ref()) else {
        return Vec::new();
    };
    match val {
        Value::Scalar(s) => (!s.is_empty()).then(|| s.clone()).into_iter().collect(),
        Value::Integer(_) | Value::Float(_) => {
            let s = val.to_scalar_bytes(b' ');
            (!s.is_empty()).then_some(s).into_iter().collect()
        }
        Value::DenseArray(items) => items.iter().filter(|s| !s.is_empty()).cloned().collect(),
        Value::SparseArray(map) => map.values().filter(|s| !s.is_empty()).cloned().collect(),
        Value::AssocArray(map) => map
            .get(&SmallBytes::from("0"))
            .filter(|s| !s.is_empty())
            .cloned()
            .into_iter()
            .collect(),
    }
}

pub(crate) fn install_interactive_signals<W: OsWorld>(state: &ShellState, world: &mut W) {
    let defaults: [(Signal, SigDisp); 7] = [
        (Signal::INT, SigDisp::Catch),
        (Signal::QUIT, SigDisp::Ignore),
        (Signal::CHLD, SigDisp::Catch),
        (Signal::TSTP, SigDisp::Ignore),
        (Signal::TTIN, SigDisp::Ignore),
        (Signal::TTOU, SigDisp::Ignore),
        (Signal::WINCH, SigDisp::Catch),
    ];
    for (sig, default_disp) in defaults {
        let disp = match state.core.traps.get(osh_state::TrapTrigger::Signal(sig)) {
            Some(osh_state::TrapAction::Ignore) => SigDisp::Ignore,
            Some(osh_state::TrapAction::Run { .. }) => SigDisp::Catch,
            Some(osh_state::TrapAction::Default) | None => {
                if state.trap_fn(sig).is_some() {
                    SigDisp::Catch
                } else {
                    default_disp
                }
            }
        };
        let _ = world.set_signal_disposition(sig, disp);
    }
}

pub(crate) fn capture_shell_pgid<W: OsWorld>(world: &mut W, is_tty: bool) -> Option<Pgid> {
    if !is_tty {
        return None;
    }
    let pid = world.pid();
    let self_pgid = Pgid(pid.0);
    if world.setpgid(pid, self_pgid).is_ok() {
        let _ = world.tcsetpgrp(Fd::STDIN, self_pgid);
    }
    world.tcgetpgrp(Fd::STDIN).ok().or(Some(self_pgid))
}

fn capture_cooked_termios<W: OsWorld>(world: &mut W, is_tty: bool) -> Option<SavedTermios> {
    if !is_tty {
        return None;
    }
    let saved = world.raw_mode_enter(Fd::STDIN).ok()?;
    let _ = world.raw_mode_restore(Fd::STDIN, &saved);
    Some(saved)
}

fn restore_interactive_tty<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    shell_pgid: Option<Pgid>,
    initial_termios: Option<&SavedTermios>,
) {
    install_interactive_signals(state, world);
    if let Some(pgid) = shell_pgid {
        let _ = world.tcsetpgrp(Fd::STDIN, pgid);
    }
    if let Some(saved) = initial_termios {
        let _ = world.raw_mode_restore(Fd::STDIN, saved);
    }
    let _ = world.take_pending_signals_masked(SignalSet::from_raw(
        (1u64 << (Signal::INT.0 as u32)) | (1u64 << (Signal::WINCH.0 as u32)),
    ));
    sync_terminal_size(state, world);
}

fn sync_terminal_size<W: OsWorld>(state: &mut ShellState, world: &W) {
    sync_terminal_size_impl(state, world, false);
}

fn sync_terminal_size_impl<W: OsWorld>(state: &mut ShellState, world: &W, default_if_unset: bool) {
    let policy = state.core.options;
    if let Some((cols, rows)) = world
        .term_size(Fd::STDOUT)
        .or_else(|| world.term_size(Fd::STDIN))
        .or_else(|| world.term_size(Fd::STDERR))
    {
        let col_sym = state.intern_str("COLUMNS");
        let _ = state.core.scopes.set_var(
            col_sym,
            Value::Integer(i64::from(cols)),
            AssignScope::Global,
            &policy,
        );
        let row_sym = state.intern_str("LINES");
        let _ = state.core.scopes.set_var(
            row_sym,
            Value::Integer(i64::from(rows)),
            AssignScope::Global,
            &policy,
        );
        return;
    }
    if !default_if_unset {
        return;
    }
    let col_sym = state.intern_str("COLUMNS");
    if state.core.scopes.get(col_sym).is_none() {
        let _ =
            state
                .core
                .scopes
                .set_var(col_sym, Value::Integer(80), AssignScope::Global, &policy);
    }
    let row_sym = state.intern_str("LINES");
    if state.core.scopes.get(row_sym).is_none() {
        let _ =
            state
                .core
                .scopes
                .set_var(row_sym, Value::Integer(24), AssignScope::Global, &policy);
    }
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, Fd, Pgid, Pid, Signal, SmallBytes};
    use osh_state::JobState;
    use osh_sys::{MockWorld, SignalOps, TtyOps};
    use osh_zle::ZleHost;

    use crate::ShellSession;
    use crate::zle_host::{SessionZleHost, is_zsh_line_complete};

    #[test]
    fn interactive_zle_runs_hooks_widgets_ctrl_c_and_exit() {
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        world.set_stdin(b"echo hi\rpartial\x03exit 7\r");

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        let rc = sess.eval_source(
            br#"
PROMPT='OSH> '
on_precmd() { print -r -- "HOOK_PRECMD"; }
on_preexec() { print -r -- "HOOK_PREEXEC:$1"; }
precmd_functions+=(on_precmd)
preexec_functions+=(on_preexec)
my_redraw() { region_highlight=("0 4 fg=green,bold"); POSTDISPLAY=" hint"; }
zle -N zle-line-pre-redraw my_redraw
"#,
        );
        assert_eq!(rc, ExitStatus::SUCCESS);

        let status = sess.run_interactive_zle();
        assert_eq!(status, ExitStatus(7));
        let stdout = String::from_utf8_lossy(sess.world.stdout_bytes());
        assert!(stdout.contains("HOOK_PRECMD"), "stdout={stdout:?}");
        assert!(stdout.contains("HOOK_PREEXEC:echo hi"), "stdout={stdout:?}");
        assert!(stdout.contains("hi\n"), "stdout={stdout:?}");
        let stderr = String::from_utf8_lossy(sess.world.stderr_bytes());
        assert!(stderr.contains("OSH> "), "stderr={stderr:?}");
        assert!(
            stderr.contains("\x1b["),
            "expected highlight ANSI in stderr={stderr:?}"
        );
        assert!(
            stderr.contains(" hint"),
            "expected POSTDISPLAY in stderr={stderr:?}"
        );
    }

    #[test]
    fn prompt_subst_evaluates_command_and_param_and_preserves_last_status() {
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        sess.eval_source(b"setopt prompt_subst\nTAG=ok\n");
        sess.state.core.last_status = ExitStatus(42);

        let mut host = SessionZleHost::new(&mut sess.vm, &mut sess.builtins, &mut sess.host);
        let expanded = host.expand_prompt(
            &mut sess.state,
            &mut sess.world,
            b"[$TAG:$(print -n sub):%?] ",
        );
        assert_eq!(expanded, SmallBytes::from("[ok:sub:42] "));
        assert_eq!(sess.state.core.last_status, ExitStatus(42));
    }

    #[test]
    fn complete_word_merges_builtins_aliases_and_functions() {
        let world = MockWorld::new();
        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        sess.eval_source(b"alias prin_alias='print'\nprin_func() { :; }\n");

        let mut host = SessionZleHost::new(&mut sess.vm, &mut sess.builtins, &mut sess.host);
        let items = host.complete_word(&mut sess.state, &mut sess.world, b"prin", 4);
        let names: Vec<&[u8]> = items.iter().map(|i| i.insertion.as_bytes()).collect();
        assert!(names.contains(&b"print".as_slice()), "names={names:?}");
        assert!(names.contains(&b"printf".as_slice()), "names={names:?}");
        assert!(names.contains(&b"prin_alias".as_slice()), "names={names:?}");
        assert!(names.contains(&b"prin_func".as_slice()), "names={names:?}");
    }

    #[test]
    fn multiline_completeness_detects_unclosed_constructs_and_rejects_bad_syntax() {
        assert!(is_zsh_line_complete(b""));
        assert!(is_zsh_line_complete(b"echo hello"));
        assert!(is_zsh_line_complete(b"if true; then echo ok; fi"));
        assert!(!is_zsh_line_complete(b"echo hello \\"));
        assert!(!is_zsh_line_complete(b"echo 'unterminated"));
        assert!(!is_zsh_line_complete(b"echo \"unterminated"));
        assert!(!is_zsh_line_complete(b"if true; then"));
        assert!(!is_zsh_line_complete(b"for x in 1 2; do"));
        assert!(!is_zsh_line_complete(b"while true; do"));
        assert!(!is_zsh_line_complete(b"case $x in"));
        assert!(!is_zsh_line_complete(b"{ echo hi"));
        assert!(!is_zsh_line_complete(b"echo hi |"));
        assert!(!is_zsh_line_complete(b"echo hi &&"));
        // Stray closing token is a real syntax error, not multiline continuation.
        assert!(is_zsh_line_complete(b"fi"));
    }

    #[test]
    fn complete_word_queries_compdefs_and_builtins() {
        let world = MockWorld::new();
        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        sess.eval_source(
            br#"
_my_deploy() { reply=(staging production sandbox); }
compdef _my_deploy deploy
"#,
        );

        let mut host = SessionZleHost::new(&mut sess.vm, &mut sess.builtins, &mut sess.host);
        let items = host.complete_word(&mut sess.state, &mut sess.world, b"deploy s", 8);
        let names: Vec<&[u8]> = items.iter().map(|i| i.insertion.as_bytes()).collect();
        assert_eq!(
            names,
            vec![b"sandbox".as_slice(), b"staging".as_slice()],
            "compdef function should filter reply candidates"
        );
    }

    #[test]
    fn jobs_filtering_and_fg_tcsetpgrp_restore_over_mock_world() {
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_pid(Pid(100));
        world.tcsetpgrp(Fd::STDIN, Pgid(100)).unwrap();

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        let j1 = sess.state.session.jobs.insert(
            Pgid(201),
            vec![Pid(201)],
            SmallBytes::from("sleep 5"),
            true,
        );
        let j2 = sess.state.session.jobs.insert(
            Pgid(202),
            vec![Pid(202)],
            SmallBytes::from("vim notes"),
            true,
        );
        sess.state
            .session
            .jobs
            .update_state(j2, JobState::Stopped(Signal::TSTP));

        // `jobs -r` lists only running job [1]; `jobs -s` lists only suspended job [2];
        // `jobs -p` prints PGIDs only.
        assert_eq!(sess.eval_source(b"jobs -r\n"), ExitStatus::SUCCESS);
        let out_r = String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned();
        assert!(out_r.contains("[1]  - running  sleep 5"), "out_r={out_r:?}");
        assert!(!out_r.contains("vim notes"), "out_r={out_r:?}");

        assert_eq!(sess.eval_source(b"jobs -s\n"), ExitStatus::SUCCESS);
        let out_s = String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned();
        assert!(
            out_s.contains("[2]  + suspended  vim notes"),
            "out_s={out_s:?}"
        );

        assert_eq!(sess.eval_source(b"jobs -p\n"), ExitStatus::SUCCESS);
        let out_p = String::from_utf8_lossy(sess.world.stdout_bytes()).into_owned();
        assert!(
            out_p.contains("[1]  - 201 running  sleep 5")
                && out_p.contains("[2]  + 202 suspended  vim notes"),
            "out_p={out_p:?}"
        );

        // `fg %2` hands off tty pgid, waits, and always restores shell pgid 100.
        assert_eq!(sess.eval_source(b"fg %2\n"), ExitStatus::SUCCESS);
        assert_eq!(sess.world.tcgetpgrp(Fd::STDIN).unwrap(), Pgid(100));
        assert!(sess.state.session.jobs.get(j2).is_none());
        assert!(sess.state.session.jobs.get(j1).is_some());
    }

    #[test]
    fn interactive_bang_hist_expands_echoes_and_records_expanded_command() {
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        world.set_stdin(b"echo first second third\recho !$\r!!\recho '!!'\rexit 0\r");

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        let rc = sess.run_interactive_zle();
        assert_eq!(rc, ExitStatus::SUCCESS);

        let stdout = String::from_utf8_lossy(sess.world.stdout_bytes());
        assert!(
            stdout.contains("first second third\nthird\nthird\n!!\n"),
            "stdout={stdout:?}"
        );
        // History records expanded commands rather than raw `!!` / `!$`.
        let hist: Vec<&str> = sess
            .state
            .session
            .history
            .entries()
            .iter()
            .filter_map(|e| e.command.as_str().ok())
            .collect();
        assert_eq!(
            hist,
            vec![
                "echo first second third",
                "echo third",
                "echo third",
                "echo '!!'",
                "exit 0"
            ]
        );
    }

    #[test]
    fn interactive_zle_restores_cooked_termios_on_eof_and_preserves_trapped_signals() {
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        world.set_stdin(b"echo ok\r\x03\x04");
        let sigusr1 = Signal::USR1;
        world.inject_signal(sigusr1);

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        let rc = sess.run_interactive_zle();
        assert_eq!(rc, ExitStatus(130));
        assert!(
            !sess.world.is_raw_mode(Fd::STDIN),
            "expected cooked TTY restored on EOF exit"
        );
        assert!(
            sess.world.take_pending_signals().contains(sigusr1),
            "interactive loop must not swallow non-Signal::INT/Signal::WINCH pending signals"
        );
    }

    #[test]
    fn deferred_histfile_loads_after_prompt_render_and_before_first_command() {
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        world.add_file(
            "/home/u/.zsh_history",
            b"echo seed_one\necho seed_two\n".to_vec(),
        );
        world.set_stdin(b"print -r -- \"CMD_HIST=$(fc -l 1)\"\rexit 0\r");

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        let rc = sess.eval_source(
            br#"
HISTFILE=/home/u/.zsh_history
HISTSIZE=100
SAVEHIST=0
PROMPT='DEFER> '
on_precmd() {
    if (( ! _seen_precmd )); then
        _seen_precmd=1
        print -r -- "PRECMD1_LEN=$(print -P '%!')"
    fi
}
precmd_functions+=(on_precmd)
"#,
        );
        assert_eq!(rc, ExitStatus::SUCCESS);
        assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);

        let stdout = String::from_utf8_lossy(sess.world.stdout_bytes());
        assert!(
            stdout.contains("PRECMD1_LEN=0"),
            "normal precmd without fc/history must keep histfile load deferred; stdout={stdout:?}"
        );
        assert!(
            stdout.contains("echo seed_one") && stdout.contains("echo seed_two"),
            "histfile must be loaded before first command runs; stdout={stdout:?}"
        );
        assert!(
            sess.state.session.history.entries().len() >= 3,
            "histfile entries + interactive commands must be loaded after prompt #1: {:?}",
            sess.state.session.history.entries()
        );
        assert_eq!(
            sess.state.session.history.entries()[0].command.as_bytes(),
            b"echo seed_one"
        );
        assert_eq!(
            sess.state.session.history.entries()[1].command.as_bytes(),
            b"echo seed_two"
        );
    }

    #[test]
    fn first_prompt_precmd_fc_write_preserves_existing_histfile() {
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        world.add_file("/home/u/.zsh_history", b"echo cmd1\necho cmd2\n".to_vec());
        world.set_stdin(b"exit 0\r");

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        let rc = sess.eval_source(
            br#"
HISTFILE=/home/u/.zsh_history
HISTSIZE=100
SAVEHIST=0
precmd() {
    if (( ! _did_fc )); then
        _did_fc=1
        print -r -- "PRECMD_FC=[$(fc -l 1)]"
        fc -W
    fi
}
"#,
        );
        assert_eq!(rc, ExitStatus::SUCCESS);
        assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);

        let stdout = String::from_utf8_lossy(sess.world.stdout_bytes());
        assert!(
            stdout.contains("echo cmd1") && stdout.contains("echo cmd2"),
            "first-prompt precmd fc -l must see seeded HISTFILE entries; stdout={stdout:?}"
        );
        let disk = sess
            .world
            .virtual_file("/home/u/.zsh_history")
            .expect("HISTFILE must still exist");
        assert_eq!(
            disk, b"echo cmd1\necho cmd2\n",
            "first-prompt precmd fc -W must never truncate existing HISTFILE"
        );
        let cmds: Vec<&[u8]> = sess
            .state
            .session
            .history
            .entries()
            .iter()
            .map(|e| e.command.as_bytes())
            .collect();
        assert_eq!(
            cmds,
            vec![
                b"echo cmd1".as_slice(),
                b"echo cmd2".as_slice(),
                b"exit 0".as_slice()
            ],
            "on_prompt_rendered must not double-load HISTFILE after precmd fc loaded it"
        );
    }
}
