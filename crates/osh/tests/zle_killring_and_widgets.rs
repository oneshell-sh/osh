//! Wave 5 ZLE integration tests: `CUTBUFFER`, `killring`, `UNDO_CHANGE_NO`, `HISTNO`,
//! `zle -f nolast`, `zle <widget> -f nolast`, `zle <widget> -n <N>`, and `zle <widget> -N`.

use osh::ShellSession;
use osh_core::{DialectId, ExitStatus, Fd};
use osh_state::Value;
use osh_sys::MockWorld;

fn run_zle_session(setup: &str, keys: &[u8]) -> ShellSession<MockWorld> {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_stdin(keys);

    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
    let _ = sess.run_interactive_zle();
    sess
}

fn get_str(sess: &ShellSession<MockWorld>, name: &str) -> Option<String> {
    let sym = sess.state.core.interner.lookup(name.as_bytes())?;
    let val = sess.state.core.scopes.get(sym)?.value.as_ref()?;
    Some(String::from_utf8_lossy(val.to_scalar_bytes(b' ').as_bytes()).into_owned())
}

fn get_array(sess: &ShellSession<MockWorld>, name: &str) -> Vec<String> {
    let Some(sym) = sess.state.core.interner.lookup(name.as_bytes()) else {
        return Vec::new();
    };
    let Some(val) = sess
        .state
        .core
        .scopes
        .get(sym)
        .and_then(|s| s.value.as_ref())
    else {
        return Vec::new();
    };
    match val {
        Value::DenseArray(elems) => elems
            .iter()
            .map(|sb| String::from_utf8_lossy(sb.as_bytes()).into_owned())
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn cutbuffer_and_killring_sync_and_mutate_in_emacs_mode() {
    let setup = r#"
bindkey -e
w_inspect_and_set() {
    seen_cut=$CUTBUFFER
    seen_ring=("${killring[@]}")
    CUTBUFFER="INJECTED"
    killring=("one" "two")
}
w_only_cut() {
    after_both_cut=$CUTBUFFER
    after_both_ring=("${killring[@]}")
    CUTBUFFER="ONLYCUT"
}
w_only_ring() {
    after_cut_cut=$CUTBUFFER
    after_cut_ring=("${killring[@]}")
    killring=("alpha" "beta")
}
w_check_final() {
    final_cut=$CUTBUFFER
    final_ring=("${killring[@]}")
}
zle -N w_inspect_and_set
zle -N w_only_cut
zle -N w_only_ring
zle -N w_check_final
bindkey '^Xq' w_inspect_and_set
bindkey '^Xw' w_only_cut
bindkey '^Xe' w_only_ring
bindkey '^Xr' w_check_final
"#;
    // Type "foo bar", kill "bar" (^W), kill "foo " (^W), inspect+mutate (^Xq),
    // mutate only CUTBUFFER (^Xw), mutate only killring (^Xe), check final (^Xr),
    // yank (^Y -> inserts "ONLYCUT"), accept line.
    let mut keys = Vec::new();
    keys.extend_from_slice(b"foo bar\x17\x17\x18q\x18w\x18e\x18r\x19\r");
    let sess = run_zle_session(setup, &keys);

    assert_eq!(get_str(&sess, "seen_cut").as_deref(), Some("foo "));
    assert_eq!(get_array(&sess, "seen_ring"), vec!["foo ", "bar"]);

    assert_eq!(
        get_str(&sess, "after_both_cut").as_deref(),
        Some("INJECTED")
    );
    assert_eq!(get_array(&sess, "after_both_ring"), vec!["one", "two"]);

    assert_eq!(get_str(&sess, "after_cut_cut").as_deref(), Some("ONLYCUT"));
    assert_eq!(get_array(&sess, "after_cut_ring"), vec!["one", "two"]);

    assert_eq!(get_str(&sess, "final_cut").as_deref(), Some("ONLYCUT"));
    assert_eq!(get_array(&sess, "final_ring"), vec!["alpha", "beta"]);
    assert_eq!(get_str(&sess, "OUT_CHECK"), None);
    let hist: Vec<String> = sess
        .state
        .session
        .history
        .entries()
        .iter()
        .map(|e| String::from_utf8_lossy(e.command.as_bytes()).into_owned())
        .collect();
    assert_eq!(hist, vec!["ONLYCUT"]);
}

#[test]
fn cutbuffer_and_killring_sync_and_mutate_in_vi_mode() {
    let setup = r#"
bindkey -v
w_vi_mutate() {
    vi_seen_cut=$CUTBUFFER
    vi_seen_ring=("${killring[@]}")
    CUTBUFFER="viput"
    killring=("r1" "r2")
}
w_vi_check() {
    vi_after_cut=$CUTBUFFER
    vi_after_ring=("${killring[@]}")
}
zle -N w_vi_mutate
zle -N w_vi_check
bindkey -M vicmd 'Q' w_vi_mutate
bindkey -M vicmd 'R' w_vi_check
"#;
    // Start in viins, type "ab cd", ^W kills "cd", ESC enters vicmd,
    // Q inspects & mutates CUTBUFFER/killring, R re-checks, p pastes "viput",
    // "2p pastes "r2", Enter accepts.
    let keys = b"ab cd\x17\x1bQRp\"2p\r";
    let sess = run_zle_session(setup, keys);

    assert_eq!(get_str(&sess, "vi_seen_cut").as_deref(), Some("cd"));
    assert_eq!(get_array(&sess, "vi_seen_ring"), vec!["cd"]);
    assert_eq!(get_str(&sess, "vi_after_cut").as_deref(), Some("viput"));
    assert_eq!(get_array(&sess, "vi_after_ring"), vec!["r1", "r2"]);

    let hist: Vec<String> = sess
        .state
        .session
        .history
        .entries()
        .iter()
        .map(|e| String::from_utf8_lossy(e.command.as_bytes()).into_owned())
        .collect();
    assert_eq!(hist.len(), 1);
    assert!(hist[0].contains("viput"), "got: {:?}", hist[0]);
    assert!(hist[0].contains("r2"), "got: {:?}", hist[0]);
}

#[test]
fn undo_change_no_advances_across_edits_split_undo_undo_and_redo() {
    let setup = r#"
bindkey -e
undo_log=()
w_rec() {
    undo_log+=("$UNDO_CHANGE_NO")
}
w_split() {
    zle split-undo
}
zle -N w_rec
zle -N w_split
bindkey '^Xr' w_rec
bindkey '^Xs' w_split
bindkey '^Xu' undo
bindkey '^Xy' redo
"#;
    // Record initial -> insert 'a' -> record -> split-undo -> record ->
    // undo -> record -> redo -> record -> accept.
    let keys = b"\x18ra\x18r\x18s\x18r\x18u\x18r\x18y\x18r\r";
    let sess = run_zle_session(setup, keys);
    let log: Vec<i64> = get_array(&sess, "undo_log")
        .into_iter()
        .map(|s| s.parse::<i64>().expect("integer UNDO_CHANGE_NO"))
        .collect();
    assert_eq!(log.len(), 5, "unexpected undo_log: {log:?}");
    for pair in log.windows(2) {
        assert!(
            pair[1] > pair[0],
            "UNDO_CHANGE_NO must strictly advance: {log:?}"
        );
    }

    // Also verify vi mode edits + split-undo + undo + redo.
    let vi_setup = r#"
bindkey -v
vi_undo_log=()
w_vrec() {
    vi_undo_log+=("$UNDO_CHANGE_NO")
}
w_vsplit() {
    zle split-undo
}
zle -N w_vrec
zle -N w_vsplit
bindkey -M viins '^Xr' w_vrec
bindkey -M viins '^Xs' w_vsplit
bindkey -M vicmd 'R' w_vrec
"#;
    // viins: record -> type 'x' -> split-undo -> type 'y' -> record ->
    // ESC -> undo -> record -> redo (^R) -> record -> accept.
    let vi_keys = b"\x18rx\x18sy\x18r\x1buR\x12R\r";
    let vi_sess = run_zle_session(vi_setup, vi_keys);
    let vi_log: Vec<i64> = get_array(&vi_sess, "vi_undo_log")
        .into_iter()
        .map(|s| s.parse::<i64>().expect("integer UNDO_CHANGE_NO"))
        .collect();
    assert_eq!(vi_log.len(), 4, "unexpected vi_undo_log: {vi_log:?}");
    for pair in vi_log.windows(2) {
        assert!(
            pair[1] > pair[0],
            "vi UNDO_CHANGE_NO must strictly advance: {vi_log:?}"
        );
    }
}

#[test]
fn histno_tracks_fresh_line_and_history_navigation() {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    // record fresh -> up -> record -> up -> record -> down -> record -> down -> record -> enter
    world.set_stdin(b"\x18h\x1b[A\x18h\x1b[A\x18h\x1b[B\x18h\x1b[B\x18h\r");

    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    sess.state.session.history.push(1, "echo first");
    sess.state.session.history.push(2, "echo second");
    let setup = r#"
bindkey -e
hist_log=()
buf_log=()
w_hrec() {
    hist_log+=("$HISTNO")
    buf_log+=("$BUFFER")
}
zle -N w_hrec
bindkey '^Xh' w_hrec
"#;
    assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(sess.run_interactive_zle(), ExitStatus::SUCCESS);

    assert_eq!(get_array(&sess, "hist_log"), vec!["3", "2", "1", "2", "3"]);
    assert_eq!(
        get_array(&sess, "buf_log"),
        vec!["", "echo second", "echo first", "echo second", ""]
    );
}

#[test]
fn zle_nolast_and_numeric_flags() {
    let setup = r#"
bindkey -e
last_log=()
num_log=()

w_first() {
    last_log+=("first:$LASTWIDGET")
}
w_standalone_nolast() {
    zle -f nolast
    last_log+=("standalone:$LASTWIDGET")
}
w_inner() {
    last_log+=("inner:$LASTWIDGET")
}
w_call_nolast() {
    zle w_inner -f nolast
    last_log+=("after_call:$LASTWIDGET")
}
w_normal() {
    last_log+=("normal:$LASTWIDGET")
}
w_after() {
    last_log+=("after:$LASTWIDGET")
}
w_num_target() {
    num_log+=("target:${NUMERIC-UNSET}")
}
w_num_driver() {
    NUMERIC=3
    num_log+=("before:$NUMERIC")
    zle w_num_target -n 7
    num_log+=("after_n:$NUMERIC")
    zle w_num_target -N
    num_log+=("after_N:$NUMERIC")
}
w_num_bad() {
    zle w_num_target -n notanumber
    bad_num_rc=$?
}

zle -N w_first
zle -N w_standalone_nolast
zle -N w_inner
zle -N w_call_nolast
zle -N w_normal
zle -N w_after
zle -N w_num_target
zle -N w_num_driver
zle -N w_num_bad

bindkey '^X1' w_first
bindkey '^X2' w_standalone_nolast
bindkey '^X3' w_call_nolast
bindkey '^X4' w_normal
bindkey '^X5' w_after
bindkey '^X6' w_num_driver
bindkey '^X7' w_num_bad
"#;
    let keys = b"\x181\x182\x183\x184\x185\x186\x187\r";
    let sess = run_zle_session(setup, keys);

    assert_eq!(
        get_array(&sess, "last_log"),
        vec![
            "first:",
            "standalone:w_first",
            "inner:w_first",
            "after_call:w_first",
            "normal:w_first",
            "after:w_normal",
        ]
    );
    assert_eq!(
        get_array(&sess, "num_log"),
        vec![
            "before:3",
            "target:7",
            "after_n:3",
            "target:UNSET",
            "after_N:3"
        ]
    );
    assert_eq!(get_str(&sess, "bad_num_rc").as_deref(), Some("1"));

    // Standalone `zle -f nolast` outside an active widget returns failure.
    let world = MockWorld::new();
    let mut inactive = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_eq!(inactive.eval_source(b"zle -f nolast"), ExitStatus::FAILURE);
}
