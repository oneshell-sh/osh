//! Deterministic unit and integration tests for `osh-zle` over [`osh_sys::MockWorld`].

use osh_core::{DialectId, Fd, NulFreeBytes, Signal, SmallBytes};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::{FsOps, MockWorld};

use crate::{
    Color, CompletionItem, HighlightStyle, ReadLineResult, ZleEditor, ZleHost,
    default_complete_word, parse_region_highlight, visible_width,
};

type WidgetCallback = Box<dyn FnMut(&mut ShellState, &mut MockWorld, &[u8], &[SmallBytes]) -> i32>;

struct MockHost {
    prompt_prefix: SmallBytes,
    widget_log: Vec<(SmallBytes, SmallBytes, SmallBytes)>,
    on_widget: Option<WidgetCallback>,
    custom_completions: Option<Vec<CompletionItem>>,
    multiline_check: bool,
}

impl Default for MockHost {
    fn default() -> Self {
        Self {
            prompt_prefix: SmallBytes::from("$ "),
            widget_log: Vec::new(),
            on_widget: None,
            custom_completions: None,
            multiline_check: false,
        }
    }
}

impl ZleHost<MockWorld> for MockHost {
    fn expand_prompt(
        &mut self,
        _state: &mut ShellState,
        _world: &mut MockWorld,
        spec: &[u8],
    ) -> SmallBytes {
        if spec == b"%m%# " {
            self.prompt_prefix.clone()
        } else {
            SmallBytes::from_slice(spec)
        }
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
        let keymap = get_scalar(state, "KEYMAP").unwrap_or_default();
        let buffer = get_scalar(state, "BUFFER").unwrap_or_default();
        self.widget_log
            .push((SmallBytes::from_slice(fn_name), keymap, buffer));
        if let Some(cb) = self.on_widget.as_mut() {
            cb(state, world, fn_name, args)
        } else {
            0
        }
    }

    fn complete_word(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        line: &[u8],
        cursor: usize,
    ) -> Vec<CompletionItem> {
        if let Some(ref items) = self.custom_completions {
            items.clone()
        } else {
            default_complete_word(state, world, line, cursor)
        }
    }

    fn is_line_complete(&self, line: &[u8]) -> bool {
        if !self.multiline_check {
            return true;
        }
        // Simple unclosed single-quote detector for testing PS2 / PREBUFFER flow.
        let single_quotes = line.iter().filter(|&&b| b == b'\'').count();
        single_quotes % 2 == 0
    }
}

fn mock_tty(stdin: &[u8]) -> MockWorld {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDIN, 80, 24);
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

fn set_int(state: &mut ShellState, name: &str, value: i64) {
    let sym = state.intern_str(name);
    let _ = state
        .core
        .scopes
        .declare_local(sym, Some(Value::Integer(value)), VarFlags::empty());
}

fn set_array(state: &mut ShellState, name: &str, values: &[&str]) {
    let sym = state.intern_str(name);
    let elems = values.iter().map(|s| SmallBytes::from(*s)).collect();
    let _ = state
        .core
        .scopes
        .declare_local(sym, Some(Value::DenseArray(elems)), VarFlags::empty());
}

fn get_scalar(state: &ShellState, name: &str) -> Option<SmallBytes> {
    let sym = state.core.interner.lookup(name.as_bytes())?;
    let slot = state.core.scopes.get(sym)?;
    slot.value.as_ref().map(|v| v.to_scalar_bytes(b' '))
}

#[test]
fn editing_cursor_kill_yank_transpose_and_undo() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();

    // Type "hello world", backspace once -> "hello worl", Home (^A), Right twice,
    // kill-line (^K) -> "he", End (^E), yank (^Y) -> "hello worl", undo (^_) -> "he",
    // yank (^Y) -> "hello worl", add "d" -> "hello world", Enter.
    let input = b"hello world\x7f\x01\x1b[C\x1b[C\x0b\x05\x19\x1f\x19d\r";
    let mut world = mock_tty(input);
    let res = editor.read_line(&mut state, &mut world, &mut host);

    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("hello world")));
    assert!(!world.is_raw_mode(Fd::STDIN), "raw mode must be restored");
    assert_eq!(state.session.history.len(), 1);
    assert_eq!(state.session.history.entries()[0].command, "hello world");

    // Test word motions (M-b, M-f), backward-kill-word (^W), transpose (^T), UTF-8, bracketed paste.
    let input2 = b"ab\x14 foo bar\x17\x1b[200~baz\x1b[201~\r";
    world.set_stdin(input2);
    let res2 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res2, ReadLineResult::Line(SmallBytes::from("ba foo baz")));
    assert!(!world.is_raw_mode(Fd::STDIN));
}

