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
        self.run_widget_args(name, &[], state)
    }

    fn run_widget_args(
        &mut self,
        name: &[u8],
        args: &[SmallBytes],
        state: &mut ShellState,
    ) -> Option<ExitStatus> {
        let name = name.strip_prefix(b".").unwrap_or(name);
        let effective_args = args
            .first()
            .filter(|a| a.as_bytes() == b"--")
            .map_or(args, |_| &args[1..]);
        if name == b"bracketed-paste"
            && let Some(target_var) = effective_args.first()
            && let crate::input::KeyKind::Paste(ref text) = self.widget_event.kind
        {
            let normalized = crate::widgets::normalize_paste_newlines(text);
            state.set_zle_scalar(target_var.as_bytes(), normalized.as_bytes());
            return Some(ExitStatus::SUCCESS);
        }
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

    fn begin_invalidate(&mut self) -> Option<(osh_core::Fd, Vec<u8>)> {
        let fd = self.active_out_fd.unwrap_or(osh_core::Fd::STDERR);
        self.renderer.trash_display().map(|bytes| (fd, bytes))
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

    #[test]
    fn begin_invalidate_is_idempotent_and_reset_prompt_reclaims_multiline_rows() {
        use osh_core::Fd;
        use osh_sys::MockWorld;

        type WidgetCallback = Box<dyn FnMut(&mut ShellState, &mut MockWorld)>;
        struct TestHost {
            prompt: &'static [u8],
            run: Option<WidgetCallback>,
        }
        impl crate::ZleHost<MockWorld> for TestHost {
            fn expand_prompt(
                &mut self,
                _: &mut ShellState,
                _: &mut MockWorld,
                _: &[u8],
            ) -> osh_core::SmallBytes {
                osh_core::SmallBytes::from_slice(self.prompt)
            }
            fn run_hook_list(
                &mut self,
                _: &mut ShellState,
                _: &mut MockWorld,
                _: &[u8],
                _: &[osh_core::SmallBytes],
            ) {
            }
            fn invoke_widget_fn(
                &mut self,
                state: &mut ShellState,
                world: &mut MockWorld,
                _: &[u8],
                _: &[osh_core::SmallBytes],
            ) -> i32 {
                if let Some(f) = self.run.as_mut() {
                    f(state, world);
                }
                0
            }
        }

        let mut ed = crate::ZleEditor::new();
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        ed.active_out_fd = Some(Fd::STDERR);
        let frame = crate::render::RenderFrame {
            prompt: b"\nLINE1\n> ",
            rprompt: b"",
            predisplay: "",
            buffer: "abc",
            cursor_byte: 3,
            postdisplay: "",
            region_highlight: &[],
            zle_highlight: &[],
            nearcolor: false,
            status_line: None,
            menu_rows: &[],
            term_cols: 80,
            clear_screen: false,
            suppress_termcap: false,
            modern_tty: false,
        };
        ed.renderer.render(&mut world, Fd::STDERR, &frame);
        let first = ed.begin_invalidate();
        assert_eq!(first, Some((Fd::STDERR, b"\r\n".to_vec())));
        assert_eq!(ed.begin_invalidate(), None);

        ed.renderer.reclaim_trashed_for_reset();
        let before = world.stderr_bytes().len();
        ed.renderer.render(&mut world, Fd::STDERR, &frame);
        let after = &world.stderr_bytes()[before..];
        assert!(
            after.starts_with(b"\x1b[3A\r\x1b[J"),
            "expected reclaim of 3 rows (2 prompt newlines + 1 trashed), got {after:?}"
        );

        // `zle -I` + `zle reset-prompt` + `accept-line` renders the selected command and CRLF.
        let mut state = ShellState::new(DialectId::Zsh, true);
        state.ensure_zle_mut().widgets.define_user("pick", "pick");
        state
            .ensure_zle_mut()
            .keymaps
            .bind(b"main", b"\x12", "pick");
        let mut tty = MockWorld::new();
        tty.set_tty(Fd::STDIN, "/dev/pts/0");
        tty.set_tty(Fd::STDERR, "/dev/pts/0");
        tty.set_stdin(b"\x12");
        let mut host = TestHost {
            prompt: b"\nLINE1\n> ",
            run: Some(Box::new(|st, _w| {
                let engine = st.zle_ref().and_then(|z| z.engine.clone()).expect("engine");
                let mut guard = engine.lock().expect("lock");
                let _ = guard.begin_invalidate();
                st.ensure_zle_mut().display.trashed = true;
                let _ = guard.run_widget(b"reset-prompt", st);
                st.ensure_zle_mut().display.reset_prompt = true;
                st.publish_zle_line("echo PICKED", "");
                let _ = guard.run_widget(b"accept-line", st);
            })),
        };
        let mut ed = crate::ZleEditor::new();
        let res = ed.read_line(&mut state, &mut tty, &mut host);
        assert_eq!(
            res,
            crate::ReadLineResult::Line(osh_core::SmallBytes::from("echo PICKED"))
        );
        let out = String::from_utf8_lossy(tty.stderr_bytes());
        assert!(
            out.contains("echo PICKED") && out.ends_with("\r\n"),
            "expected selected command and trailing CRLF: {out:?}"
        );

        // `zle -I` + empty BUFFER + `accept-line` without `reset-prompt` (`comptest`) suppresses redraw/CRLF.
        let mut state2 = ShellState::new(DialectId::Zsh, true);
        state2
            .ensure_zle_mut()
            .widgets
            .define_user("finish", "finish");
        state2
            .ensure_zle_mut()
            .keymaps
            .bind(b"main", b"\x18", "finish");
        let mut tty2 = MockWorld::new();
        tty2.set_tty(Fd::STDIN, "/dev/pts/0");
        tty2.set_tty(Fd::STDERR, "/dev/pts/0");
        tty2.set_stdin(b"\x18");
        let mut host2 = TestHost {
            prompt: b"> ",
            run: Some(Box::new(|st, w| {
                let engine = st.zle_ref().and_then(|z| z.engine.clone()).expect("engine");
                let mut guard = engine.lock().expect("lock");
                if let Some((fd, bytes)) = guard.begin_invalidate() {
                    crate::render::write_all_fd(w, fd, &bytes);
                }
                st.ensure_zle_mut().display.trashed = true;
                crate::render::write_all_fd(w, Fd::STDERR, b"COMPTEST_MARKER");
                let _ = guard.run_widget(b"accept-line", st);
            })),
        };
        let mut ed2 = crate::ZleEditor::new();
        let res2 = ed2.read_line(&mut state2, &mut tty2, &mut host2);
        assert_eq!(
            res2,
            crate::ReadLineResult::Line(osh_core::SmallBytes::empty())
        );
        let out2 = String::from_utf8_lossy(tty2.stderr_bytes());
        assert!(
            out2.ends_with("COMPTEST_MARKER"),
            "expected no extra redraw or CRLF after comptest finish: {out2:?}"
        );
    }

    #[test]
    fn emacs_up_down_line_and_bracketed_paste_respect_unset() {
        use osh_core::Fd;
        use osh_sys::MockWorld;

        let mut state = ShellState::new(DialectId::Zsh, true);
        let mut ed = crate::ZleEditor::new();
        ed.buffer
            .set_text_and_cursor_char("echo line1\necho line2".to_owned(), 16);
        let ev = crate::input::KeyEvent::default();
        assert!(ed.run_line_widget(b"up-line", &ev, &mut state).is_some());
        assert_eq!(ed.buffer.cursor_char(), 5);
        assert!(ed.run_line_widget(b"down-line", &ev, &mut state).is_some());
        assert_eq!(ed.buffer.cursor_char(), 16);

        // With `TERM=xterm-256color`, seeding sets `zle_bracketed_paste`; unsetting disables emits.
        let mut state2 = ShellState::new(DialectId::Zsh, true);
        assign(&mut state2, "TERM", Value::Scalar("xterm-256color".into()));
        state2.seed_zle_bracketed_paste();
        assert!(crate::fd_watch::resolve_bracketed_paste_seqs(&state2).is_some());
        let sym_bp = state2
            .core
            .interner
            .lookup(b"zle_bracketed_paste")
            .expect("bp");
        state2.core.scopes.unset_var(sym_bp).expect("unset bp");
        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_tty(Fd::STDERR, "/dev/pts/0");
        world.set_stdin(b"\r");
        struct PromptHost;
        impl crate::ZleHost<MockWorld> for PromptHost {
            fn expand_prompt(
                &mut self,
                _: &mut ShellState,
                _: &mut MockWorld,
                _: &[u8],
            ) -> osh_core::SmallBytes {
                osh_core::SmallBytes::from("> ")
            }
            fn run_hook_list(
                &mut self,
                _: &mut ShellState,
                _: &mut MockWorld,
                _: &[u8],
                _: &[osh_core::SmallBytes],
            ) {
            }
            fn invoke_widget_fn(
                &mut self,
                _: &mut ShellState,
                _: &mut MockWorld,
                _: &[u8],
                _: &[osh_core::SmallBytes],
            ) -> i32 {
                0
            }
        }
        let _ = ed.read_line(&mut state2, &mut world, &mut PromptHost);
        let out = String::from_utf8_lossy(world.stderr_bytes());
        assert!(
            !out.contains("\x1b[?2004h") && !out.contains("\x1b[?2004l"),
            "unset zle_bracketed_paste must suppress ?2004h/?2004l: {out:?}"
        );
    }
}
