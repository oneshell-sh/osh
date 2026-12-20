//! Live observer-driven trace conformance for `docs/tla/FgJobControl.tla`.
//!
//! Attaches real `ZleObserver` (for `RawModeGuard`) and `FgJobObserver` (for `FgJobControl`),
//! drives transient `tcsetattr` failure + drop retry, foreground job stop (`SIGTSTP`), `fg`
//! resume/removal, and normal exit, and checks the projected trace via `everystate conform`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Signal, SmallBytes};
use osh_state::{JobState, ShellState};
use osh_sys::{FdIo, OpenFlags, TtyOps, WaitStatus};
use osh_vm::FgJobTraceEvent;
use osh_zle::{ReadLineResult, ZleEditor, ZleTraceEvent};

use super::{Ev, TestZleHost, TraceWorld, check_spec, mock_tty};

#[derive(Clone, Debug)]
struct FgModel {
    shell_phase: &'static str,
    tty_owner: &'static str,
    job_state: &'static str,
    job_registered: bool,
    tty_mode: &'static str,
    raw_saved: bool,
    raw_guard_active: bool,
}

impl FgModel {
    fn new() -> Self {
        Self {
            shell_phase: "Idle",
            tty_owner: "Shell",
            job_state: "None",
            job_registered: false,
            tty_mode: "Cooked",
            raw_saved: false,
            raw_guard_active: false,
        }
    }

    fn state_json(&self) -> String {
        format!(
            r#"{{"shellPhase":"{}","ttyOwner":"{}","jobState":"{}","jobRegistered":{},"ttyMode":"{}","rawSaved":{},"rawGuardActive":{}}}"#,
            self.shell_phase,
            self.tty_owner,
            self.job_state,
            self.job_registered,
            self.tty_mode,
            self.raw_saved,
            self.raw_guard_active,
        )
    }

