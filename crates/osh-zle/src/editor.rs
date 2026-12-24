//! Interactive Zsh Line Editor lifecycle, RAII terminal raw-mode guard, and
//! built-in / user widget dispatch loop.

use std::collections::BTreeMap;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{KeyBinding, LineEnd, ShellState, WidgetKind};
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::buffer::EditBuffer;
use crate::completion::CompletionSession;
use crate::fd_watch::{FdPollStep, stdin_is_ready};
use crate::history_expand::expand_history_line_mut;
use crate::history_search::{HistoryNavigator, ISearchState};
use crate::input::{
    KeyDecoder, KeyEvent, KeyKind, ReadKeyOutcome, SIGINT, SIGWINCH, ZLE_SIGNAL_MASK,
};
use crate::keymap::{
    has_binding_or_bash_rl, has_prefix_or_bash_rl, keymap_uses_standalone_esc,
    lookup_binding_with_overlay, read_keytimeout_ms, resolve_widget_kind,
    resolve_widget_name_with_overlay,
};
use crate::raw_mode::RawModeGuard;
use crate::render::{RenderFrame, ScreenRenderer, write_all_fd};
use crate::sync::{
    read_array, read_scalar_bytes, record_history, select_output_fd, sync_term_dimensions,
};
use crate::trace::{ZleObserverSlot, ZleTraceEvent, emit, emit_signal_poll};
use crate::vi::ViState;
use crate::vi::ops::is_vi_range_widget;

/// Default fallback prompt when neither `$PROMPT` nor `$PS1` is set.
const DEFAULT_PROMPT_SPEC: &[u8] = b"%m%# ";

/// Default fallback continuation prompt when neither `$PROMPT2` nor `$PS2` is set.
const DEFAULT_PS2_SPEC: &[u8] = b"> ";

/// Default fallback terminal width when `term_size` is unavailable.
const DEFAULT_TERM_COLS: usize = 80;

/// Outcome of one interactive [`ZleEditor::read_line`] invocation.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ReadLineResult {
    /// User accepted a complete command line (which may be empty on bare Enter).
    Line(SmallBytes),
    /// End-of-file (`^D` on an empty line or closed `STDIN`).
    Eof,
    /// Interrupted by `^C` or pending `SIGINT`.
    Interrupted,
}

pub(crate) enum LoopAction {
    Continue,
    Accept,
    Eof,
    Interrupt,
}

impl From<LineEnd> for LoopAction {
    fn from(end: LineEnd) -> Self {
        match end {
            LineEnd::Accept => Self::Accept,
            LineEnd::Interrupt => Self::Interrupt,
        }
    }
}

/// Stateful Zsh Line Editor instance with zero global mutable state and zero threads.
#[derive(Clone, Default, Debug)]
pub struct ZleEditor {
    pub(crate) buffer: EditBuffer,
    pub(crate) decoder: KeyDecoder,
    pub(crate) renderer: ScreenRenderer,
    pub(crate) history_nav: HistoryNavigator,
    pub(crate) isearch: Option<ISearchState>,
    pub(crate) completion: CompletionSession,
    pub(crate) active_keymap: SmallBytes,
    pub(crate) last_widget: SmallBytes,
    pub(crate) quote_next: bool,
    pub(crate) vi: ViState,
    output_fd_override: Option<Fd>,
    prompt_expanded: SmallBytes,
    rprompt_expanded: SmallBytes,
    pub(crate) clear_next_frame: bool,
    pub(crate) fd_consec_errors: BTreeMap<i32, u8>,
    pub(crate) fd_burst_cycles: BTreeMap<i32, u8>,
    pub(crate) fd_injected_unread: bool,
    pub(crate) macro_depth: u8,
    /// Set by [`Self::switch_keymap`] until `zle-keymap-select` has run.
    pub(crate) keymap_changed: bool,
    /// Key event that triggered the running user widget.
    pub(crate) widget_event: KeyEvent,
    /// Host-dependent widgets requested by the running user widget.
    pub(crate) deferred_widgets: Vec<SmallBytes>,
    pub(crate) observer: ZleObserverSlot,
}

