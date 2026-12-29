//! `zle -F` file-descriptor multiplexing and `zle -I` / `zle -R` / `zle -M`
//! display-request handling for [`ZleEditor`].

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_state::{DisplayRequest, LineEnd, ShellState};
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::ZleEditor;
use crate::input::{SIGINT, SIGWINCH, ZLE_SIGNAL_MASK};
use crate::raw_mode::RawModeGuard;
use crate::sync::{read_array, sync_term_dimensions};
use crate::trace::{ZleTraceEvent, emit, emit_signal_poll};

/// Maximum consecutive polls a watched fd may stay immediately readable while its
/// handler returns a non-zero status before being auto-unregistered.
pub(crate) const MAX_CONSECUTIVE_FD_ERRORS: u8 = 4;

/// Maximum consecutive immediately-readable cycles a healthy watched fd may fire
/// without any `STDIN` activity before yielding via a short backoff poll.
pub(crate) const MAX_BURST_FD_CYCLES: u8 = 16;

/// Short backoff timeout (in ms) used when polling `STDIN` while noisy fds are throttled.
const THROTTLED_FD_BACKOFF_MS: i32 = 25;

pub(crate) enum FdPollStep {
    ReadStdin,
    ContinueLoop,
    Accept,
    Interrupt,
}

pub(crate) fn stdin_is_ready<W: OsWorld>(world: &mut W) -> bool {
    world
        .poll_readable(&[Fd::STDIN], 0)
        .ok()
        .is_some_and(|evs| {
            evs.iter()
                .any(|e| e.fd == Fd::STDIN && (e.readable || e.hangup))
        })
}

pub(crate) struct AppliedDisplay {
    pub requested_redraw: bool,
    pub was_invalidated: bool,
    pub was_trashed: bool,
    pub reset_prompt: bool,
}

impl AppliedDisplay {
    pub(crate) const fn any(self) -> bool {
        self.requested_redraw || self.was_trashed || self.reset_prompt
    }
}

pub(crate) fn resolve_bracketed_paste_seqs(state: &ShellState) -> Option<(SmallBytes, SmallBytes)> {
    if !crate::render::modern_tty_enabled(state)
        || state.zle_ref().is_some_and(|z| z.tc_transform.is_some())
    {
        return None;
    }
    if state.core.options.dialect == DialectId::Zsh {
        let arr = read_array(state, "zle_bracketed_paste");
        let start = arr.first()?.clone();
        let end = arr.get(1).cloned().unwrap_or_default();
        return Some((start, end));
    }
    Some((
        SmallBytes::from("\x1b[?2004h"),
        SmallBytes::from("\x1b[?2004l"),
    ))
}

