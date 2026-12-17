//! Deterministic unit tests for ZLE runtime ops (`zle -F`, `zle -I`, `zle -R`,
//! `zle -M`, and `zle -U`) over [`MockWorld`].

use osh_core::{DialectId, Fd, SmallBytes};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::{MockWorld, OsWorld};

use crate::{CompletionItem, ReadLineResult, ZleEditor, ZleHost};

type WidgetHook = Box<dyn FnMut(&mut ShellState, &mut MockWorld, &[u8], &[SmallBytes]) -> i32>;
type FdHook = Box<dyn FnMut(&mut ShellState, &mut MockWorld, &[u8], Fd, bool) -> i32>;

#[derive(Default)]
struct OpsHost {
    on_widget: Option<WidgetHook>,
    on_fd: Option<FdHook>,
    completions: Vec<CompletionItem>,
}

impl ZleHost<MockWorld> for OpsHost {
    fn expand_prompt(
        &mut self,
        _state: &mut ShellState,
        _world: &mut MockWorld,
        _spec: &[u8],
    ) -> SmallBytes {
        SmallBytes::from("$ ")
    }

    fn run_hook_list(
        &mut self,
        _state: &mut ShellState,
        _world: &mut MockWorld,
        _hook_name: &[u8],
        _args: &[SmallBytes],
    ) {
    }

    fn invoke_widget_fn(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        fn_name: &[u8],
        args: &[SmallBytes],
    ) -> i32 {
        if let Some(cb) = self.on_widget.as_mut() {
            cb(state, world, fn_name, args)
        } else {
            0
        }
    }

    fn invoke_fd_handler(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        handler: &[u8],
        fd: Fd,
        is_hup: bool,
    ) -> i32 {
        if let Some(cb) = self.on_fd.as_mut() {
            cb(state, world, handler, fd, is_hup)
        } else {
            0
        }
    }

    fn complete_word(
        &mut self,
        _state: &mut ShellState,
        _world: &mut MockWorld,
        _line: &[u8],
        _cursor: usize,
    ) -> Vec<CompletionItem> {
        self.completions.clone()
    }
}

fn mock_tty(stdin: &[u8]) -> MockWorld {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDERR, 80, 24);
    world.set_stdin(stdin);
    world
}

fn set_scalar(state: &mut ShellState, name: &str, value: &str) {
    let sym = state.intern_str(name);
    let _ = state.scopes.declare_local(
        sym,
        Some(Value::Scalar(SmallBytes::from(value))),
        VarFlags::empty(),
    );
}

#[test]
fn zle_f_fires_on_pipe_data_syncs_buffer_and_persists_across_prompts() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut world = mock_tty(b"\r");
    let (rfd, wfd) = world.pipe_cloexec().expect("pipe");
    world.write_fd(wfd, b"async_cmd").expect("write pipe");

    state
        .zle_fd_handlers
        .insert(rfd.as_raw(), SmallBytes::from("on_async"));

    let mut host = OpsHost {
        on_fd: Some(Box::new(|state, world, handler, fd, is_hup| {
            assert_eq!(handler, b"on_async");
            assert!(!is_hup);
            assert!(state.zle_active);
            let mut buf = [0u8; 64];
            let n = world.read_fd(fd, &mut buf).expect("read watched pipe");
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            set_scalar(state, "BUFFER", &text);
            set_scalar(state, "POSTDISPLAY", " ghost");
            state.zle_status_msg = Some(SmallBytes::from("fd-updated"));
            0
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("async_cmd")));

    let rendered = String::from_utf8_lossy(world.stderr_bytes());
    assert!(rendered.contains("async_cmd"), "{rendered:?}");
    assert!(rendered.contains("ghost"), "{rendered:?}");
    assert!(rendered.contains("fd-updated"), "{rendered:?}");

    // Handler persists across prompts while ephemeral status is cleared.
    assert!(state.zle_fd_handlers.contains_key(&rfd.as_raw()));
    world.write_fd(wfd, b"second_line").expect("write pipe 2");
    world.set_stdin(b"\r");
    let res2 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res2, ReadLineResult::Line(SmallBytes::from("second_line")));

    world.close_fd(wfd).expect("close wfd");
    world.close_fd(rfd).expect("close rfd");
}