impl ZleEditor {
    /// Creates a fresh ZLE editor instance.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a ZLE editor writing rendered terminal frames to `fd`.
    #[must_use]
    pub fn with_output_fd(fd: Fd) -> Self {
        Self {
            output_fd_override: Some(fd),
            ..Self::default()
        }
    }

    /// Overrides the output descriptor used for terminal rendering.
    pub fn set_output_fd(&mut self, fd: Fd) {
        self.output_fd_override = Some(fd);
    }

    /// Borrows the current editing buffer.
    #[inline]
    #[must_use]
    pub fn buffer(&self) -> &EditBuffer {
        &self.buffer
    }

    /// Runs one complete interactive line-editing lifecycle until line acceptance,
    /// EOF (`^D` on empty line), or interruption (`^C` / `SIGINT`).
    pub fn read_line<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> ReadLineResult {
        self.buffer.reset_for_new_line();
        self.history_nav.reset();
        self.isearch = None;
        self.completion.clear();
        if state.completion_ref().is_some_and(|c| c.menu.active) {
            state.ensure_completion_mut().reset_menu();
        }
        self.renderer.reset();
        self.quote_next = false;
        self.clear_next_frame = false;
        self.fd_consec_errors.clear();
        self.fd_burst_cycles.clear();
        self.macro_depth = 0;
        if state.zle_ref().is_none_or(|z| z.unread_keys.is_empty()) {
            self.fd_injected_unread = false;
        }
        state.start_zle_line();
        self.active_keymap = SmallBytes::from_slice(state.ensure_zle_mut().keymaps.main_target());
        self.last_widget = SmallBytes::empty();
        if let Some(pushed) = state.session.buffer_stack.pop() {
            let text = String::from_utf8_lossy(pushed.as_bytes()).into_owned();
            let end = text.len();
            self.buffer.set_text_and_cursor_byte(text, end);
        }
        let overstrike = state.get_zsh_option("overstrike").unwrap_or(false);
        self.vi.reset_for_new_line(
            self.buffer.text(),
            self.buffer.cursor_byte(),
            self.active_keymap.as_bytes() == b"viins",
            overstrike,
        );

        let out_fd = self
            .output_fd_override
            .unwrap_or_else(|| select_output_fd(world));

        // 1. Run `zle-line-init` user hook if registered.
        self.invoke_lifecycle_widget(b"zle-line-init", state, world, host);

        // 2. Enter raw terminal mode under a strict RAII restore guard.
        let mut raw_guard = RawModeGuard::enter(world, Fd::STDIN, self.observer.0.clone());
        if crate::render::modern_tty_enabled(state) && raw_guard.world().isatty(out_fd) {
            raw_guard.enable_bracketed_paste(out_fd);
        }

        // 3. Expand primary prompt and right prompt.
        self.expand_primary_prompts(state, raw_guard.world_mut(), host);

        // Run initial `zle-line-pre-redraw` hook and paint initial prompt.
        self.invoke_lifecycle_widget(b"zle-line-pre-redraw", state, raw_guard.world_mut(), host);
        let _ = self.apply_zle_display_requests(state, raw_guard.world_mut(), out_fd);
        self.render_current(state, raw_guard.world_mut(), out_fd);
        host.on_prompt_rendered(state, raw_guard.world_mut());

        // 4. Main key-reading and widget-dispatch loop.
        let mut dirty_render = false;
        loop {
            let pending = raw_guard
                .world_mut()
                .take_pending_signals_masked(ZLE_SIGNAL_MASK);
            emit_signal_poll(&self.observer.0, pending);
            if pending.contains(SIGINT) {
                return self.finish_interrupted(state, &mut raw_guard, out_fd);
            }
            if pending.contains(SIGWINCH) {
                sync_term_dimensions(state, raw_guard.world(), out_fd);
                self.render_current(state, raw_guard.world_mut(), out_fd);
            }

            // Drain `zle -U` unread keys ahead of buffered type-ahead / raw stdin, while
            // yielding to ready `Fd::STDIN` when unread keys were injected by a `zle -F` handler.
            let defer_fd_unread = self.fd_injected_unread
                && state.zle_ref().is_some_and(|z| !z.unread_keys.is_empty())
                && (self.decoder.pending_len() > 0 || stdin_is_ready(raw_guard.world_mut()));
            if !defer_fd_unread && state.zle_ref().is_some_and(|z| !z.unread_keys.is_empty()) {
                let was_inj = std::mem::take(&mut self.fd_injected_unread);
                self.decoder
                    .prepend_unread(&mut state.ensure_zle_mut().unread_keys);
                if was_inj && self.observer.0.is_some() {
                    let sr = stdin_is_ready(raw_guard.world_mut());
                    emit(
                        &self.observer.0,
                        ZleTraceEvent::ConsumeFdInjectedUnread { stdin_ready: sr },
                    );
                }
            }

            // A hook such as `zle-line-init` can end the line before any key is read.
            let pre_action = if let Some(end) = state.ensure_zle_mut().take_line_end() {
                Some(end.into())
            } else if self.decoder.pending_len() == 0
                && !defer_fd_unread
                && state.zle_ref().is_some_and(|z| !z.fd_handlers.is_empty())
            {
                match self.poll_and_dispatch_fds(state, &mut raw_guard, host, out_fd) {
                    FdPollStep::ContinueLoop => continue,
                    FdPollStep::Accept => Some(LoopAction::Accept),
                    FdPollStep::Interrupt => {
                        return self.finish_interrupted(state, &mut raw_guard, out_fd);
                    }
                    FdPollStep::ReadStdin => None,
                }
            } else {
                None
            };

            let (action, is_char_event) = if let Some(act) = pre_action {
                (act, false)
            } else {
                let esc_standalone = self.completion.is_active()
                    || keymap_uses_standalone_esc(state, self.active_keymap.as_bytes());
                let active_km = self.active_keymap.clone();
                let overlay_km = self
                    .vi
                    .overlay_keymap(active_km.as_bytes(), self.buffer.region_active_mode());
                let literal_mode = std::mem::take(&mut self.quote_next);
                let pending_arg = self.vi.pending_arg.take();
                let outcome = if literal_mode || pending_arg.is_some() {
                    self.decoder.next_literal(raw_guard.world_mut(), Fd::STDIN)
                } else {
                    if self.decoder.pending_len() == 0 {
                        self.macro_depth = 0;
                    }
                    let keytimeout_ms = read_keytimeout_ms(state);
                    self.decoder.next_event_with_prefix(
                        raw_guard.world_mut(),
                        Fd::STDIN,
                        esc_standalone,
                        keytimeout_ms,
                        |seq| has_binding_or_bash_rl(state, active_km.as_bytes(), overlay_km, seq),
                        |pfx| has_prefix_or_bash_rl(state, active_km.as_bytes(), overlay_km, pfx),
                    )
                };

                let event = match outcome {
                    ReadKeyOutcome::Interrupted => {
                        return self.finish_interrupted(state, &mut raw_guard, out_fd);
                    }
                    ReadKeyOutcome::Resize => {
                        sync_term_dimensions(state, raw_guard.world(), out_fd);
                        self.render_current(state, raw_guard.world_mut(), out_fd);
                        continue;
                    }
                    ReadKeyOutcome::Eof => {
                        if self.buffer.is_completely_empty() {
                            raw_guard.restore_now();
                            return ReadLineResult::Eof;
                        }
                        let line = self.buffer.full_line();
                        raw_guard.restore_now();
                        return ReadLineResult::Line(line);
                    }
                    ReadKeyOutcome::Event(ev) => ev,
                };

                // Clear prior ephemeral `zle -M` / `zle -R` status message on next key.
                state.ensure_zle_mut().status_msg = None;

                let act = if literal_mode {
                    if let KeyKind::Char(ch) = event.kind {
                        if self.active_keymap.as_bytes() == b"viins" {
                            self.vi_insert_char_raw(ch, self.vi.replace_mode);
                        } else {
                            self.buffer.insert_char(ch);
                            self.history_nav.reset();
                        }
                    }
                    self.last_widget = SmallBytes::from("quoted-insert");
                    LoopAction::Continue
                } else if let Some(arg) = pending_arg {
                    let action = self.handle_vi_char_arg(arg, &event, state);
                    self.run_keymap_hook(state, raw_guard.world_mut(), host);
                    action
                } else if self.isearch.is_some() {
                    self.handle_isearch_key(&event, state)
                } else if self.completion.is_active() {
                    let term_cols = self.current_term_cols(raw_guard.world(), out_fd);
                    if let Some(menu_action) =
                        self.handle_completion_menu_key(&event, term_cols, state)
                    {
                        menu_action
                    } else {
                        self.dispatch_key(&event, state, raw_guard.world_mut(), host)
                    }
                } else {
                    self.dispatch_key(&event, state, raw_guard.world_mut(), host)
                };
                (act, matches!(event.kind, KeyKind::Char(_)))
            };

            match action {
                LoopAction::Continue => {
                    let requested_redraw =
                        self.apply_zle_display_requests(state, raw_guard.world_mut(), out_fd);
                    let coalesce_redraw = !requested_redraw
                        && state.zle_ref().is_none_or(|z| z.status_msg.is_none())
                        && state.zle_ref().is_none_or(|z| z.unread_keys.is_empty())
                        && self.decoder.next_pending_is_plain_or_enter()
                        && is_char_event
                        && self.isearch.is_none()
                        && !self.completion.is_active()
                        && self.buffer.postdisplay().is_empty()
                        && (self.last_widget.as_bytes() == b"self-insert"
                            || self.last_widget.as_bytes().ends_with(b"self-insert"));
                    if coalesce_redraw {
                        dirty_render = true;
                    } else {
                        self.invoke_lifecycle_widget(
                            b"zle-line-pre-redraw",
                            state,
                            raw_guard.world_mut(),
                            host,
                        );
                        let _ =
                            self.apply_zle_display_requests(state, raw_guard.world_mut(), out_fd);
                        self.render_current(state, raw_guard.world_mut(), out_fd);
                        dirty_render = false;
                    }
                }
                LoopAction::Accept => {
                    let was_invalidated = state.zle_ref().is_some_and(|z| z.display.invalidate);
                    let requested_redraw =
                        self.apply_zle_display_requests(state, raw_guard.world_mut(), out_fd);
                    let full = self.buffer.full_line();
                    if !host.is_line_complete(full.as_bytes()) {
                        let had_overlay = self.renderer.had_overlay()
                            || !self.buffer.postdisplay().is_empty()
                            || self.completion.is_active()
                            || state.zle_ref().is_some_and(|z| z.status_msg.is_some());
                        if had_overlay || dirty_render || requested_redraw {
                            if had_overlay {
                                self.buffer.clear_postdisplay();
                                self.completion.clear();
                                state.ensure_zle_mut().status_msg = None;
                            }
                            if dirty_render {
                                self.invoke_lifecycle_widget(
                                    b"zle-line-pre-redraw",
                                    state,
                                    raw_guard.world_mut(),
                                    host,
                                );
                            }
                            self.render_current(state, raw_guard.world_mut(), out_fd);
                            dirty_render = false;
                        }
                        self.buffer.commit_line_to_prebuffer();
                        self.completion.clear();
                        self.isearch = None;
                        state.ensure_zle_mut().status_msg = None;
                        self.renderer
                            .finish_line(raw_guard.world_mut(), out_fd, b"\r\n");
                        self.expand_continuation_prompt(state, raw_guard.world_mut(), host);
                        self.invoke_lifecycle_widget(
                            b"zle-line-pre-redraw",
                            state,
                            raw_guard.world_mut(),
                            host,
                        );
                        self.render_current(state, raw_guard.world_mut(), out_fd);
                        continue;
                    }
                    if requested_redraw && state.zle_ref().is_some_and(|z| z.status_msg.is_some()) {
                        self.render_current(state, raw_guard.world_mut(), out_fd);
                    }
                    let needs_clean_redraw = self.renderer.had_overlay()
                        || !self.buffer.postdisplay().is_empty()
                        || self.completion.is_active()
                        || state.zle_ref().is_some_and(|z| z.status_msg.is_some());
                    if needs_clean_redraw || dirty_render {
                        if needs_clean_redraw {
                            self.buffer.clear_postdisplay();
                            self.completion.clear();
                            state.ensure_zle_mut().status_msg = None;
                        }
                        if dirty_render {
                            self.invoke_lifecycle_widget(
                                b"zle-line-pre-redraw",
                                state,
                                raw_guard.world_mut(),
                                host,
                            );
                        }
                        self.render_current(state, raw_guard.world_mut(), out_fd);
                    }
                    self.invoke_lifecycle_widget(
                        b"zle-line-finish",
                        state,
                        raw_guard.world_mut(),
                        host,
                    );
                    let raw_line = self.buffer.full_line();
                    raw_guard.restore_now();
                    if was_invalidated {
                        self.renderer.reset();
                    } else {
                        self.renderer
                            .finish_line(raw_guard.world_mut(), out_fd, b"\r\n");
                    }

                    let final_line = if state.get_zsh_option("bang_hist").unwrap_or(true) {
                        let cwd = raw_guard.world().getcwd().map_or_else(
                            |_| std::path::PathBuf::from("/"),
                            |c| {
                                std::path::PathBuf::from(
                                    String::from_utf8_lossy(c.as_bytes()).into_owned(),
                                )
                            },
                        );
                        match expand_history_line_mut(
                            raw_line.as_bytes(),
                            &mut state.session.history,
                            &cwd,
                        ) {
                            Ok(outcome) => {
                                if outcome.expanded {
                                    write_all_fd(
                                        raw_guard.world_mut(),
                                        out_fd,
                                        outcome.line.as_bytes(),
                                    );
                                    write_all_fd(raw_guard.world_mut(), out_fd, b"\n");
                                }
                                outcome.line
                            }
                            Err(err) => {
                                let msg = format!("osh: {err}\n");
                                write_all_fd(raw_guard.world_mut(), out_fd, msg.as_bytes());
                                state.core.last_status = ExitStatus::FAILURE;
                                return ReadLineResult::Line(SmallBytes::empty());
                            }
                        }
                    } else {
                        raw_line
                    };

                    record_history(state, raw_guard.world(), &final_line);
                    return ReadLineResult::Line(final_line);
                }
                LoopAction::Eof => {
                    let had_overlay = self.renderer.had_overlay()
                        || !self.buffer.postdisplay().is_empty()
                        || self.completion.is_active()
                        || state.zle_ref().is_some_and(|z| z.status_msg.is_some());
                    if had_overlay {
                        self.buffer.clear_postdisplay();
                        self.completion.clear();
                        state.ensure_zle_mut().status_msg = None;
                        self.render_current(state, raw_guard.world_mut(), out_fd);
                    }
                    raw_guard.restore_now();
                    self.renderer
                        .finish_line(raw_guard.world_mut(), out_fd, b"\r\n");
                    return ReadLineResult::Eof;
                }
                LoopAction::Interrupt => {
                    return self.finish_interrupted(state, &mut raw_guard, out_fd);
                }
            }
        }
    }

