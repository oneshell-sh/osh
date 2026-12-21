//! Deterministic unit tests for ZLE runtime ops (`zle -F`, `zle -I`, `zle -R`,
//! `zle -M`, and `zle -U`) over [`MockWorld`].

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pid, Signal, SmallBytes};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError,
    TtyOps, WaitOpts, WaitStatus,
};

use crate::{CompletionItem, ReadLineResult, ZleEditor, ZleHost};

type WidgetHook = Box<dyn FnMut(&mut ShellState, &mut MockWorld, &[u8], &[SmallBytes]) -> i32>;
type FdHook = Box<dyn FnMut(&mut ShellState, &mut MockWorld, &[u8], Fd, bool) -> ExitStatus>;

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
    ) -> ExitStatus {
        if let Some(cb) = self.on_fd.as_mut() {
            cb(state, world, handler, fd, is_hup)
        } else {
            ExitStatus::SUCCESS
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
    let _ = state.core.scopes.declare_local(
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
        .ensure_zle_mut()
        .fd_handlers
        .insert(rfd.as_raw(), SmallBytes::from("on_async"));

    let mut host = OpsHost {
        on_fd: Some(Box::new(|state, world, handler, fd, is_hup| {
            assert_eq!(handler, b"on_async");
            assert!(!is_hup);
            assert!(state.ensure_zle_mut().active);
            let mut buf = [0u8; 64];
            let n = world.read_fd(fd, &mut buf).expect("read watched pipe");
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            set_scalar(state, "BUFFER", &text);
            set_scalar(state, "POSTDISPLAY", " ghost");
            state.ensure_zle_mut().status_msg = Some(SmallBytes::from("fd-updated"));
            ExitStatus::SUCCESS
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
    assert!(
        state
            .ensure_zle_mut()
            .fd_handlers
            .contains_key(&rfd.as_raw())
    );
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
        .ensure_zle_mut()
        .fd_handlers
        .insert(99, SmallBytes::from("bad_fd_fn"));
    state
        .ensure_zle_mut()
        .fd_handlers
        .insert(rfd.as_raw(), SmallBytes::from("hup_fn"));

    let hup_seen = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let hup_seen_cb = std::rc::Rc::clone(&hup_seen);
    let mut host = OpsHost {
        on_fd: Some(Box::new(move |_state, _world, handler, fd, is_hup| {
            assert_eq!(handler, b"hup_fn");
            assert_eq!(fd, rfd);
            assert!(is_hup);
            hup_seen_cb.set(hup_seen_cb.get() + 1);
            ExitStatus::SUCCESS
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("ok")));
    assert_eq!(hup_seen.get(), 1);
    // Invalid fd 99 and pure-HUP fd were both cleaned up so no spin occurs.
    assert!(!state.ensure_zle_mut().fd_handlers.contains_key(&99));
    assert!(
        !state
            .ensure_zle_mut()
            .fd_handlers
            .contains_key(&rfd.as_raw())
    );
    world.close_fd(rfd).expect("close rfd");
}

#[test]
fn zle_u_injects_keys_ahead_of_stdin_in_order() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state
        .ensure_zle_mut()
        .widgets
        .define_user("inject-widget", "inject_fn");
    state
        .ensure_zle_mut()
        .keymaps
        .bind(b"main", b"\x18", "inject-widget");

    // User presses ^X (which queues "world" then "hello "), then types "!\r".
    let mut world = mock_tty(b"\x18!\r");
    let mut host = OpsHost {
        on_widget: Some(Box::new(|state, _world, fn_name, _args| {
            if fn_name == b"inject_fn" {
                for &b in b"world".iter().rev() {
                    state.ensure_zle_mut().unread_keys.push_front(b);
                }
                for &b in b"hello ".iter().rev() {
                    state.ensure_zle_mut().unread_keys.push_front(b);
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
    state
        .ensure_zle_mut()
        .widgets
        .define_user("show-msg", "show_msg_fn");
    state
        .ensure_zle_mut()
        .widgets
        .define_user("invalidate-w", "inv_fn");
    state
        .ensure_zle_mut()
        .keymaps
        .bind(b"main", b"\x18", "show-msg");
    state
        .ensure_zle_mut()
        .keymaps
        .bind(b"main", b"\x19", "invalidate-w");

    // Tab opens completion menu, ^X triggers `zle -R -c` + `zle -M`, ^Y triggers `zle -I`, then Enter.
    let mut world = mock_tty(b"e\t\x18\x19\r");
    let mut host = OpsHost {
        completions: vec![CompletionItem::new("echo"), CompletionItem::new("env")],
        on_widget: Some(Box::new(|state, world, fn_name, _args| {
            match fn_name {
                b"show_msg_fn" => {
                    state.ensure_zle_mut().display.clear_list = true;
                    state.ensure_zle_mut().display.redraw = true;
                    state.ensure_zle_mut().status_msg = Some(SmallBytes::from("status-banner"));
                }
                b"inv_fn" => {
                    state.ensure_zle_mut().display.invalidate = true;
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
    assert!(!state.ensure_zle_mut().display.invalidate);
    assert!(!state.ensure_zle_mut().display.redraw);
    assert!(!state.ensure_zle_mut().display.clear_list);
    assert_eq!(state.ensure_zle_mut().status_msg, None);
}

#[test]
fn zle_r_c_clears_active_completion_list_from_pre_redraw() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state
        .ensure_zle_mut()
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
                && let Some(sym) = state.core.interner.lookup(b"BUFFER")
                && let Some(slot) = state.core.scopes.get(sym)
                && let Some(val) = slot.value.as_ref()
                && val.to_scalar_bytes(b' ').as_bytes() == b"echo"
            {
                cleared_cb.set(true);
                state.ensure_zle_mut().display.clear_list = true;
                state.ensure_zle_mut().display.redraw = true;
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

#[test]
fn zle_dot_kill_buffer_clears_active_buffer() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    assert!(
        state.ensure_zle_mut().widgets.get(b"kill-buffer").is_some(),
        "kill-buffer must be registered as a standard ZLE widget"
    );
    state
        .ensure_zle_mut()
        .widgets
        .define_user("zle-line-pre-redraw", "kill_once_fn");

    let killed = std::rc::Rc::new(std::cell::Cell::new(false));
    let killed_cb = std::rc::Rc::clone(&killed);
    let mut world = mock_tty(b"abc\r");
    let mut host = OpsHost {
        on_widget: Some(Box::new(move |state, _world, fn_name, _args| {
            if fn_name == b"kill_once_fn" && !killed_cb.get() {
                let (buf, _) = state.resolve_zle_line();
                if buf == "abc" {
                    killed_cb.set(true);
                    let engine = state
                        .ensure_zle_mut()
                        .engine
                        .clone()
                        .expect("zle engine lent");
                    let st = engine.lock().unwrap().run_widget(b".kill-buffer", state);
                    assert_eq!(st, Some(osh_core::ExitStatus::SUCCESS));
                }
            }
            0
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert!(killed.get());
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("")));
}

#[test]
fn zle_consumes_sigwinch_while_preserving_non_zle_pending_signals() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut world = mock_tty(b"hello\r");
    world.set_term_size(Fd::STDERR, 112, 34);

    let (sigusr1, sigwinch) = (Signal::USR1, Signal(28));
    world.inject_signal(sigusr1);
    world.inject_signal(sigwinch);

    let (mut host, mut editor) = (OpsHost::default(), ZleEditor::new());
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("hello")));

    // ZLE consumed SIGWINCH and updated COLUMNS/LINES, while SIGUSR1 remained pending
    // for the shell VM's `poll_signal_traps`.
    let core = &state.core;
    let col_sym = core.interner.lookup(b"COLUMNS").expect("COLUMNS set");
    let row_sym = core.interner.lookup(b"LINES").expect("LINES set");
    assert_eq!(
        core.scopes.get(col_sym).and_then(|s| s.value.as_ref()),
        Some(&Value::Integer(112))
    );
    assert_eq!(
        core.scopes.get(row_sym).and_then(|s| s.value.as_ref()),
        Some(&Value::Integer(34))
    );

    let remaining = world.take_pending_signals();
    assert!(
        remaining.contains(sigusr1),
        "ZLE swallowed SIGUSR1: {remaining:?}"
    );
    assert!(
        !remaining.contains(sigwinch),
        "SIGWINCH should have been consumed by ZLE: {remaining:?}"
    );
}

#[test]
fn zle_f_auto_unregisters_failing_handler_and_preserves_healthy_silent_callbacks() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut world = MockWorld::new();
    let (stdin_r, stdin_w) = world.pipe_cloexec().expect("stdin pipe");
    world.dup2(stdin_r, Fd::STDIN).expect("dup2 stdin");
    world.close_fd(stdin_r).expect("close original stdin_r");
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDERR, 80, 24);

    // 1. Failing callback (non-zero status) on a permanently readable fd auto-unregisters cleanly.
    let (fail_r, fail_w) = world.pipe_cloexec().expect("fail pipe");
    world.write_fd(fail_w, b"stuck_err").expect("write fail");
    state
        .ensure_zle_mut()
        .fd_handlers
        .insert(fail_r.as_raw(), SmallBytes::from("fail_fn"));

    let fail_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let fail_cb = std::rc::Rc::clone(&fail_calls);
    let cap = usize::from(crate::fd_watch::MAX_CONSECUTIVE_FD_ERRORS);

    let mut host = OpsHost {
        on_fd: Some(Box::new(move |_state, world, handler, _fd, _is_hup| {
            assert_eq!(handler, b"fail_fn");
            let n = fail_cb.get() + 1;
            assert!(n <= cap + 1, "failing fd handler busy-spun past cap ({n})");
            fail_cb.set(n);
            if n == cap {
                let _ = world.write_fd(stdin_w, b"typed_ok\r");
            }
            ExitStatus::FAILURE
        })),
        ..OpsHost::default()
    };

    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("typed_ok")));
    assert_eq!(fail_calls.get(), cap);
    assert!(
        !state
            .ensure_zle_mut()
            .fd_handlers
            .contains_key(&fail_r.as_raw())
    );

    // 2. Healthy silent callback draining 12 consecutive lines without modifying UI
    //    must complete all 12 without being falsely unregistered.
    let (silent_r, silent_w) = world.pipe_cloexec().expect("silent pipe");
    for i in 1..=12 {
        world
            .write_fd(silent_w, format!("line{i:02}\n").as_bytes())
            .expect("write silent line");
    }
    state
        .ensure_zle_mut()
        .fd_handlers
        .insert(silent_r.as_raw(), SmallBytes::from("silent_fn"));

    let silent_lines = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let silent_cb = std::rc::Rc::clone(&silent_lines);
    let mut host_silent = OpsHost {
        on_fd: Some(Box::new(move |state, world, handler, fd, is_hup| {
            assert_eq!(handler, b"silent_fn");
            assert!(!is_hup);
            let mut one_line = [0u8; 7];
            let n = world.read_fd(fd, &mut one_line).expect("read one line");
            assert_eq!(n, 7);
            let count = silent_cb.get() + 1;
            silent_cb.set(count);
            if count == 12 {
                set_scalar(state, "BUFFER", "drained12");
                let _ = world.write_fd(stdin_w, b"\r");
            }
            ExitStatus::SUCCESS
        })),
        ..OpsHost::default()
    };

    let res_silent = editor.read_line(&mut state, &mut world, &mut host_silent);
    assert_eq!(
        res_silent,
        ReadLineResult::Line(SmallBytes::from("drained12"))
    );
    assert_eq!(silent_lines.get(), 12);
    assert!(
        state
            .ensure_zle_mut()
            .fd_handlers
            .contains_key(&silent_r.as_raw())
    );
    state
        .ensure_zle_mut()
        .fd_handlers
        .remove(&silent_r.as_raw());

    // 3. Noisy callback injecting `zle -U x` on a permanently readable fd CANNOT starve
    //    real `Fd::STDIN` (`\r` from stdin still accepts the line cleanly).
    let (noisy_r, noisy_w) = world.pipe_cloexec().expect("noisy pipe");
    world
        .write_fd(noisy_w, b"always_ready")
        .expect("write noisy");
    world.write_fd(stdin_w, b"\r").expect("write stdin enter");
    state
        .ensure_zle_mut()
        .fd_handlers
        .insert(noisy_r.as_raw(), SmallBytes::from("noisy_u_fn"));
    let noisy_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let noisy_cb = std::rc::Rc::clone(&noisy_calls);
    let mut host_noisy = OpsHost {
        on_fd: Some(Box::new(move |state, _world, _handler, _fd, _is_hup| {
            let n = noisy_cb.get() + 1;
            assert!(n <= 4, "noisy zle -U fd handler starved STDIN ({n} calls)");
            noisy_cb.set(n);
            state.ensure_zle_mut().unread_keys.push_front(b'x');
            ExitStatus::SUCCESS
        })),
        ..OpsHost::default()
    };
    let res_noisy = editor.read_line(&mut state, &mut world, &mut host_noisy);
    assert_eq!(res_noisy, ReadLineResult::Line(SmallBytes::empty()));
    assert!(noisy_calls.get() >= 1);
    assert!(
        state
            .ensure_zle_mut()
            .fd_handlers
            .contains_key(&noisy_r.as_raw())
    );

    // Also verify multi-char real stdin input completes without starvation behind `zle -U x`.
    state.ensure_zle_mut().unread_keys.clear();
    world
        .write_fd(stdin_w, b"fair\r")
        .expect("write stdin fair");
    noisy_calls.set(0);
    let res_fair = editor.read_line(&mut state, &mut world, &mut host_noisy);
    assert_eq!(res_fair, ReadLineResult::Line(SmallBytes::from("fair")));
    assert!(noisy_calls.get() >= 1);
    assert!(
        state
            .ensure_zle_mut()
            .fd_handlers
            .contains_key(&noisy_r.as_raw())
    );

    // Verify STDIN arriving mid-stream while `zle -U x` is injecting still accepts cleanly.
    state.ensure_zle_mut().unread_keys.clear();
    let mid_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let mid_cb = std::rc::Rc::clone(&mid_calls);
    let mut host_mid = OpsHost {
        on_fd: Some(Box::new(move |state, world, _handler, _fd, _is_hup| {
            let n = mid_cb.get() + 1;
            assert!(
                n <= 5,
                "mid-stream zle -U handler starved STDIN ({n} calls)"
            );
            mid_cb.set(n);
            state.ensure_zle_mut().unread_keys.push_front(b'x');
            if n == 3 {
                let _ = world.write_fd(stdin_w, b"\r");
            }
            ExitStatus::SUCCESS
        })),
        ..OpsHost::default()
    };
    let res_mid = editor.read_line(&mut state, &mut world, &mut host_mid);
    assert_eq!(res_mid, ReadLineResult::Line(SmallBytes::from("xx")));
    assert_eq!(mid_calls.get(), 3);

    let _ = world.close_fd(noisy_w);
    let _ = world.close_fd(noisy_r);
    let _ = world.close_fd(silent_w);
    let _ = world.close_fd(silent_r);
    let _ = world.close_fd(fail_w);
    let _ = world.close_fd(fail_r);
    let _ = world.close_fd(stdin_w);
}

struct FlakyRestoreWorld {
    inner: MockWorld,
    fail_restores_remaining: usize,
    restore_attempts: usize,
}
macro_rules! fwd {
    ($(fn $n:ident(&mut self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&mut self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
    ($(fn $n:ident(&self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
}
impl FdIo for FlakyRestoreWorld {
    fwd! {
        fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError>;
        fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError>;
        fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError>;
        fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError>;
        fn close_fd(&mut self, fd: Fd) -> Result<(), SysError>;
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;
    }
    fwd! { fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>; }
}
impl ProcessOps for FlakyRestoreWorld {
    fwd! {
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>;
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>;
        fn exit_subshell(&mut self, status: ExitStatus) -> !;
        fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError>;
        fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError>;
        fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError>;
    }
}
impl SignalOps for FlakyRestoreWorld {
    fwd! {
        fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError>;
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError>;
        fn take_pending_signals(&mut self) -> SignalSet;
        fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet;
    }
    fwd! { fn pending_signals_atomic(&self) -> &std::sync::atomic::AtomicU64; }
}
impl FsOps for FlakyRestoreWorld {
    fwd! { fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError>; fn umask(&mut self, mask: Option<u32>) -> u32; }
    fwd! {
        fn getcwd(&self) -> Result<NulFreeBytes, SysError>;
        fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>;
    }
}
impl TtyOps for FlakyRestoreWorld {
    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        self.restore_attempts += 1;
        if self.fail_restores_remaining > 0 {
            self.fail_restores_remaining -= 1;
            return Err(SysError::from_io(
                std::io::Error::from(std::io::ErrorKind::Interrupted),
                "tcsetattr",
            ));
        }
        self.inner.raw_mode_restore(fd, saved)
    }
    fwd! {
        fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError>;
        fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError>;
    }
    fwd! {
        fn isatty(&self, fd: Fd) -> bool;
        fn term_size(&self, fd: Fd) -> Option<(u16, u16)>;
    }
}
impl osh_sys::NetOps for FlakyRestoreWorld {}
impl HostInfo for FlakyRestoreWorld {
    fwd! { fn pid(&self) -> Pid; }
}
struct NoopHost;

impl ZleHost<FlakyRestoreWorld> for NoopHost {
    fn expand_prompt(
        &mut self,
        _: &mut ShellState,
        _: &mut FlakyRestoreWorld,
        _: &[u8],
    ) -> SmallBytes {
        SmallBytes::from("$ ")
    }
    fn run_hook_list(
        &mut self,
        _: &mut ShellState,
        _: &mut FlakyRestoreWorld,
        _: &[u8],
        _: &[SmallBytes],
    ) {
    }
    fn invoke_widget_fn(
        &mut self,
        _: &mut ShellState,
        _: &mut FlakyRestoreWorld,
        _: &[u8],
        _: &[SmallBytes],
    ) -> i32 {
        0
    }
}

#[test]
fn raw_mode_guard_retains_snapshot_and_retries_on_drop_after_failure() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut world = FlakyRestoreWorld {
        inner: mock_tty(b"echo safe\r"),
        fail_restores_remaining: 1,
        restore_attempts: 0,
    };
    let mut host = NoopHost;
    let mut editor = ZleEditor::new();
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("echo safe")));
    // Explicit `restore_now()` failed once, retained `saved`, and `Drop` retried and succeeded.
    assert_eq!(world.restore_attempts, 2);
    assert!(!world.inner.is_raw_mode(Fd::STDIN));
}

#[test]
fn hooks_end_the_line_before_a_key_is_read() {
    use osh_state::LineEnd;
    for hook in ["zle-line-init", "zle-line-pre-redraw"] {
        for (end, expected) in [
            (
                LineEnd::Accept,
                ReadLineResult::Line(SmallBytes::from("ready")),
            ),
            (LineEnd::Interrupt, ReadLineResult::Interrupted),
        ] {
            let mut state = ShellState::new(DialectId::Zsh, true);
            state.ensure_zle_mut().widgets.define_user(hook, "hook_fn");
            let mut host = OpsHost {
                on_widget: Some(Box::new(move |state, _world, _fn_name, _args| {
                    state.publish_zle_line("ready", "");
                    state.ensure_zle_mut().end_line(end);
                    0
                })),
                ..OpsHost::default()
            };
            let mut world = mock_tty(b"unread\r");
            let got = ZleEditor::new().read_line(&mut state, &mut world, &mut host);
            assert_eq!(got, expected, "{hook} {end:?}");
        }
    }
}