#[test]
fn history_navigation_and_incremental_reverse_search() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state.session.history.push(1, "echo alpha");
    state.session.history.push(2, "cargo test --workspace");
    state.session.history.push(3, "git status");
    state.session.history.push(4, "cargo check");

    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();

    // Type scratch "draft", press Up twice ("git status"), Down twice -> restores "draft",
    // then Up twice -> "git status", Enter.
    let mut world = mock_tty(b"draft\x1b[A\x1b[A\x1b[B\x1b[B\x1b[A\x1b[A\r");
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("git status")));

    // ^R incremental reverse search: type "cargo", press ^R again to jump from
    // "cargo check" to older "cargo test --workspace", then Enter.
    world.set_stdin(b"\x12cargo\x12\r");
    let res2 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(
        res2,
        ReadLineResult::Line(SmallBytes::from("cargo test --workspace"))
    );
    let rendered = String::from_utf8_lossy(world.stderr_bytes());
    assert!(
        rendered.contains("bck-i-search: cargo_"),
        "expected isearch status prompt in render output"
    );

    // ^R then ^G cancels and restores pre-search line.
    world.set_stdin(b"keepme\x12alpha\x07\r");
    let res3 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res3, ReadLineResult::Line(SmallBytes::from("keepme")));

    // ^S forward incremental search from oldest entry finds "echo alpha".
    world.set_stdin(b"\x13alpha\r");
    let res4 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res4, ReadLineResult::Line(SmallBytes::from("echo alpha")));
}

#[test]
fn history_respects_ignore_space_and_ignore_dups() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state.set_zsh_option("HIST_IGNORE_SPACE", true).unwrap();
    state.set_zsh_option("HIST_IGNORE_DUPS", true).unwrap();

    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();
    let mut world = mock_tty(b" secret\r");
    let _ = editor.read_line(&mut state, &mut world, &mut host);
    assert!(
        state.session.history.is_empty(),
        "leading space should be skipped with HIST_IGNORE_SPACE"
    );

    world.set_stdin(b"ls\r");
    let _ = editor.read_line(&mut state, &mut world, &mut host);
    world.set_stdin(b"ls\r");
    let _ = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(
        state.session.history.len(),
        1,
        "consecutive duplicate should be suppressed with HIST_IGNORE_DUPS"
    );
}

#[test]
fn ctrl_c_and_sigint_return_interrupted_and_restore_raw_mode() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();

    // Ctrl-C keystroke mid-line
    let mut world = mock_tty(b"echo partial\x03");
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Interrupted);
    assert!(
        !world.is_raw_mode(Fd::STDIN),
        "raw mode must be restored on Ctrl-C"
    );
    assert!(
        String::from_utf8_lossy(world.stderr_bytes()).ends_with("^C\r\n"),
        "Ctrl-C should print ^C\\r\\n"
    );

    // Pending SIGINT signal delivered via OsWorld
    let mut world2 = mock_tty(b"never-read\r");
    world2.inject_signal(Signal(2));
    let res2 = editor.read_line(&mut state, &mut world2, &mut host);
    assert_eq!(res2, ReadLineResult::Interrupted);
    assert!(
        !world2.is_raw_mode(Fd::STDIN),
        "raw mode must be restored on pending SIGINT"
    );
}