    fn finish_interrupted<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        raw_guard: &mut RawModeGuard<'_, W>,
        out_fd: Fd,
    ) -> ReadLineResult {
        let had_overlay = self.renderer.had_overlay()
            || !self.buffer.postdisplay().is_empty()
            || self.isearch.is_some()
            || self.completion.is_active()
            || state.zle_ref().is_some_and(|z| z.status_msg.is_some());
        self.buffer.clear_postdisplay();
        self.isearch = None;
        self.completion.clear();
        state.ensure_zle_mut().status_msg = None;
        if had_overlay {
            self.render_current(state, raw_guard.world_mut(), out_fd);
        }
        raw_guard.restore_now();
        self.renderer
            .finish_line(raw_guard.world_mut(), out_fd, b"^C\r\n");
        ReadLineResult::Interrupted
    }

    fn dispatch_key<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> LoopAction {
        // Zsh `zlecore` / POSIX EOF rule: pressing `^D` on a completely empty buffer exits the
        // shell BEFORE dispatching any widget (even when `compinit`, `zsh-autosuggestions`, or
        // `zsh-syntax-highlighting` wraps `delete-char-or-list`), unless `ignore_eof` is set.
        if event.kind == KeyKind::Ctrl(b'D')
            && self.buffer.is_completely_empty()
            && !state.get_zsh_option("ignore_eof").unwrap_or(false)
        {
            return LoopAction::Eof;
        }
        if let Some(action) = self.try_dispatch_bash_rl(event, state, world, host) {
            return action;
        }
        let overlay_km = self.vi.overlay_keymap(
            self.active_keymap.as_bytes(),
            self.buffer.region_active_mode(),
        );
        if let Some(KeyBinding::StringMacro(rep)) = lookup_binding_with_overlay(
            state,
            self.active_keymap.as_bytes(),
            overlay_km,
            event.raw.as_bytes(),
        )
        .cloned()
        {
            if self.macro_depth < 64 {
                self.macro_depth = self.macro_depth.saturating_add(1);
                self.decoder.prepend_bytes(rep.as_bytes());
            }
            return LoopAction::Continue;
        }
        let Some(widget_name) = resolve_widget_name_with_overlay(
            state,
            self.active_keymap.as_bytes(),
            overlay_km,
            event,
        ) else {
            return LoopAction::Continue;
        };

        let is_completion_widget = matches!(
            widget_name.as_bytes(),
            b"expand-or-complete"
                | b"complete-word"
                | b"menu-complete"
                | b"reverse-menu-complete"
                | b"list-choices"
        );
        if !is_completion_widget {
            self.completion.clear();
        }

        // A pending vi operator takes its range from the built-in motion: a plugin wrapper around
        // that motion would see the operator's edit as its own and undo it.
        let kind = if self.vi.pending_op.is_some() && is_vi_range_widget(widget_name.as_bytes()) {
            WidgetKind::Builtin(widget_name.clone())
        } else {
            resolve_widget_kind(state, widget_name.as_bytes())
        };
        if state.zle_ref().is_some_and(|z| z.nolast) {
            state.ensure_zle_mut().nolast = false;
        }
        let action = match kind {
            WidgetKind::User(func_name) => {
                self.invoke_user_widget(
                    widget_name.as_bytes(),
                    func_name.as_bytes(),
                    event,
                    state,
                    world,
                    host,
                );
                let end = state.ensure_zle_mut().take_line_end();
                end.map_or(LoopAction::Continue, LoopAction::from)
            }
            WidgetKind::Completion { name, builtin } => {
                self.invoke_widget_common(
                    widget_name.as_bytes(),
                    event,
                    state,
                    world,
                    host,
                    |state, world, host| {
                        host.invoke_completion_widget(
                            state,
                            world,
                            builtin.as_bytes(),
                            name.as_bytes(),
                            &[],
                        )
                    },
                );
                let end = state.ensure_zle_mut().take_line_end();
                end.map_or(LoopAction::Continue, LoopAction::from)
            }
            WidgetKind::Builtin(builtin_name) => {
                self.maybe_remove_comp_auto_suffix(builtin_name.as_bytes(), event, state);
                self.run_builtin_widget(builtin_name.as_bytes(), event, state, world, host)
            }
        };

        if state.zle_ref().is_some_and(|z| z.nolast) {
            state.ensure_zle_mut().nolast = false;
        } else {
            self.last_widget = widget_name;
        }
        action
    }

    /// Activates keymap `target`; [`Self::run_keymap_hook`] fires `zle-keymap-select` afterwards.
    pub(crate) fn switch_keymap(&mut self, target: &[u8]) {
        if self.active_keymap.as_bytes() != target {
            self.active_keymap = SmallBytes::from_slice(target);
            self.keymap_changed = true;
        }
    }

    pub(crate) fn run_keymap_hook<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        if std::mem::take(&mut self.keymap_changed) {
            self.invoke_lifecycle_widget(b"zle-keymap-select", state, world, host);
        }
    }

    pub(crate) fn expand_primary_prompts<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        if state.core.options.dialect == osh_core::DialectId::Bash {
            let prompt_spec = read_scalar_bytes(state, "PS1").unwrap_or_default();
            self.prompt_expanded = host.expand_prompt(state, world, prompt_spec.as_bytes());
            self.rprompt_expanded = SmallBytes::empty();
            return;
        }
        let prompt_spec = read_scalar_bytes(state, "PROMPT")
            .or_else(|| read_scalar_bytes(state, "PS1"))
            .unwrap_or_else(|| SmallBytes::from_slice(DEFAULT_PROMPT_SPEC));
        self.prompt_expanded = host.expand_prompt(state, world, prompt_spec.as_bytes());

        let rprompt_spec = read_scalar_bytes(state, "RPROMPT")
            .or_else(|| read_scalar_bytes(state, "RPS1"))
            .unwrap_or_else(SmallBytes::empty);
        self.rprompt_expanded = if rprompt_spec.is_empty() {
            SmallBytes::empty()
        } else {
            host.expand_prompt(state, world, rprompt_spec.as_bytes())
        };
    }

    fn expand_continuation_prompt<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let ps2_spec = if state.core.options.dialect == osh_core::DialectId::Bash {
            read_scalar_bytes(state, "PS2").unwrap_or_default()
        } else {
            read_scalar_bytes(state, "PROMPT2")
                .or_else(|| read_scalar_bytes(state, "PS2"))
                .unwrap_or_else(|| SmallBytes::from_slice(DEFAULT_PS2_SPEC))
        };
        self.prompt_expanded = host.expand_prompt(state, world, ps2_spec.as_bytes());
        self.rprompt_expanded = SmallBytes::empty();
    }

    fn current_term_cols<W: OsWorld>(&self, world: &W, out_fd: Fd) -> usize {
        world
            .term_size(out_fd)
            .or_else(|| world.term_size(Fd::STDIN))
            .map_or(DEFAULT_TERM_COLS, |(cols, _)| usize::from(cols.max(1)))
    }

    pub(crate) fn render_current<W: OsWorld>(
        &mut self,
        state: &ShellState,
        world: &mut W,
        out_fd: Fd,
    ) {
        let term_cols = self.current_term_cols(world, out_fd);
        let isearch_status = self.isearch.as_ref().map(ISearchState::status_line);
        let zle_status = state
            .zle_ref()
            .and_then(|z| z.status_msg.as_ref())
            .map(|sb| String::from_utf8_lossy(sb.as_bytes()).into_owned());
        let status = isearch_status.or(zle_status);
        let menu_rows = self.completion.render_rows(term_cols);
        let clear_screen = std::mem::take(&mut self.clear_next_frame);
        let zle_highlight = read_array(state, "zle_highlight");
        let nearcolor = state.session.modules.is_loaded(b"zsh/nearcolor");

        let frame = RenderFrame {
            prompt: self.prompt_expanded.as_bytes(),
            rprompt: self.rprompt_expanded.as_bytes(),
            predisplay: self.buffer.predisplay(),
            buffer: self.buffer.text(),
            cursor_byte: self.buffer.cursor_byte(),
            postdisplay: if self.completion.is_selecting() {
                ""
            } else {
                self.buffer.postdisplay()
            },
            region_highlight: self.buffer.region_highlight(),
            zle_highlight: &zle_highlight,
            nearcolor,
            status_line: status.as_deref(),
            menu_rows: &menu_rows,
            term_cols,
            clear_screen,
            suppress_termcap: state.zle_ref().is_some_and(|z| z.tc_transform.is_some()),
            modern_tty: world.isatty(out_fd)
                && !state.zle_ref().is_some_and(|z| z.tc_transform.is_some())
                && crate::render::modern_tty_enabled(state),
        };
        self.renderer.render(world, out_fd, &frame);
    }
}
