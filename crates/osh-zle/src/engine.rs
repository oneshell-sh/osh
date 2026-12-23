//! Runs user widgets with the editor lent to [`ShellState`], so `zle <builtin-widget>` inside a
//! widget function drives this editor instead of a detached copy of the line.

use std::sync::{Arc, Mutex, PoisonError};

use osh_core::{ExitStatus, SmallBytes};
use osh_state::{LineEnd, SharedZleEngine, ShellState, ZleEngine};
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::{LoopAction, ZleEditor};
use crate::input::KeyEvent;
use crate::sync::{SyncSnapshot, WidgetContext, pull_from_state, push_to_state};
use crate::widgets::HOST_WIDGETS;

impl ZleEngine for ZleEditor {
    fn run_widget(&mut self, name: &[u8], state: &mut ShellState) -> Option<ExitStatus> {
        let name = name.strip_prefix(b".").unwrap_or(name);
        let (text, cursor) = state.resolve_zle_line();
        if text != self.buffer.text() {
            self.buffer.set_text_and_cursor_char(text, cursor);
        } else {
            self.buffer.set_cursor_char(cursor);
        }

        let event = self.widget_event.clone();
        match self.run_line_widget(name, &event, state) {
            Some(LoopAction::Accept) => state.ensure_zle_mut().end_line(LineEnd::Accept),
            Some(LoopAction::Interrupt) => state.ensure_zle_mut().end_line(LineEnd::Interrupt),
            Some(LoopAction::Continue | LoopAction::Eof) => {
                state.publish_zle_line(self.buffer.lbuffer(), self.buffer.rbuffer());
            }
            // The host is busy executing the widget function, so these run right after it.
            None if HOST_WIDGETS.contains(&name) => {
                self.deferred_widgets.push(SmallBytes::from_slice(name));
            }
            None => return None,
        }
        Some(ExitStatus::SUCCESS)
    }
}

impl ZleEditor {
    /// Publishes the line to `$BUFFER` and friends, lends the editor to `state` while `run`
    /// executes, then reads the line back.
    pub(crate) fn run_with_line_vars<R>(
        &mut self,
        widget: &[u8],
        keys: &[u8],
        state: &mut ShellState,
        run: impl FnOnce(&mut ShellState) -> R,
    ) -> R {
        let ctx = WidgetContext {
            widget,
            last_widget: self.last_widget.as_bytes(),
            keys,
            keymap: self.active_keymap.as_bytes(),
            pending: self.decoder.pending_len(),
            keys_queued: state.zle_ref().map_or(0, |z| z.unread_keys.len()),
            undo_change_no: self
                .buffer
                .change_no()
                .wrapping_add(self.vi.undo.change_no()),
            histno: self.history_nav.histno(&state.session.history),
        };
        let snap = push_to_state(&self.buffer, &self.vi.registers, &ctx, state);
        let prev_active = std::mem::replace(&mut state.ensure_zle_mut().active, true);
        let lent = Arc::new(Mutex::new(std::mem::take(self)));
        let prev_engine = state
            .ensure_zle_mut()
            .engine
            .replace(Arc::clone(&lent) as SharedZleEngine);

        struct RestoreLentEditor<'a> {
            editor: &'a mut ZleEditor,
            lent: Arc<Mutex<ZleEditor>>,
            state: &'a mut ShellState,
            prev_engine: Option<SharedZleEngine>,
            prev_active: bool,
            snap: Option<SyncSnapshot>,
        }