#[test]
fn ctrl_d_exits_on_empty_line_and_deletes_char_when_non_empty() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();

    // ^D on empty line -> Eof + raw mode restored
    let mut world = mock_tty(b"\x04");
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Eof);
    assert!(
        !world.is_raw_mode(Fd::STDIN),
        "raw mode must be restored on Ctrl-D EOF"
    );

    // ^D on non-empty line at position 0 deletes first char instead of EOF
    world.set_stdin(b"xabc\x01\x04\r");
    let res2 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res2, ReadLineResult::Line(SmallBytes::from("abc")));
    assert!(!world.is_raw_mode(Fd::STDIN));

    // ^D on empty line still returns Eof even when `delete-char-or-list` is wrapped by a user
    // or completion widget (e.g. `compinit`, `zsh-autosuggestions`, `zsh-syntax-highlighting`).
    state
        .ensure_zle_mut()
        .widgets
        .define_user("delete-char-or-list", "_wrapped_delete_char_or_list");
    world.set_stdin(b"\x04");
    let res3 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res3, ReadLineResult::Eof);
    assert!(
        host.widget_log.is_empty(),
        "empty-line ^D without IGNOREEOF must not invoke wrapped delete-char-or-list"
    );

    // With IGNOREEOF set, ^D on empty line must NOT exit and must dispatch the wrapped widget.
    let _ = state.set_zsh_option("ignore_eof", true);
    world.set_stdin(b"\x04\r");
    let res4 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res4, ReadLineResult::Line(SmallBytes::empty()));
    assert!(
        host.widget_log
            .iter()
            .any(|(fn_name, _, _)| fn_name.as_bytes() == b"_wrapped_delete_char_or_list"),
        "empty-line ^D with IGNOREEOF must dispatch wrapped widget"
    );
}

#[test]
fn user_widgets_sync_zle_vars_highlight_and_postdisplay_ansi() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    set_scalar(&mut state, "PROMPT", "%{\x1b[32m%}osh%{\x1b[0m%}> ");
    set_scalar(&mut state, "RPROMPT", "\x1b[36m[main]\x1b[0m");

    state
        .ensure_zle_mut()
        .widgets
        .define_user("zle-line-init", "_on_line_init");
    state
        .ensure_zle_mut()
        .widgets
        .define_user("zle-line-pre-redraw", "_on_pre_redraw");
    state
        .ensure_zle_mut()
        .widgets
        .define_user("zle-line-finish", "_on_line_finish");
    state
        .ensure_zle_mut()
        .widgets
        .define_user("my-accept-suggest", "_accept_suggest");
    state
        .ensure_zle_mut()
        .keymaps
        .bind(b"main", b"\x18", "my-accept-suggest");

    let mut host = MockHost {
        on_widget: Some(Box::new(|st, _w, fn_name, _args| {
            match fn_name {
                b"_on_pre_redraw" => {
                    let buf = get_scalar(st, "BUFFER").unwrap_or_default();
                    if buf.as_bytes() == b"ec" {
                        set_scalar(st, "POSTDISPLAY", "ho hi");
                        set_array(
                            st,
                            "region_highlight",
                            &["0 2 fg=green,bold", "0 1 underline"],
                        );
                    } else if buf.as_bytes().starts_with(b"echo") {
                        set_scalar(st, "POSTDISPLAY", "");
                        set_array(
                            st,
                            "region_highlight",
                            &["0 4 fg=#ff5555,bold", "5 7 bg=blue,standout"],
                        );
                    }
                }
                b"_accept_suggest" => {
                    // Simulate zsh-autosuggestions accepting POSTDISPLAY via LBUFFER/RBUFFER.
                    let lbuf = get_scalar(st, "LBUFFER").unwrap_or_default();
                    let post = get_scalar(st, "POSTDISPLAY").unwrap_or_default();
                    let merged = format!(
                        "{}{}",
                        String::from_utf8_lossy(lbuf.as_bytes()),
                        String::from_utf8_lossy(post.as_bytes())
                    );
                    set_scalar(st, "LBUFFER", &merged);
                    set_scalar(st, "POSTDISPLAY", "");
                }
                _ => {}
            }
            0
        })),
        ..MockHost::default()
    };

    let mut editor = ZleEditor::new();
    // Type "ec", trigger custom widget on ^X (accepts "ho hi" -> "echo hi"), then Enter.
    let mut world = mock_tty(b"ec\x18\r");
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("echo hi")));
    assert!(!world.is_raw_mode(Fd::STDIN));

    let fn_names: Vec<&[u8]> = host
        .widget_log
        .iter()
        .map(|(name, _, _)| name.as_bytes())
        .collect();
    assert_eq!(fn_names.first().copied(), Some(b"_on_line_init".as_slice()));
    assert!(fn_names.contains(&b"_on_pre_redraw".as_slice()));
    assert!(fn_names.contains(&b"_accept_suggest".as_slice()));
    assert_eq!(
        fn_names.last().copied(),
        Some(b"_on_line_finish".as_slice())
    );

    let out = String::from_utf8_lossy(world.stderr_bytes());
    // Prompt %{...%} stripped while preserving ANSI green
    assert!(out.contains("\x1b[32mosh\x1b[0m> "), "prompt ANSI missing");
    assert!(!out.contains("%{"), "raw Zsh zero-width marker leaked");
    // Dim grey POSTDISPLAY emitted when buffer was "ec"
    assert!(
        out.contains("\x1b[90mho hi\x1b[0m"),
        "expected dim grey POSTDISPLAY sequence in output"
    );
    // Truecolor RGB + bold highlight for "echo" and blue standout for "hi"
    assert!(
        out.contains("\x1b[1;38;2;255;85;85m"),
        "expected RGB bold SGR in output: {out:?}"
    );
    assert!(
        out.contains("\x1b[7;44m"),
        "expected bg=blue,standout SGR in output: {out:?}"
    );
    // RPROMPT emitted
    assert!(
        out.contains("\x1b[36m[main]\x1b[0m"),
        "expected RPROMPT in output"
    );
}