#[test]
fn zle_f_auto_removes_invalid_fd_and_handles_hup_without_spinning() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut world = mock_tty(b"ok\r");
    let (rfd, wfd) = world.pipe_cloexec().expect("pipe");
    world.close_fd(wfd).expect("close write end for pure HUP");

    // Register both an invalid closed fd (99) and the closed-writer pipe.
    state
        .zle_fd_handlers
        .insert(99, SmallBytes::from("bad_fd_fn"));
    state
        .zle_fd_handlers
        .insert(rfd.as_raw(), SmallBytes::from("hup_fn"));

    let hup_seen = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let hup_seen_cb = std::rc::Rc::clone(&hup_seen);
    let mut host = OpsHost {
        on_fd: Some(Box::new(move |_state, _world, handler, fd, is_hup| {
            assert_eq!(handler, b"hup_fn");
            assert_eq!(fd, rfd);
            assert!(is_hup);
            hup_seen_cb.set(hup_seen_cb.get() + 1);
            0
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("ok")));
    assert_eq!(hup_seen.get(), 1);
    // Invalid fd 99 and pure-HUP fd were both cleaned up so no spin occurs.
    assert!(!state.zle_fd_handlers.contains_key(&99));
    assert!(!state.zle_fd_handlers.contains_key(&rfd.as_raw()));
    world.close_fd(rfd).expect("close rfd");
}

#[test]
fn zle_u_injects_keys_ahead_of_stdin_in_order() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state.widgets.define_user("inject-widget", "inject_fn");
    state.keymaps.bind(b"main", b"\x18", "inject-widget");

    // User presses ^X (which queues "world" then "hello "), then types "!\r".
    let mut world = mock_tty(b"\x18!\r");
    let mut host = OpsHost {
        on_widget: Some(Box::new(|state, _world, fn_name, _args| {
            if fn_name == b"inject_fn" {
                for &b in b"world".iter().rev() {
                    state.zle_unread_keys.push_front(b);
                }
                for &b in b"hello ".iter().rev() {
                    state.zle_unread_keys.push_front(b);
                }
            }
            0
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("hello world!")));
}

#[test]
fn zle_m_r_c_and_i_render_status_clear_list_and_invalidate() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state.widgets.define_user("show-msg", "show_msg_fn");
    state.widgets.define_user("invalidate-w", "inv_fn");
    state.keymaps.bind(b"main", b"\x18", "show-msg");
    state.keymaps.bind(b"main", b"\x19", "invalidate-w");

    // Tab opens completion menu, ^X triggers `zle -R -c` + `zle -M`, ^Y triggers `zle -I`, then Enter.
    let mut world = mock_tty(b"e\t\x18\x19\r");
    let mut host = OpsHost {
        completions: vec![CompletionItem::new("echo"), CompletionItem::new("env")],
        on_widget: Some(Box::new(|state, world, fn_name, _args| {
            match fn_name {
                b"show_msg_fn" => {
                    state.zle_clear_list_requested = true;
                    state.zle_redraw_requested = true;
                    state.zle_status_msg = Some(SmallBytes::from("status-banner"));
                }
                b"inv_fn" => {
                    state.zle_invalidate_requested = true;
                    let _ = world.write_fd(Fd::STDERR, b"EXTERNAL_TUI_LINE\r\n");
                }
                _ => {}
            }
            0
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("echo")));

    let out = String::from_utf8_lossy(world.stderr_bytes());
    assert!(out.contains("status-banner"), "missing status msg: {out:?}");
    assert!(
        out.contains("EXTERNAL_TUI_LINE\r\n\r\x1b[J"),
        "expected invalidate clear after external output: {out:?}"
    );
    assert!(!state.zle_invalidate_requested);
    assert!(!state.zle_redraw_requested);
    assert!(!state.zle_clear_list_requested);
    assert_eq!(state.zle_status_msg, None);
}

#[test]
fn zle_r_c_clears_active_completion_list_from_pre_redraw() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state
        .widgets
        .define_user("zle-line-pre-redraw", "pre_redraw_fn");

    let cleared_once = std::rc::Rc::new(std::cell::Cell::new(false));
    let cleared_cb = std::rc::Rc::clone(&cleared_once);
    let mut world = mock_tty(b"e\t\r");
    let mut host = OpsHost {
        completions: vec![CompletionItem::new("echo"), CompletionItem::new("env")],
        on_widget: Some(Box::new(move |state, _world, fn_name, _args| {
            if fn_name == b"pre_redraw_fn"
                && !cleared_cb.get()
                && let Some(sym) = state.interner.lookup(b"BUFFER")
                && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
                && let Some(val) = slot.value.as_ref()
                && val.to_scalar_bytes(b' ').as_bytes() == b"echo"
            {
                cleared_cb.set(true);
                state.zle_clear_list_requested = true;
                state.zle_redraw_requested = true;
            }
            0
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("echo")));
    assert!(cleared_once.get());
    assert!(!editor.completion.is_active());
    // Menu item "env" must not appear because `zle -R -c` cleared the list before render.
    let out = String::from_utf8_lossy(world.stderr_bytes());
    assert!(
        !out.contains("env"),
        "cleared list leaked into render: {out:?}"
    );
}