        impl Drop for RestoreLentEditor<'_> {
            fn drop(&mut self) {
                let zle = self.state.ensure_zle_mut();
                zle.engine = self.prev_engine.take();
                zle.active = self.prev_active;
                *self.editor =
                    std::mem::take(&mut *self.lent.lock().unwrap_or_else(PoisonError::into_inner));
                if let Some(snap) = self.snap.take() {
                    pull_from_state(
                        &mut self.editor.buffer,
                        &mut self.editor.vi.registers,
                        snap,
                        self.state,
                    );
                }
            }
        }

        let guard = RestoreLentEditor {
            editor: self,
            lent,
            state,
            prev_engine,
            prev_active,
            snap: Some(snap),
        };
        run(guard.state)
    }

    pub(crate) fn invoke_user_widget<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        widget_name: &[u8],
        func_name: &[u8],
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        self.invoke_widget_common(
            widget_name,
            event,
            state,
            world,
            host,
            |state, world, host| host.invoke_widget_fn(state, world, func_name, &[]),
        );
    }

    pub(crate) fn invoke_lifecycle_widget<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        widget_name: &[u8],
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let Some(osh_state::WidgetKind::User(func_name)) = state
            .zle_ref()
            .and_then(|z| z.widgets.get(widget_name).cloned())
        else {
            return;
        };
        let event = KeyEvent::default();
        self.invoke_user_widget(
            widget_name,
            func_name.as_bytes(),
            &event,
            state,
            world,
            host,
        );
    }

    pub(crate) fn invoke_widget_common<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        widget_name: &[u8],
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
        call: impl FnOnce(&mut ShellState, &mut W, &mut H) -> i32,
    ) {
        let prev_unread_len = state.zle_ref().map_or(0, |z| z.unread_keys.len());
        let prev_event = std::mem::replace(&mut self.widget_event, event.clone());
        self.run_with_line_vars(widget_name, event.raw.as_bytes(), state, |state| {
            call(state, world, host)
        });
        self.widget_event = prev_event;
        if state
            .completion_ref()
            .is_some_and(|c| c.overlay_action != osh_state::comp_state::CompOverlayAction::None)
        {
            match state.ensure_completion_mut().take_overlay_action() {
                osh_state::comp_state::CompOverlayAction::None => {}
                osh_state::comp_state::CompOverlayAction::Show(overlay) => {
                    self.completion.install_overlay(overlay);
                }
                osh_state::comp_state::CompOverlayAction::Clear => self.completion.clear(),
            }
        }
        if state
            .zle_ref()
            .is_some_and(|z| z.unread_keys.len() > prev_unread_len)
        {
            self.fd_injected_unread = false;
        }
        self.run_keymap_hook(state, world, host);
        for name in std::mem::take(&mut self.deferred_widgets) {
            match self.run_builtin_widget(name.as_bytes(), event, state, world, host) {
                LoopAction::Accept => state.ensure_zle_mut().end_line(LineEnd::Accept),
                LoopAction::Interrupt => state.ensure_zle_mut().end_line(LineEnd::Interrupt),
                LoopAction::Continue | LoopAction::Eof => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus};
    use osh_state::{ShellState, Value, VarFlags, ZleEngine};

    use crate::ZleEditor;

    fn assign(state: &mut ShellState, name: &str, val: Value) {
        let sym = state.intern_str(name);
        state
            .core
            .scopes
            .declare_local(sym, Some(val), VarFlags::empty())
            .expect("ZLE parameters are writable");
    }

    fn line_after(widgets: &[&str], state: &mut ShellState, ed: &mut ZleEditor) -> (String, usize) {
        for w in widgets {
            let status = ed.run_widget(w.as_bytes(), state);
            assert_eq!(status, Some(ExitStatus::SUCCESS), "{w}");
        }
        state.resolve_zle_line()
    }

    #[test]
    fn builtin_widgets_act_on_parameters_the_widget_function_changed() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        let mut ed = ZleEditor::new();
        state.publish_zle_line("echo hel", "");

        // `zsh-autosuggestions` accept: append the suggestion to `$BUFFER`, then move to the end.
        assign(
            &mut state,
            "BUFFER",
            Value::Scalar("echo hello big world".into()),
        );
        let moved = line_after(&["forward-word"], &mut state, &mut ed);
        assert_eq!(moved, ("echo hello big world".to_owned(), 11));
        let moved = line_after(&["end-of-line"], &mut state, &mut ed);
        assert_eq!(moved, ("echo hello big world".to_owned(), 20));

        // The kill ring survives between widget calls.
        let yanked = line_after(
            &["backward-kill-word", "beginning-of-line", "yank"],
            &mut state,
            &mut ed,
        );
        assert_eq!(yanked, ("worldecho hello big ".to_owned(), 5));

        // `$LBUFFER` assigned after a built-in widget is not shadowed by the older `$BUFFER`.
        assign(&mut state, "LBUFFER", Value::Scalar("print ".into()));
        assert_eq!(
            state.resolve_zle_line(),
            ("print echo hello big ".to_owned(), 6)
        );
        assert_eq!(ed.run_widget(b"no-such-widget", &mut state), None);
    }

    #[test]
    fn history_and_cursor_bounds_work_from_inside_a_widget() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        state.session.history.push(0, "first");
        state.session.history.push(0, "second");
        let mut ed = ZleEditor::new();
        state.publish_zle_line("", "");
        let up = line_after(&["up-line-or-history"], &mut state, &mut ed);
        assert_eq!(up.0, "second");
        let up = line_after(&["up-line-or-history"], &mut state, &mut ed);
        assert_eq!(up.0, "first");
        let down = line_after(&["down-line-or-history"], &mut state, &mut ed);
        assert_eq!(down.0, "second");

        assign(&mut state, "CURSOR", Value::Integer(99));
        assert_eq!(state.resolve_zle_line().1, 6);
        assign(&mut state, "CURSOR", Value::Integer(-3));
        assert_eq!(state.resolve_zle_line().1, 0);
    }

    #[test]
    fn run_with_line_vars_restores_editor_and_state_on_panic() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        let mut ed = ZleEditor::new();
        ed.buffer
            .set_text_and_cursor_char("echo original".to_owned(), 5);
        ed.last_widget = "prev-widget".into();

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ed.run_with_line_vars(b"panic-widget", b"x", &mut state, |st| {
                assert!(st.zle_ref().is_some_and(|z| z.active));
                assert!(st.zle_ref().is_some_and(|z| z.engine.is_some()));
                assign(st, "BUFFER", Value::Scalar("echo changed".into()));
                assign(st, "CURSOR", Value::Integer(12));
                panic!("boom inside widget");
            });
        }));

        assert!(res.is_err());
        assert!(state.zle_ref().is_some_and(|z| !z.active));
        assert!(state.zle_ref().is_some_and(|z| z.engine.is_none()));
        assert_eq!(ed.last_widget.as_bytes(), b"prev-widget");
        assert_eq!(ed.buffer.text(), "echo changed");
        assert_eq!(ed.buffer.cursor_char(), 12);
    }
}