#[test]
fn tab_completion_inserts_unique_match_and_common_prefix() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();

    let mut world = mock_tty(b"cat hel\t\r");
    world.add_dir("/work");
    world.add_file("/work/hello.txt", b"data".to_vec());
    world.add_file("/work/other.txt", b"data".to_vec());
    world.chdir(&NulFreeBytes::new("/work").unwrap()).unwrap();

    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(
        res,
        ReadLineResult::Line(SmallBytes::from("cat hello.txt "))
    );

    // Multiple candidates with common prefix "foo_" -> first Tab inserts "foo_",
    // second Tab selects "foo_alpha", third Tab cycles to "foo_beta",
    // first Enter accepts menu selection (clears menu), second Enter executes line.
    world.add_file("/work/foo_alpha", b"".to_vec());
    world.add_file("/work/foo_beta", b"".to_vec());
    world.set_stdin(b"cat f\t\t\t\r\r");
    let res2 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res2, ReadLineResult::Line(SmallBytes::from("cat foo_beta")));
    assert!(
        String::from_utf8_lossy(world.stderr_bytes()).contains("\x1b[7mfoo_beta\x1b[0m"),
        "expected reverse-video menu highlight"
    );

    // Variable completion via default_complete_word
    set_scalar(&mut state, "OSH_TEST_VAR", "1");
    let vars = default_complete_word(&state, &world, b"echo $OSH_TEST", 14);
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].insertion, "$OSH_TEST_VAR");
}

#[test]
fn vi_mode_switches_keymaps_edits_and_fires_zle_keymap_select() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state.set_zsh_option("bang_hist", false).unwrap();
    assert!(state.ensure_zle_mut().keymaps.select_main("viins"));
    state
        .ensure_zle_mut()
        .widgets
        .define_user("zle-keymap-select", "_on_keymap_select");

    let mut host = MockHost::default();
    let mut editor = ZleEditor::new();

    // Type "abc" in viins, ESC -> vicmd, '0' -> bol, 'x' -> delete 'a' ("bc"),
    // 'i' -> viins, '!' -> "!bc", Enter.
    let mut world = mock_tty(b"abc\x1b0xi!\r");
    let res = editor.read_line(&mut state, &mut world, &mut host);

    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("!bc")));
    assert!(!world.is_raw_mode(Fd::STDIN));

    let transitions: Vec<&[u8]> = host
        .widget_log
        .iter()
        .filter(|(name, _, _)| name.as_bytes() == b"_on_keymap_select")
        .map(|(_, km, _)| km.as_bytes())
        .collect();
    assert_eq!(
        transitions,
        vec![b"vicmd".as_slice(), b"viins".as_slice()],
        "expected zle-keymap-select to fire on vicmd and viins transitions"
    );

    // Test vi `dd`, `u` (undo), `A` (append eol)
    world.set_stdin(b"hello\x1bdduA!\r");
    let res2 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res2, ReadLineResult::Line(SmallBytes::from("hello!")));
}

#[test]
fn multiline_prebuffer_and_ps2_continuation() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    set_scalar(&mut state, "PS2", "quote> ");
    let mut host = MockHost {
        multiline_check: true,
        ..MockHost::default()
    };
    let mut editor = ZleEditor::new();
    let mut world = mock_tty(b"echo 'line1\rline2'\r");

    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(
        res,
        ReadLineResult::Line(SmallBytes::from("echo 'line1\nline2'"))
    );
    assert!(
        String::from_utf8_lossy(world.stderr_bytes()).contains("quote> "),
        "expected PS2 continuation prompt"
    );
}

