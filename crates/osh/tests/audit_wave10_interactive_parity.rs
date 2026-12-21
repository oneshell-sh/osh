//! Wave 10 interactive parity tests: Bash `checkjobs`, `huponexit`, `checkwinsize`,
//! `no_empty_cmd_completion`, `progcomp`, `progcomp_alias`, and Zsh `sched` due-event execution.

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, Pgid, Pid, Signal, SmallBytes};
use osh_state::{JobState, OptId, ShellState, check_interactive_exit_jobs};
use osh_sys::{MockWorld, WaitStatus};

fn add_job(w: &mut MockWorld, st: &mut ShellState, pid: i32, state: JobState) {
    let id = st.session.jobs.insert(
        Pgid(pid),
        vec![Pid(pid)],
        SmallBytes::from("sleep 10"),
        true,
    );
    let wait_status = match state {
        JobState::Running => WaitStatus::Running,
        JobState::Stopped(sig) => WaitStatus::Stopped(sig),
        JobState::Done(code) => WaitStatus::Exited(code),
    };
    w.set_child_status(Pid(pid), wait_status);
    if !matches!(state, JobState::Running) {
        st.session.jobs.update_state(id, state);
    }
}

#[test]
fn bash_exit_jobs_honor_checkjobs_stopped_warn_and_huponexit() {
    // Running job with checkjobs OFF proceeds immediately without warning.
    let mut w = MockWorld::new();
    let mut st = ShellState::new(DialectId::Bash, true);
    add_job(&mut w, &mut st, 1001, JobState::Running);
    assert!(check_interactive_exit_jobs(&mut st, &mut w, true));
    assert!(w.stderr_bytes().is_empty());

    // Running job with checkjobs ON warns once, then allows exit on second attempt.
    let mut w = MockWorld::new();
    let mut st = ShellState::new(DialectId::Bash, true);
    st.set_bash_shopt("checkjobs", true)
        .expect("enable checkjobs");
    add_job(&mut w, &mut st, 1002, JobState::Running);
    assert!(!check_interactive_exit_jobs(&mut st, &mut w, true));
    assert_eq!(w.stderr_bytes(), b"There are running jobs.\n");
    assert!(check_interactive_exit_jobs(&mut st, &mut w, true));

    // Stopped job always warns in Bash even when checkjobs is OFF.
    let mut w = MockWorld::new();
    let mut st = ShellState::new(DialectId::Bash, true);
    add_job(&mut w, &mut st, 1003, JobState::Stopped(Signal(20)));
    assert!(!check_interactive_exit_jobs(&mut st, &mut w, true));
    assert_eq!(w.stderr_bytes(), b"There are stopped jobs.\n");

    // huponexit ON + login shell allows exit without Zsh's SIGHUP message.
    let mut w = MockWorld::new();
    let mut st = ShellState::new(DialectId::Bash, true);
    st.set_bash_shopt("huponexit", true)
        .expect("enable huponexit");
    st.core.options.set(OptId::Login, true);
    add_job(&mut w, &mut st, 1004, JobState::Running);
    assert!(check_interactive_exit_jobs(&mut st, &mut w, true));
    assert!(w.stderr_bytes().is_empty());
}

#[test]
fn bash_checkwinsize_updates_columns_and_lines() {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDERR, 132, 43);
    world.set_stdin(b"echo \"$COLUMNS:$LINES\"\r\x04");

    let mut sess = ShellSession::new_fast(world, DialectId::Bash, true);
    assert_eq!(
        sess.eval_source(b"shopt -s checkwinsize"),
        ExitStatus::SUCCESS
    );
    let _ = sess.run_interactive_zle();
    assert_eq!(
        String::from_utf8_lossy(sess.world.stdout_bytes()),
        "132:43\n"
    );
}

#[test]
fn bash_progcomp_and_no_empty_cmd_completion_and_progcomp_alias() {
    // no_empty_cmd_completion: Tab on empty line produces nothing.
    let mut w = MockWorld::new();
    w.set_tty(Fd::STDIN, "/dev/pts/0");
    w.set_tty(Fd::STDERR, "/dev/pts/0");
    w.set_stdin(b"\t\r\x04");
    let mut sess = ShellSession::new_fast(w, DialectId::Bash, true);
    assert_eq!(
        sess.eval_source(b"shopt -s no_empty_cmd_completion; complete -E -W 'should_not_show'"),
        ExitStatus::SUCCESS
    );
    let _ = sess.run_interactive_zle();
    assert!(
        !String::from_utf8_lossy(sess.world.stderr_bytes()).contains("should_not_show"),
        "stderr={:?}",
        String::from_utf8_lossy(sess.world.stderr_bytes())
    );

    // shopt -u progcomp: suppresses `complete -W`.
    let mut w = MockWorld::new();
    w.set_tty(Fd::STDIN, "/dev/pts/0");
    w.set_tty(Fd::STDERR, "/dev/pts/0");
    w.set_stdin(b"mycmd al\t\x03\x04");
    let mut sess = ShellSession::new_fast(w, DialectId::Bash, true);
    assert_eq!(
        sess.eval_source(b"shopt -u progcomp; complete -W 'alpha_secret' mycmd"),
        ExitStatus::SUCCESS
    );
    let _ = sess.run_interactive_zle();
    assert!(
        !String::from_utf8_lossy(sess.world.stderr_bytes()).contains("alpha_secret"),
        "stderr={:?}",
        String::from_utf8_lossy(sess.world.stderr_bytes())
    );

    // shopt -s expand_aliases progcomp_alias: alias inherits target command's spec.
    let mut w = MockWorld::new();
    w.set_tty(Fd::STDIN, "/dev/pts/0");
    w.set_tty(Fd::STDERR, "/dev/pts/0");
    w.set_stdin(b"ll al\t\x03\x04");
    let mut sess = ShellSession::new_fast(w, DialectId::Bash, true);
    assert_eq!(
        sess.eval_source(
            b"shopt -s expand_aliases progcomp_alias; alias ll='mycmd -l'; complete -W 'alpha_alias' mycmd"
        ),
        ExitStatus::SUCCESS
    );
    let _ = sess.run_interactive_zle();
    assert!(
        String::from_utf8_lossy(sess.world.stderr_bytes()).contains("alpha_alias"),
        "stderr={:?}",
        String::from_utf8_lossy(sess.world.stderr_bytes())
    );
}

#[test]
fn zsh_sched_due_event_runs_before_prompt_and_clears_entry() {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_stdin(b"print -r -- \"left=${#zsh_scheduled_events}\"\r\x04");

    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(
        sess.eval_source(b"sched +00:00 print -r -- SCHED_FIRED"),
        ExitStatus::SUCCESS
    );
    let _ = sess.run_interactive_zle();
    assert_eq!(
        String::from_utf8_lossy(sess.world.stdout_bytes()),
        "SCHED_FIRED\nleft=0\n"
    );
}
