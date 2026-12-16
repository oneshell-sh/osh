//! Interactive ZLE session driver for [`ShellSession`].

use osh_core::{ExitStatus, Signal};
use osh_sys::{OsWorld, SigDisp};
use osh_zle::{ReadLineResult, ZleEditor, ZleHost};

use crate::session::ShellSession;
use crate::zle_host::SessionZleHost;

/// Standard POSIX signal numbers used by interactive shells.
const SIG_INT: Signal = Signal(2);
const SIG_QUIT: Signal = Signal(3);
#[cfg(target_os = "linux")]
const SIG_TSTP: Signal = Signal(20);
#[cfg(not(target_os = "linux"))]
const SIG_TSTP: Signal = Signal(18);

/// Exit status recorded when the interactive line editor is interrupted by `Ctrl-C`/`SIGINT`.
const EXIT_INTERRUPTED: ExitStatus = ExitStatus(130);

impl<W: OsWorld> ShellSession<W> {
    /// Runs the interactive ZLE REPL loop until `exit`, EOF (`^D`), or fatal read termination.
    ///
    /// Lazily constructs [`ZleEditor`] only when called, keeping non-interactive startup
    /// (`osh -fc ':'`) completely free of ZLE allocations.
    pub fn run_interactive_zle(&mut self) -> ExitStatus {
        let _ = self.world.set_signal_disposition(SIG_INT, SigDisp::Catch);
        let _ = self.world.set_signal_disposition(SIG_QUIT, SigDisp::Ignore);
        let _ = self.world.set_signal_disposition(SIG_TSTP, SigDisp::Ignore);

        let mut editor = ZleEditor::new();

        loop {
            {
                let mut zle_host =
                    SessionZleHost::new(&mut self.vm, &mut self.builtins, &mut self.host);
                zle_host.run_hook_list(&mut self.state, &mut self.world, b"precmd", &[]);
            }

            let read_result = {
                let mut zle_host =
                    SessionZleHost::new(&mut self.vm, &mut self.builtins, &mut self.host);
                editor.read_line(&mut self.state, &mut self.world, &mut zle_host)
            };

            match read_result {
                ReadLineResult::Line(line) => {
                    let trimmed = trim_ascii_whitespace(line.as_bytes());
                    if !trimmed.is_empty() {
                        let preexec_args = [line.clone(), line.clone(), line.clone()];
                        let mut zle_host =
                            SessionZleHost::new(&mut self.vm, &mut self.builtins, &mut self.host);
                        zle_host.run_hook_list(
                            &mut self.state,
                            &mut self.world,
                            b"preexec",
                            &preexec_args,
                        );

                        let _ = self.eval_source(line.as_bytes());
                        if self.should_exit() {
                            return self.state.last_status;
                        }
                    }
                }
                ReadLineResult::Interrupted => {
                    self.state.last_status = EXIT_INTERRUPTED;
                }
                ReadLineResult::Eof => {
                    return self.state.last_status;
                }
            }
        }
    }
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last.is_ascii_whitespace() {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
    use osh_sys::MockWorld;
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
        sess.state.last_status = ExitStatus(42);

        let mut host = SessionZleHost::new(&mut sess.vm, &mut sess.builtins, &mut sess.host);
        let expanded = host.expand_prompt(
            &mut sess.state,
            &mut sess.world,
            b"[$TAG:$(print -n sub):%?] ",
        );
        assert_eq!(expanded, SmallBytes::from("[ok:sub:42] "));
        assert_eq!(sess.state.last_status, ExitStatus(42));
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
}