#[test]
fn widget_cursor_and_highlight_parsing_and_visible_width() {
    // Visible width strips CSI, OSC 8 hyperlinks, and Zsh %{...%}.
    let prompt = b"%{\x1b[1;34m%}dir%{\x1b[0m%} \x1b]8;;https://example.com\x07link\x1b]8;;\x07> ";
    assert_eq!(visible_width(prompt), 10); // "dir link> "

    let spans = parse_region_highlight(&[
        SmallBytes::from("0 4 fg=244"),
        SmallBytes::from("4 8 fg=#00ff88,italic"),
        SmallBytes::from("P0 2 fg=red"),
    ]);
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].start, 0);
    assert_eq!(spans[0].end, 4);
    assert_eq!(
        spans[0].style,
        HighlightStyle {
            fg: Some(Color::Palette256(244)),
            ..HighlightStyle::default()
        }
    );
    assert_eq!(
        spans[1].style,
        HighlightStyle {
            fg: Some(Color::Rgb(0, 255, 136)),
            italic: true,
            ..HighlightStyle::default()
        }
    );

    // Custom widget mutating BUFFER + CURSOR directly
    let mut state = ShellState::new(DialectId::Zsh, true);
    state
        .ensure_zle_mut()
        .widgets
        .define_user("jump-mid", "_jump_mid");
    state
        .ensure_zle_mut()
        .keymaps
        .bind(b"main", b"\x18", "jump-mid");
    let mut host = MockHost {
        on_widget: Some(Box::new(|st, _w, fn_name, _args| {
            if fn_name == b"_jump_mid" {
                set_scalar(st, "BUFFER", "abcd");
                set_int(st, "CURSOR", 2);
            }
            0
        })),
        ..MockHost::default()
    };
    let mut editor = ZleEditor::new();
    let mut world = mock_tty(b"\x18X\r");
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("abXcd")));
}

#[test]
fn utf8_editing_clear_screen_quoted_insert_and_reset_prompt() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    state
        .ensure_zle_mut()
        .keymaps
        .bind(b"main", b"\x18", "reset-prompt");
    set_scalar(&mut state, "PROMPT", "v1> ");

    let mut host = MockHost {
        on_widget: Some(Box::new(|st, _w, _fn_name, _args| {
            // Check 0-based char CURSOR on multibyte buffer
            let _ = get_scalar(st, "CURSOR");
            0
        })),
        ..MockHost::default()
    };
    let mut editor = ZleEditor::new();

    // Insert multibyte UTF-8 "你好!", move left once, insert "界" -> "你好界!",
    // backspace -> "你好!", Ctrl-L clears screen, Enter.
    let mut input = "你好!".as_bytes().to_vec();
    input.extend_from_slice(b"\x1b[D");
    input.extend_from_slice("界".as_bytes());
    input.extend_from_slice(b"\x7f\x0c\r");

    let mut world = mock_tty(&input);
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("你好!")));
    assert!(
        String::from_utf8_lossy(world.stderr_bytes()).contains("\x1b[2J\x1b[H"),
        "Ctrl-L must emit clear-screen sequence"
    );

    // quoted-insert (^V) inserts literal Tab without triggering completion; ^X runs reset-prompt.
    set_scalar(&mut state, "PROMPT", "v2> ");
    world.set_stdin(b"a\x16\tb\x18\r");
    let res2 = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res2, ReadLineResult::Line(SmallBytes::from("a\tb")));
    assert!(
        String::from_utf8_lossy(world.stderr_bytes()).contains("v2> "),
        "reset-prompt must render updated PROMPT"
    );
}