impl ZleEditor {
    pub(crate) fn poll_and_dispatch_fds<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        raw_guard: &mut RawModeGuard<'_, W>,
        host: &mut H,
        out_fd: Fd,
    ) -> FdPollStep {
        self.fd_consec_errors.retain(|raw_fd, _| {
            state
                .zle_ref()
                .is_some_and(|z| z.fd_handlers.contains_key(raw_fd))
        });
        self.fd_burst_cycles.retain(|raw_fd, _| {
            state
                .zle_ref()
                .is_some_and(|z| z.fd_handlers.contains_key(raw_fd))
        });
        let mut poll_fds =
            Vec::with_capacity(1 + state.zle_ref().map_or(0, |z| z.fd_handlers.len()));
        poll_fds.push(Fd::STDIN);
        let mut throttled_any = false;
        for &raw_fd in state
            .zle_ref()
            .into_iter()
            .flat_map(|z| z.fd_handlers.keys())
        {
            if raw_fd == Fd::STDIN.as_raw() {
                continue;
            }
            if self
                .fd_burst_cycles
                .get(&raw_fd)
                .is_some_and(|&c| c >= MAX_BURST_FD_CYCLES)
            {
                throttled_any = true;
                continue;
            }
            if let Ok(fd) = Fd::new(raw_fd) {
                poll_fds.push(fd);
            }
        }
        let timeout_ms = if throttled_any {
            THROTTLED_FD_BACKOFF_MS
        } else {
            -1
        };
        let events = match raw_guard.world_mut().poll_readable(&poll_fds, timeout_ms) {
            Ok(ev) => ev,
            Err(e) if e.is_interrupted() => {
                let pending = raw_guard
                    .world_mut()
                    .take_pending_signals_masked(ZLE_SIGNAL_MASK);
                emit_signal_poll(&self.observer.0, pending);
                if pending.contains(SIGINT) {
                    return FdPollStep::Interrupt;
                }
                if pending.contains(SIGWINCH) {
                    sync_term_dimensions(state, raw_guard.world(), out_fd);
                    self.render_current(state, raw_guard.world_mut(), out_fd);
                }
                if state.session.jobs.has_detached_procsubs() {
                    let _ = osh_state::reap_detached_procsubs(state, raw_guard.world_mut());
                }
                return FdPollStep::ContinueLoop;
            }
            Err(_) => return FdPollStep::ReadStdin,
        };
        if events.is_empty() {
            if throttled_any {
                for count in self.fd_burst_cycles.values_mut() {
                    if *count >= MAX_BURST_FD_CYCLES {
                        *count = MAX_BURST_FD_CYCLES - 1;
                    }
                }
                emit(&self.observer.0, ZleTraceEvent::ThrottledBackoffTimeout);
                return FdPollStep::ContinueLoop;
            }
            return FdPollStep::ReadStdin;
        }
        for &polled_fd in &poll_fds {
            if polled_fd == Fd::STDIN {
                continue;
            }
            let raw_fd = polled_fd.as_raw();
            let ready = events
                .iter()
                .any(|ev| ev.fd == polled_fd && (ev.readable || ev.hangup || ev.error));
            if !ready {
                self.fd_consec_errors.remove(&raw_fd);
                self.fd_burst_cycles.remove(&raw_fd);
            }
        }
        let mut stdin_ready = false;
        let mut handled_any = false;
        for ev in events {
            if ev.fd == Fd::STDIN {
                stdin_ready = true;
                continue;
            }
            let raw_fd = ev.fd.as_raw();
            if ev.error {
                state.ensure_zle_mut().fd_handlers.remove(&raw_fd);
                self.fd_consec_errors.remove(&raw_fd);
                self.fd_burst_cycles.remove(&raw_fd);
                continue;
            }
            let Some(handler) = state
                .zle_ref()
                .and_then(|z| z.fd_handlers.get(&raw_fd).cloned())
            else {
                self.fd_consec_errors.remove(&raw_fd);
                self.fd_burst_cycles.remove(&raw_fd);
                continue;
            };
            let is_hup = ev.hangup && !ev.readable;
            let prev_unread_len = state.zle_ref().map_or(0, |z| z.unread_keys.len());

            let status = self.invoke_fd_handler_synced(
                handler.as_bytes(),
                ev.fd,
                is_hup,
                state,
                raw_guard.world_mut(),
                host,
            );
            if state.session.jobs.has_detached_procsubs() {
                let _ = osh_state::reap_detached_procsubs(state, raw_guard.world_mut());
            }
            let injected_unread = state
                .zle_ref()
                .is_some_and(|z| z.unread_keys.len() > prev_unread_len);
            if injected_unread {
                self.fd_injected_unread = true;
            }
            let same_handler =
                state.zle_ref().and_then(|z| z.fd_handlers.get(&raw_fd)) == Some(&handler);
            let mut still_readable = false;
            let mut evicted_on_error = false;
            if is_hup && same_handler {
                state.ensure_zle_mut().fd_handlers.remove(&raw_fd);
                self.fd_consec_errors.remove(&raw_fd);
                self.fd_burst_cycles.remove(&raw_fd);
            } else if same_handler {
                still_readable = raw_guard
                    .world_mut()
                    .poll_readable(&[ev.fd], 0)
                    .ok()
                    .is_some_and(|evs| {
                        evs.iter()
                            .any(|e| e.fd == ev.fd && (e.readable || e.hangup || e.error))
                    });
                if !still_readable {
                    self.fd_consec_errors.remove(&raw_fd);
                    self.fd_burst_cycles.remove(&raw_fd);
                } else if status.is_success() {
                    self.fd_consec_errors.remove(&raw_fd);
                    let burst = self.fd_burst_cycles.entry(raw_fd).or_insert(0);
                    *burst = burst.saturating_add(1);
                } else {
                    let errs = self.fd_consec_errors.entry(raw_fd).or_insert(0);
                    *errs = errs.saturating_add(1);
                    if *errs >= MAX_CONSECUTIVE_FD_ERRORS {
                        state.ensure_zle_mut().fd_handlers.remove(&raw_fd);
                        self.fd_consec_errors.remove(&raw_fd);
                        self.fd_burst_cycles.remove(&raw_fd);
                        evicted_on_error = true;
                    }
                }
            } else {
                self.fd_consec_errors.remove(&raw_fd);
                self.fd_burst_cycles.remove(&raw_fd);
            }
            emit(
                &self.observer.0,
                ZleTraceEvent::FdHandled {
                    raw_fd,
                    status_ok: status.is_success(),
                    still_readable,
                    injected_unread,
                    consec_errors: self.fd_consec_errors.get(&raw_fd).copied().unwrap_or(0),
                    burst_cycles: self.fd_burst_cycles.get(&raw_fd).copied().unwrap_or(0),
                    handler_registered: state
                        .zle_ref()
                        .is_some_and(|z| z.fd_handlers.contains_key(&raw_fd)),
                    evicted_on_error,
                    evicted_healthy: status.is_success()
                        && same_handler
                        && !is_hup
                        && !state
                            .zle_ref()
                            .is_some_and(|z| z.fd_handlers.contains_key(&raw_fd)),
                },
            );
            handled_any = true;
            match state.ensure_zle_mut().take_line_end() {
                Some(LineEnd::Interrupt) => return FdPollStep::Interrupt,
                Some(LineEnd::Accept) => return FdPollStep::Accept,
                None => {}
            }
        }
        if handled_any {
            let _ = self.apply_zle_display_requests(state, raw_guard.world_mut(), out_fd);
            self.invoke_lifecycle_widget(
                b"zle-line-pre-redraw",
                state,
                raw_guard.world_mut(),
                host,
            );
            let _ = self.apply_zle_display_requests(state, raw_guard.world_mut(), out_fd);
            self.render_current(state, raw_guard.world_mut(), out_fd);
        }
        let stdin_now_ready = stdin_ready || (handled_any && stdin_is_ready(raw_guard.world_mut()));
        if stdin_now_ready {
            self.fd_burst_cycles.clear();
            emit(&self.observer.0, ZleTraceEvent::ReadStdinPreempts);
            FdPollStep::ReadStdin
        } else {
            FdPollStep::ContinueLoop
        }
    }

    pub(crate) fn apply_zle_display_requests<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        out_fd: Fd,
    ) -> AppliedDisplay {
        let DisplayRequest {
            invalidate,
            redraw,
            clear_list,
            trashed,
            reset_prompt,
        } = std::mem::take(&mut state.ensure_zle_mut().display);
        if clear_list {
            self.completion.clear();
            if state.completion_ref().is_some_and(|c| c.menu.active) {
                state.ensure_completion_mut().reset_menu();
            }
        }
        if invalidate {
            self.renderer.invalidate(world, out_fd);
        } else if redraw {
            self.renderer.invalidate_prompt();
        }
        AppliedDisplay {
            requested_redraw: invalidate || redraw || clear_list,
            was_invalidated: invalidate,
            was_trashed: trashed,
            reset_prompt,
        }
    }

    pub(crate) fn finalize_accept_display<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        disp: AppliedDisplay,
        dirty_render: bool,
        state: &mut ShellState,
        raw_guard: &mut RawModeGuard<'_, W>,
        host: &mut H,
        out_fd: Fd,
    ) -> SmallBytes {
        let suppress_final_frame = (disp.was_invalidated || disp.was_trashed)
            && self.buffer.is_completely_empty()
            && !disp.reset_prompt;
        if suppress_final_frame {
            self.clear_next_frame = false;
            self.invoke_lifecycle_widget(b"zle-line-finish", state, raw_guard.world_mut(), host);
            let raw_line = self.buffer.full_line();
            raw_guard.restore_now();
            self.renderer.reset();
            return raw_line;
        }
        if disp.requested_redraw && state.zle_ref().is_some_and(|z| z.status_msg.is_some()) {
            self.render_current(state, raw_guard.world_mut(), out_fd);
        }
        let needs_clean_redraw = self.renderer.had_overlay()
            || !self.buffer.postdisplay().is_empty()
            || self.completion.is_active()
            || state.zle_ref().is_some_and(|z| z.status_msg.is_some());
        let needs_accept_render =
            needs_clean_redraw || dirty_render || disp.was_trashed || disp.reset_prompt;
        if needs_accept_render {
            if needs_clean_redraw {
                self.buffer.clear_postdisplay();
                self.completion.clear();
                state.ensure_zle_mut().status_msg = None;
            }
            if dirty_render || disp.was_trashed || disp.reset_prompt {
                self.invoke_lifecycle_widget(
                    b"zle-line-pre-redraw",
                    state,
                    raw_guard.world_mut(),
                    host,
                );
            }
            self.render_current(state, raw_guard.world_mut(), out_fd);
        }
        self.invoke_lifecycle_widget(b"zle-line-finish", state, raw_guard.world_mut(), host);
        let raw_line = self.buffer.full_line();
        raw_guard.restore_now();
        self.renderer
            .finish_line(raw_guard.world_mut(), out_fd, b"\r\n");
        raw_line
    }

    fn invoke_fd_handler_synced<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        handler: &[u8],
        fd: Fd,
        is_hup: bool,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> ExitStatus {
        self.run_with_line_vars(handler, b"", state, |state| {
            host.invoke_fd_handler(state, world, handler, fd, is_hup)
        })
    }
}
