//! Live observer-driven trace conformance for `docs/tla/ZleFdWatchFairness.tla`.
//!
//! Attaches a real `ZleObserver` to `ZleEditor`, drives failing-handler auto-eviction with
//! masked `SIGWINCH`/`SIGUSR1` signals and healthy `zle -U` burst with ready `Fd::STDIN`,
//! and verifies the projected traces via `everystate conform`.

use std::sync::{Arc, Mutex};

use osh_core::{DialectId, ExitStatus, Fd, Signal, SmallBytes};
use osh_state::ShellState;
use osh_sys::{FdIo, MockWorld, SignalOps};
use osh_zle::{ReadLineResult, ZleEditor, ZleTraceEvent};

use super::{TestZleHost, check_spec};

#[derive(Clone, Debug)]
struct ZleModel {
    handler_registered: bool,
    handler_healthy: bool,
    fd_consec_errors: u8,
    fd_burst_cycles: u8,
    fd_injected_unread: bool,
    unread_queued: bool,
    stdin_ready: bool,
    pending_zle_sig: bool,
    pending_user_sig: bool,
    user_sig_lost: bool,
    healthy_evicted: bool,
    stdin_starved: bool,
    last_step: &'static str,
}

impl ZleModel {
    fn new(handler_healthy: bool, stdin_ready: bool) -> Self {
        Self {
            handler_registered: true,
            handler_healthy,
            fd_consec_errors: 0,
            fd_burst_cycles: 0,
            fd_injected_unread: false,
            unread_queued: false,
            stdin_ready,
            pending_zle_sig: false,
            pending_user_sig: false,
            user_sig_lost: false,
            healthy_evicted: false,
            stdin_starved: false,
            last_step: "Init",
        }
    }

    fn state_json(&self) -> String {
        format!(
            r#"{{"handlerRegistered":{},"handlerHealthy":{},"fdConsecErrors":{},"fdBurstCycles":{},"fdInjectedUnread":{},"unreadQueued":{},"stdinReady":{},"pendingZleSig":{},"pendingUserSig":{},"userSigLost":{},"healthyEvicted":{},"stdinStarved":{},"lastStep":"{}"}}"#,
            self.handler_registered,
            self.handler_healthy,
            self.fd_consec_errors,
            self.fd_burst_cycles,
            self.fd_injected_unread,
            self.unread_queued,
            self.stdin_ready,
            self.pending_zle_sig,
            self.pending_user_sig,
            self.user_sig_lost,
            self.healthy_evicted,
            self.stdin_starved,
            self.last_step,
        )
    }

