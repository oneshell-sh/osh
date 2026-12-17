//! `zle -F` file-descriptor multiplexing and `zle -I` / `zle -R` / `zle -M`
//! display-request handling for [`ZleEditor`].

use osh_core::Fd;
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::{RawModeGuard, ZleEditor, sync_term_dimensions};
use crate::input::{SIGINT, SIGWINCH};
use crate::sync::{WidgetContext, pull_from_state, push_to_state};

pub(crate) enum FdPollStep {
    ReadStdin,
    ContinueLoop,
    Accept,
    Interrupt,
}

impl ZleEditor {
    pub(crate) fn poll_and_dispatch_fds<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        raw_guard: &mut RawModeGuard<'_, W>,
        host: &mut H,
        out_fd: Fd,
    ) -> FdPollStep {
        let mut poll_fds = Vec::with_capacity(1 + state.zle_fd_handlers.len());
        poll_fds.push(Fd::STDIN);
        for &raw_fd in state.zle_fd_handlers.keys() {
            if raw_fd != Fd::STDIN.as_raw()
                && let Ok(fd) = Fd::new(raw_fd)
            {
                poll_fds.push(fd);
            }
        }
        let events = match raw_guard.world_mut().poll_readable(&poll_fds, -1) {
            Ok(ev) => ev,
            Err(e) if e.is_interrupted() => {
                let pending = raw_guard.world_mut().take_pending_signals();
                if pending.contains(SIGINT) {
                    return FdPollStep::Interrupt;
                }
                if pending.contains(SIGWINCH) {
                    sync_term_dimensions(state, raw_guard.world(), out_fd);
                    self.render_current(state, raw_guard.world_mut(), out_fd);
                }
                return FdPollStep::ContinueLoop;
            }
            Err(_) => return FdPollStep::ReadStdin,
        };
        if events.is_empty() {
            return FdPollStep::ReadStdin;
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
                state.zle_fd_handlers.remove(&raw_fd);
                continue;
            }
            let Some(handler) = state.zle_fd_handlers.get(&raw_fd).cloned() else {
                continue;
            };
            let is_hup = ev.hangup && !ev.readable;
            self.invoke_fd_handler_synced(
                handler.as_bytes(),
                ev.fd,
                is_hup,
                state,
                raw_guard.world_mut(),
                host,
            );
            if is_hup && state.zle_fd_handlers.get(&raw_fd) == Some(&handler) {
                state.zle_fd_handlers.remove(&raw_fd);
            }
            handled_any = true;
            if std::mem::take(&mut state.zle_send_break) {
                return FdPollStep::Interrupt;
            }
            if std::mem::take(&mut state.zle_accept_line) {
                return FdPollStep::Accept;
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
        if !state.zle_unread_keys.is_empty() || !stdin_ready {
            FdPollStep::ContinueLoop
        } else {
            FdPollStep::ReadStdin
        }
    }

    pub(crate) fn apply_zle_display_requests<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        out_fd: Fd,
    ) -> bool {
        let invalidated = std::mem::take(&mut state.zle_invalidate_requested);
        let redraw = std::mem::take(&mut state.zle_redraw_requested);
        let clear_list = std::mem::take(&mut state.zle_clear_list_requested);
        if clear_list {
            self.completion.clear();
        }
        if invalidated {
            self.renderer.invalidate(world, out_fd);
        }
        invalidated || redraw || clear_list
    }

    fn invoke_fd_handler_synced<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        handler: &[u8],
        fd: Fd,
        is_hup: bool,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let ctx = WidgetContext {
            widget: handler,
            last_widget: self.last_widget.as_bytes(),
            keys: b"",
            keymap: self.active_keymap.as_bytes(),
            pending: self.decoder.pending_len(),
            keys_queued: state.zle_unread_keys.len(),
        };
        let snap = push_to_state(&self.buffer, &ctx, state);
        let prev_active = state.zle_active;
        state.zle_active = true;
        let _ = host.invoke_fd_handler(state, world, handler, fd, is_hup);
        state.zle_active = prev_active;
        pull_from_state(&mut self.buffer, &snap, state);
    }
}