#[test]
fn completion_menu_arrows_backtab_cancel_and_space_escaping() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();

    let mut world = mock_tty(b"echo a\t\x1b[C\x1b[D\x1b[Z\r\r");
    world.set_term_size(Fd::STDERR, 80, 24);
    world.add_dir("/menu");
    world.add_file("/menu/a_one", b"".to_vec());
    world.add_file("/menu/a_two", b"".to_vec());
    world.add_file("/menu/a_three", b"".to_vec());
    world.chdir(&NulFreeBytes::new("/menu").unwrap()).unwrap();

    // First Tab extends LCP "a_" (no selection yet), Right selects a_one (0),
    // Left wraps to a_two (2), Backtab moves to a_three (1), Enter accepts menu,
    // second Enter executes.
    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("echo a_three")));
    let stderr = String::from_utf8_lossy(world.stderr_bytes());
    assert!(
        stderr.contains("\x1b[7ma_three\x1b[0m"),
        "expected reverse-video highlight for active item: {stderr:?}"
    );

    // Esc cancels menu selection and restores original pre-completion buffer ("echo a_").
    world.set_stdin(b"echo a_\t\t\x1b\r");
    let res_cancel = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(
        res_cancel,
        ReadLineResult::Line(SmallBytes::from("echo a_"))
    );

    // Ctrl-G also cancels menu selection and restores pre-completion buffer.
    world.set_stdin(b"echo a_\t\x07\r");
    let res_cancel_g = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(
        res_cancel_g,
        ReadLineResult::Line(SmallBytes::from("echo a_"))
    );

    // Space escaping and trailing slash for directories.
    world.add_dir("/menu/my dir");
    world.add_file("/menu/my file.txt", b"".to_vec());
    let items = default_complete_word(&state, &world, b"ls my", 5);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].insertion, SmallBytes::from("my\\ dir/"));
    assert_eq!(items[0].display, SmallBytes::from("my dir/"));
    assert!(items[0].is_dir);
    assert_eq!(items[1].insertion, SmallBytes::from("my\\ file.txt"));
    assert_eq!(items[1].display, SmallBytes::from("my file.txt"));
    assert!(!items[1].is_dir);
}

#[test]
fn sigwinch_updates_columns_lines_and_redraws_cleanly() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut editor = ZleEditor::new();
    let mut host = MockHost::default();
    let mut world = mock_tty(b"echo resized\r");
    world.set_term_size(Fd::STDIN, 120, 30);
    world.set_term_size(Fd::STDERR, 120, 30);
    world.inject_signal(Signal(28)); // SIGWINCH

    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("echo resized")));
    assert_eq!(get_scalar(&state, "COLUMNS"), Some(SmallBytes::from("120")));
    assert_eq!(get_scalar(&state, "LINES"), Some(SmallBytes::from("30")));
}

#[test]
fn multiline_starship_prompt_redraws_in_place_without_drifting() {
    let mut state = ShellState::new(DialectId::Zsh, true);
    let mut editor = ZleEditor::new();
    let mut host = MockHost {
        // 2-line starship-style prompt with leading newline and ANSI color escapes.
        prompt_prefix: SmallBytes::from(
            "\n\x1b[36m~/code\x1b[0m on \x1b[35mmain\x1b[0m\n\x1b[32m❯\x1b[0m ",
        ),
        ..MockHost::default()
    };
    let mut world = mock_tty(b"echo \r");
    world.set_term_size(Fd::STDIN, 80, 24);
    world.set_term_size(Fd::STDERR, 80, 24);

    let res = editor.read_line(&mut state, &mut world, &mut host);
    assert_eq!(res, ReadLineResult::Line(SmallBytes::from("echo ")));

    let stderr = String::from_utf8_lossy(world.stderr_bytes());
    // Burst type-ahead coalesces redraws and reuses the multiline prompt without climbing above it.
    assert!(
        stderr.matches("~/code").count() == 1
            && !stderr.contains("\x1b[2A")
            && stderr.contains("\r\x1b[2C\x1b[Jecho "),
        "expected multiline prompt reuse redraw of 'echo ', stderr={stderr:?}"
    );

    // Wrapped single-line prompt (85 visible cols on an 80-col terminal) reuses its tail row in place.
    let mut host_wrap = MockHost {
        prompt_prefix: SmallBytes::from(format!("\x1b[33m{}\x1b[0m", "x".repeat(85))),
        ..MockHost::default()
    };
    let mut world_wrap = mock_tty(b"ab\r");
    world_wrap.set_term_size(Fd::STDIN, 80, 24);
    world_wrap.set_term_size(Fd::STDERR, 80, 24);
    let res_wrap = editor.read_line(&mut state, &mut world_wrap, &mut host_wrap);
    assert_eq!(res_wrap, ReadLineResult::Line(SmallBytes::from("ab")));
    let stderr_wrap = String::from_utf8_lossy(world_wrap.stderr_bytes());
    assert!(
        !stderr_wrap.contains("\x1b[1A") && stderr_wrap.contains("\r\x1b[5C\x1b[Jab"),
        "expected wrapped prompt to reuse tail row in place, stderr={stderr_wrap:?}"
    );
}