    fn step_json(&self, action: &str, params: &str) -> String {
        if params.is_empty() {
            format!(r#"{{"action":"{action}","state":{}}}"#, self.state_json())
        } else {
            format!(
                r#"{{"action":"{action}","params":[{params}],"state":{}}}"#,
                self.state_json()
            )
        }
    }

    fn apply_inject_signals(&mut self, zle_sig: bool, user_sig: bool) -> String {
        self.pending_zle_sig |= zle_sig;
        self.pending_user_sig |= user_sig;
        self.step_json("InjectSignals", &format!("{zle_sig},{user_sig}"))
    }

    fn apply_stdin_arrives(&mut self) -> String {
        self.stdin_ready = true;
        self.step_json("StdinArrives", "")
    }

    fn apply_event(&mut self, ev: ZleTraceEvent) -> Option<String> {
        match ev {
            ZleTraceEvent::SignalPoll {
                consumed_zle,
                consumed_user,
            } => {
                if !self.pending_zle_sig && !self.pending_user_sig {
                    return None;
                }
                if consumed_zle {
                    self.pending_zle_sig = false;
                }
                if consumed_user {
                    self.pending_user_sig = false;
                    self.user_sig_lost = true;
                }
                self.last_step = "SignalPoll";
                Some(self.step_json("PollMaskedSignals", ""))
            }
            ZleTraceEvent::FdHandled {
                status_ok,
                still_readable,
                injected_unread,
                consec_errors,
                burst_cycles,
                handler_registered,
                evicted_healthy,
                ..
            } => {
                self.handler_registered = handler_registered;
                self.fd_consec_errors = consec_errors;
                self.fd_burst_cycles = burst_cycles.min(4);
                self.healthy_evicted |= evicted_healthy;
                self.last_step = "FdHandled";
                if status_ok {
                    if injected_unread {
                        self.fd_injected_unread = true;
                        self.unread_queued = true;
                    }
                    if still_readable {
                        Some(self.step_json(
                            "PollFdHealthyStillReadable",
                            if injected_unread { "true" } else { "false" },
                        ))
                    } else {
                        Some(self.step_json("PollFdHealthyDrained", ""))
                    }
                } else {
                    Some(self.step_json("PollFdFailing", ""))
                }
            }
            ZleTraceEvent::ThrottledBackoffTimeout => {
                self.fd_burst_cycles = 3;
                self.last_step = "FdThrottledBackoff";
                Some(self.step_json("ThrottledBackoffTimeout", ""))
            }
            ZleTraceEvent::ReadStdinPreempts => {
                if !self.stdin_ready {
                    self.stdin_ready = true;
                }
                self.stdin_ready = false;
                self.fd_burst_cycles = 0;
                self.last_step = "ReadStdin";
                Some(self.step_json("ReadStdinPreempts", ""))
            }
            ZleTraceEvent::ConsumeFdInjectedUnread { stdin_ready } => {
                if stdin_ready {
                    self.stdin_ready = true;
                    self.stdin_starved = true;
                }
                self.fd_injected_unread = false;
                self.unread_queued = false;
                self.last_step = "ConsumeUnread";
                Some(self.step_json("ConsumeFdInjectedUnread", ""))
            }
            _ => None,
        }
    }
}

#[test]
fn real_zle_fd_watch_trace_conforms_to_tla_spec() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut world = MockWorld::new();
    let (stdin_r, stdin_w) = world.pipe_cloexec().expect("stdin pipe");
    world.dup2(stdin_r, Fd::STDIN).expect("dup2 stdin");
    world.close_fd(stdin_r).expect("close stdin_r");
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDERR, 80, 24);

    let (sigusr1, sigwinch) = (Signal::USR1, Signal(28));
    world.inject_signal(sigusr1);
    world.inject_signal(sigwinch);

    let (fail_r, fail_w) = world.pipe_cloexec().expect("fail pipe");
    world.write_fd(fail_w, b"err").expect("write fail");
    state
        .ensure_zle_mut()
        .fd_handlers
        .insert(fail_r.as_raw(), SmallBytes::from("fail_fn"));

    let fail_evs: Arc<Mutex<Vec<ZleTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let fail_obs = Arc::clone(&fail_evs);
    let fail_calls = std::rc::Rc::new(std::cell::Cell::new(0u8));
    let fail_cb = std::rc::Rc::clone(&fail_calls);
    let mut host = TestZleHost::<MockWorld> {
        on_fd: Some(Box::new(move |_st, w: &mut MockWorld, _h, _fd, _hup| {
            let n = fail_cb.get() + 1;
            fail_cb.set(n);
            if n == 4 {
                let _ = w.write_fd(stdin_w, b"ok\r");
            }
            ExitStatus::FAILURE
        })),
    };
    let mut editor = ZleEditor::new();
    editor.set_observer(Some(Arc::new(move |ev| {
        fail_obs.lock().expect("fail_evs").push(ev);
    })));
    assert_eq!(
        editor.read_line(&mut state, &mut world, &mut host),
        ReadLineResult::Line(SmallBytes::from("ok"))
    );
    assert_eq!(fail_calls.get(), 4);
    assert!(
        !state
            .ensure_zle_mut()
            .fd_handlers
            .contains_key(&fail_r.as_raw())
    );
    let rem = world.take_pending_signals();
    assert!(rem.contains(sigusr1) && !rem.contains(sigwinch));

    let mut fm = ZleModel::new(false, false);
    let mut fail_lines = vec![format!(r#"{{"state":{}}}"#, fm.state_json())];
    fail_lines.push(fm.apply_inject_signals(true, true));
    let mut evict_idx = None;
    for ev in fail_evs.lock().expect("fail_evs").drain(..) {
        if matches!(ev, ZleTraceEvent::ReadStdinPreempts) && !fm.stdin_ready {
            fail_lines.push(fm.apply_stdin_arrives());
        }
        if let Some(line) = fm.apply_event(ev) {
            if matches!(
                ev,
                ZleTraceEvent::FdHandled {
                    evicted_on_error: true,
                    ..
                }
            ) {
                evict_idx = Some(fail_lines.len());
            }
            fail_lines.push(line);
        }
    }
    let fail_refs: Vec<&str> = fail_lines.iter().map(String::as_str).collect();
    let idx = evict_idx.expect("evicted_on_error event recorded");
    let bad_f = fail_lines[idx]
        .replace(
            r#""handlerRegistered":false"#,
            r#""handlerRegistered":true"#,
        )
        .replace(r#""fdConsecErrors":0"#, r#""fdConsecErrors":4"#);
    assert_ne!(bad_f, fail_lines[idx], "mutant must alter recorded line");
    check_spec("ZleFdWatchFairness", &fail_refs, idx, &[bad_f.as_str()]);

    // Trace 2: healthy noisy `zle -U` handler yields to ready `Fd::STDIN`.
    let (noisy_r, noisy_w) = world.pipe_cloexec().expect("noisy pipe");
    world.write_fd(noisy_w, b"ready").expect("write noisy");
    world.write_fd(stdin_w, b"\r").expect("write enter");
    state
        .ensure_zle_mut()
        .fd_handlers
        .insert(noisy_r.as_raw(), SmallBytes::from("noisy_fn"));

    let noisy_evs: Arc<Mutex<Vec<ZleTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let noisy_obs = Arc::clone(&noisy_evs);
    editor.set_observer(Some(Arc::new(move |ev| {
        noisy_obs.lock().expect("noisy_evs").push(ev);
    })));
    let noisy_calls = std::rc::Rc::new(std::cell::Cell::new(0u8));
    let noisy_cb = std::rc::Rc::clone(&noisy_calls);
    let mut noisy_host = TestZleHost::<MockWorld> {
        on_fd: Some(Box::new(move |st, _w: &mut MockWorld, _h, _fd, _hup| {
            noisy_cb.set(noisy_cb.get() + 1);
            st.ensure_zle_mut().unread_keys.push_front(b'x');
            ExitStatus::SUCCESS
        })),
    };
    assert_eq!(
        editor.read_line(&mut state, &mut world, &mut noisy_host),
        ReadLineResult::Line(SmallBytes::empty())
    );
    assert!(
        noisy_calls.get() >= 1
            && state
                .ensure_zle_mut()
                .fd_handlers
                .contains_key(&noisy_r.as_raw())
    );

    let mut hm = ZleModel::new(true, true);
    let mut healthy_lines = vec![format!(r#"{{"state":{}}}"#, hm.state_json())];
    for ev in noisy_evs.lock().expect("noisy_evs").drain(..) {
        if let Some(line) = hm.apply_event(ev) {
            healthy_lines.push(line);
        }
    }
    let h_refs: Vec<&str> = healthy_lines.iter().map(String::as_str).collect();
    let last_h = healthy_lines.len() - 1;
    let bad_h = healthy_lines[last_h].replace(r#""stdinStarved":false"#, r#""stdinStarved":true"#);
    check_spec("ZleFdWatchFairness", &h_refs, last_h, &[bad_h.as_str()]);

    for fd in [noisy_w, noisy_r, fail_w, fail_r, stdin_w] {
        let _ = world.close_fd(fd);
    }
}