    fn step_json(&self, action: &str) -> String {
        format!(r#"{{"action":"{action}","state":{}}}"#, self.state_json())
    }

    fn apply_raw(&mut self, ev: ZleTraceEvent) -> Option<String> {
        let action = match ev {
            ZleTraceEvent::RawModeEnter { raw_saved } => {
                self.shell_phase = "Editing";
                self.tty_mode = "Raw";
                self.raw_saved = raw_saved;
                self.raw_guard_active = true;
                "EnterZleRawMode"
            }
            ZleTraceEvent::RawRestoreNowFail => "RawRestoreNowFail",
            ZleTraceEvent::RawRestoreNowOk => {
                self.tty_mode = "Cooked";
                self.raw_saved = false;
                "RawRestoreNowOk"
            }
            ZleTraceEvent::RawModeDrop { raw_saved_after } => {
                self.raw_guard_active = false;
                self.shell_phase = "Idle";
                self.raw_saved = raw_saved_after;
                if !raw_saved_after {
                    self.tty_mode = "Cooked";
                }
                "DropRawModeGuard"
            }
            _ => return None,
        };
        Some(self.step_json(action))
    }

    fn apply_fg(&mut self, ev: FgJobTraceEvent) -> Option<String> {
        let action = match ev {
            FgJobTraceEvent::Enter { .. } => {
                self.shell_phase = "Spawning";
                self.job_state = "Running";
                self.job_registered = false;
                "EnterFgJob"
            }
            FgJobTraceEvent::AttachChild { give_tty: true, .. } => {
                self.shell_phase = "Waiting";
                self.tty_owner = "Job";
                "AttachChildGiveTty"
            }
            FgJobTraceEvent::AttachChild {
                give_tty: false, ..
            } => return None,
            FgJobTraceEvent::WaitExit {
                tty_owner_is_shell, ..
            } => {
                self.shell_phase = "Idle";
                self.job_state = "Exited";
                self.tty_owner = if tty_owner_is_shell { "Shell" } else { "Job" };
                "WaitChildExit"
            }
            FgJobTraceEvent::WaitError { tty_owner_is_shell } => {
                self.shell_phase = "Idle";
                self.job_state = "WaitError";
                self.tty_owner = if tty_owner_is_shell { "Shell" } else { "Job" };
                "WaitChildError"
            }
            FgJobTraceEvent::WaitStopped {
                tty_owner_is_shell,
                job_registered,
                ..
            } => {
                self.shell_phase = "Idle";
                self.job_state = "Stopped";
                self.tty_owner = if tty_owner_is_shell { "Shell" } else { "Job" };
                self.job_registered = job_registered;
                "WaitChildStopped"
            }
        };
        Some(self.step_json(action))
    }

    fn apply_clear_stopped(&mut self) -> String {
        self.shell_phase = "Idle";
        self.job_state = "None";
        self.job_registered = false;
        self.step_json("ClearStoppedJob")
    }
}

#[test]
fn real_fg_job_control_trace_conforms_to_tla_spec() {
    let raw_events: Arc<Mutex<Vec<ZleTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let raw_cb = Arc::clone(&raw_events);
    let mut zle_state = ShellState::new(DialectId::Zsh, true);
    let mut tw = TraceWorld::new(mock_tty(b"echo ok\r"));
    tw.fail_raw_restores = 1;
    let mut editor = ZleEditor::new();
    editor.set_observer(Some(Arc::new(move |ev| {
        raw_cb.lock().expect("raw_events").push(ev);
    })));
    let mut host = TestZleHost { on_fd: None };
    assert_eq!(
        editor.read_line(&mut zle_state, &mut tw, &mut host),
        ReadLineResult::Line(SmallBytes::from("echo ok"))
    );
    assert!(!tw.inner.is_raw_mode(Fd::STDIN));

    let mut inner = mock_tty(b"");
    inner.add_dir("/bin");
    let work = NulFreeBytes::new("/bin/work").expect("nfb");
    let wfd = inner
        .open_fd(&work, OpenFlags::WRITE_TRUNC, 0o755)
        .expect("work");
    inner.close_fd(wfd).expect("close");
    let mut statuses = VecDeque::from([
        WaitStatus::Stopped(Signal::TSTP),
        WaitStatus::Exited(ExitStatus::SUCCESS),
    ]);
    inner.set_spawn_hook(Box::new(move |_| {
        Ok(statuses
            .pop_front()
            .unwrap_or(WaitStatus::Exited(ExitStatus::SUCCESS)))
    }));
    let shell_pgid = inner.tcgetpgrp(Fd::STDIN).expect("shell pgid");

    let fg_events: Arc<Mutex<Vec<FgJobTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let fg_cb = Arc::clone(&fg_events);
    let mut sess = ShellSession::new_fast(TraceWorld::new(inner), DialectId::Zsh, true);
    sess.set_fg_job_observer(Some(Arc::new(move |ev| {
        fg_cb.lock().expect("fg_events").push(ev);
    })));

    assert_eq!(
        sess.eval_source(b"setopt monitor\n/bin/work\n"),
        ExitStatus::from_signal(Signal::TSTP)
    );
    assert!(
        sess.state
            .session
            .jobs
            .iter()
            .any(|(_, j)| matches!(j.state, JobState::Stopped(Signal::TSTP)))
    );
    assert_eq!(
        sess.world.inner.tcgetpgrp(Fd::STDIN).expect("tty"),
        shell_pgid
    );
    assert!(
        sess.world
            .evs
            .iter()
            .any(|e| matches!(e, Ev::TcSetPgrp(p) if *p != shell_pgid))
    );
    assert!(
        sess.world
            .evs
            .iter()
            .any(|e| matches!(e, Ev::TcSetPgrp(p) if *p == shell_pgid))
    );
    assert!(
        sess.world
            .evs
            .iter()
            .any(|e| matches!(e, Ev::Wait(WaitStatus::Stopped(Signal::TSTP))))
    );

    let first_fg = std::mem::take(&mut *fg_events.lock().expect("fg_events"));
    assert_eq!(sess.eval_source(b"fg %1\n"), ExitStatus::SUCCESS);
    let cleared = sess.state.session.jobs.iter().next().is_none();
    assert!(cleared, "fg %1 must clear stopped job");
    assert_eq!(sess.eval_source(b"/bin/work\n"), ExitStatus::SUCCESS);
    assert_eq!(
        sess.world.inner.tcgetpgrp(Fd::STDIN).expect("tty"),
        shell_pgid
    );
    let second_fg = std::mem::take(&mut *fg_events.lock().expect("fg_events"));

    let mut model = FgModel::new();
    let mut lines = vec![format!(r#"{{"state":{}}}"#, model.state_json())];
    for ev in raw_events.lock().expect("raw_events").drain(..) {
        if let Some(line) = model.apply_raw(ev) {
            lines.push(line);
        }
    }
    let mut stopped_idx = None;
    for ev in first_fg {
        if let Some(line) = model.apply_fg(ev) {
            if matches!(ev, FgJobTraceEvent::WaitStopped { .. }) {
                stopped_idx = Some(lines.len());
            }
            lines.push(line);
        }
    }
    if cleared {
        lines.push(model.apply_clear_stopped());
    }
    for ev in second_fg {
        if let Some(line) = model.apply_fg(ev) {
            lines.push(line);
        }
    }

    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let idx = stopped_idx.expect("WaitChildStopped recorded");
    let bad_line = lines[idx].replace(r#""ttyOwner":"Shell""#, r#""ttyOwner":"Job""#);
    assert_ne!(bad_line, lines[idx], "mutant must alter recorded line");
    check_spec("FgJobControl", &refs, idx, &[bad_line.as_str()]);
}
