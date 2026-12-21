//! Wave 6 ZLE highlight integration tests matching Zsh `X04zlehighlight.ztst`:
//! write-time `region_highlight` `memo=` normalization, `zsh/nearcolor` RGB-to-256
//! mapping, `P<start> <end>` predisplay highlighting, custom `zle_highlight` wrapper
//! codes with incremental SGR transitions, and `clear-screen` + `zle -f nolast`.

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

fn get_str(sess: &ShellSession<MockWorld>, name: &str) -> Option<String> {
    let sym = sess.state.core.interner.lookup(name.as_bytes())?;
    let val = sess.state.core.scopes.get(sym)?.value.as_ref()?;
    Some(String::from_utf8_lossy(val.to_scalar_bytes(b' ').as_bytes()).into_owned())
}

fn stderr_str(sess: &ShellSession<MockWorld>) -> String {
    String::from_utf8_lossy(sess.world.stderr_bytes()).into_owned()
}

#[test]
fn region_highlight_memo_normalization_matches_x04_tests_3_to_6() {
    let setup = r#"
bindkey -e
w_memo() {
    region_highlight=()
    region_highlight+=( "0 4 fg=green memo=someplugin" )
    rh_case3=("${region_highlight[@]}")

    region_highlight=()
    region_highlight+=( "0 4 fg=green memo=someplugin,futureattribute=futurevalue" )
    rh_case4=("${region_highlight[@]}")

    region_highlight=()
    region_highlight+=( "0 4 fg=green memo=someplugin futurefifthfield" )
    rh_case5=("${region_highlight[@]}")

    region_highlight=()
    region_highlight+=( "0 4 fg=green memo=some"$'\0'"plugin" )
    rh_case6=("${region_highlight[@]}")

    region_highlight=( "0 4 fg=red memo=plug,extra=1 fifth" )
    rh_assign=("${region_highlight[@]}")
}
zle -N w_memo
bindkey '^A' w_memo
"#;
    let sess = run_zle_session(setup, b"\x01\r");
    assert_eq!(
        get_array(&sess, "rh_case3"),
        vec!["0 4 fg=green memo=someplugin"]
    );
    assert_eq!(
        get_array(&sess, "rh_case4"),
        vec!["0 4 fg=green memo=someplugin"]
    );
    assert_eq!(
        get_array(&sess, "rh_case5"),
        vec!["0 4 fg=green memo=someplugin"]
    );
    assert_eq!(get_array(&sess, "rh_case6"), vec!["0 4 fg=green memo=some"]);
    assert_eq!(get_array(&sess, "rh_assign"), vec!["0 4 fg=red memo=plug"]);

    // Outside active ZLE, region_highlight is left untouched.
    let world = MockWorld::new();
    let mut inactive = ShellSession::new_fast(world, DialectId::Zsh, true);
    let code = r#"region_highlight=( "0 4 fg=green memo=someplugin,future=1 extra" )"#;
    assert_eq!(inactive.eval_source(code.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(
        get_array(&inactive, "region_highlight"),
        vec!["0 4 fg=green memo=someplugin,future=1 extra"]
    );
}

#[test]
fn zle_highlight_custom_codes_and_nearcolor_match_x04() {
    let base = r#"
PS1=
zle_highlight=( fg_start_code:"CDE|3" fg_end_code:"|" bg_start_code:"BCDE|4" bg_end_code:"|" )
bindkey -e
"#;

    // Test 1: standout overlapping after reassignment.
    let t1 = format!(
        "{base}
rh_widget() {{ BUFFER='true word2 word3'; region_highlight+=( '0 4 fg=196' ); region_highlight=( '2 3 standout' ); }}
zle -N rh_widget; bindkey '^A' rh_widget"
    );
    let s1 = run_zle_session(&t1, b"\x01\r");
    assert!(
        stderr_str(&s1).contains("\x1b[0m\x1b[27m\x1b[24mtr\x1b[7mu\x1b[27me word2 word3"),
        "t1 stderr: {:?}",
        stderr_str(&s1)
    );

    // Test 2: 8-color fg=green.
    let t2 = format!(
        "{base}
rh_widget() {{ BUFFER='true'; region_highlight+=( '0 4 fg=green' ); }}
zle -N rh_widget; bindkey '^A' rh_widget"
    );
    let s2 = run_zle_session(&t2, b"\x01\r");
    assert!(
        stderr_str(&s2).contains("\x1b[0m\x1b[27m\x1b[24mCDE|32|trueCDE|39|"),
        "t2 stderr: {:?}",
        stderr_str(&s2)
    );

    // Test 7: true-color without nearcolor.
    let t7 = format!(
        "{base}
rh_widget() {{ BUFFER='true'; region_highlight+=( '0 4 fg=#040810' ); }}
zle -N rh_widget; bindkey '^A' rh_widget"
    );
    let s7 = run_zle_session(&t7, b"\x01\r");
    assert!(
        stderr_str(&s7).contains("\x1b[0m\x1b[27m\x1b[24m\x1b[38;2;4;8;16mtrueCDE|39|"),
        "t7 stderr: {:?}",
        stderr_str(&s7)
    );

    // Test 8: nearcolor #040810 -> 232.
    let t8 = format!(
        "{base}
zmodload zsh/nearcolor
rh_widget() {{ BUFFER='true'; region_highlight+=( '0 4 fg=#040810' ); }}
zle -N rh_widget; bindkey '^A' rh_widget"
    );
    let s8 = run_zle_session(&t8, b"\x01\r");
    assert!(
        stderr_str(&s8).contains("\x1b[0m\x1b[27m\x1b[24mCDE|3232|trueCDE|39|"),
        "t8 stderr: {:?}",
        stderr_str(&s8)
    );

    // Test 9: overlapping 8 colors.
    let t9 = format!(
        "{base}
rh_widget() {{ BUFFER='true'; region_highlight+=( '0 4 fg=green' ); region_highlight+=( '1 2 fg=red' ); }}
zle -N rh_widget; bindkey '^A' rh_widget"
    );
    let s9 = run_zle_session(&t9, b"\x01\r");
    assert!(
        stderr_str(&s9).contains("\x1b[0m\x1b[27m\x1b[24mCDE|32|tCDE|31|rCDE|39|CDE|32|ueCDE|39|"),
        "t9 stderr: {:?}",
        stderr_str(&s9)
    );

    // Test 10: overlapping true-color.
    let t10 = format!(
        "{base}
rh_widget() {{ BUFFER='true'; region_highlight+=( '0 4 fg=#00cc00' ); region_highlight+=( '1 2 fg=#cc0000' ); }}
zle -N rh_widget; bindkey '^A' rh_widget"
    );
    let s10 = run_zle_session(&t10, b"\x01\r");
    assert!(
        stderr_str(&s10).contains(
            "\x1b[0m\x1b[27m\x1b[24m\x1b[38;2;0;204;0mt\x1b[38;2;204;0;0mrCDE|39|\x1b[38;2;0;204;0mueCDE|39|"
        ),
        "t10 stderr: {:?}",
        stderr_str(&s10)
    );

    // Test 11: overlapping nearcolor (#00cc00 -> 40, #cc0000 -> 160).
    let t11 = format!(
        "{base}
zmodload zsh/nearcolor
rh_widget() {{ BUFFER='true'; region_highlight+=( '0 4 fg=#00cc00' ); region_highlight+=( '1 2 fg=#cc0000' ); }}
zle -N rh_widget; bindkey '^A' rh_widget"
    );
    let s11 = run_zle_session(&t11, b"\x01\r");
    assert!(
        stderr_str(&s11)
            .contains("\x1b[0m\x1b[27m\x1b[24mCDE|340|tCDE|3160|rCDE|39|CDE|340|ueCDE|39|"),
        "t11 stderr: {:?}",
        stderr_str(&s11)
    );
}

#[test]
fn predisplay_p0_4_highlight_renders_in_default_and_custom_modes() {
    let custom_setup = r#"
PS1=
zle_highlight=( fg_start_code:"CDE|3" fg_end_code:"|" bg_start_code:"BCDE|4" bg_end_code:"|" )
bindkey -e
w_pre() {
    PREDISPLAY='pre> '
    BUFFER='cmd'
    region_highlight=( 'P0 4 fg=green' '0 3 fg=red' )
}
zle -N w_pre
bindkey '^A' w_pre
"#;
    let custom = run_zle_session(custom_setup, b"\x01\r");
    assert!(
        stderr_str(&custom).contains("\x1b[0m\x1b[27m\x1b[24mCDE|32|pre>CDE|39| CDE|31|cmdCDE|39|"),
        "custom predisplay stderr: {:?}",
        stderr_str(&custom)
    );

    let default_setup = r#"
PS1=
bindkey -e
w_pre() {
    PREDISPLAY='pre> '
    BUFFER='cmd'
    region_highlight=( 'P0 4 fg=green' '0 3 fg=red' )
}
zle -N w_pre
bindkey '^A' w_pre
"#;
    let def = run_zle_session(default_setup, b"\x01\r");
    assert!(
        stderr_str(&def).contains("\x1b[32mpre>\x1b[0m \x1b[31mcmd\x1b[0m"),
        "default predisplay stderr: {:?}",
        stderr_str(&def)
    );
}

#[test]
fn clear_screen_with_custom_codes_and_nolast_preserves_lastwidget() {
    let setup = r#"
PS1=
zle_highlight=( fg_start_code:"CDE|3" fg_end_code:"|" bg_start_code:"BCDE|4" bg_end_code:"|" )
bindkey -e
f() { zle g -f nolast; BUFFER=": ${(q)LASTWIDGET}"; seen_last=$LASTWIDGET }
g() { }
zle -N f
zle -N g
bindkey '^A' f
"#;
    // ^L runs clear-screen (sets clear_next_frame and LASTWIDGET=clear-screen),
    // then ^A runs f calling `zle g -f nolast` and reading LASTWIDGET.
    let sess = run_zle_session(setup, b"\x0c\x01\r");
    assert_eq!(get_str(&sess, "seen_last").as_deref(), Some("clear-screen"));
    let out = stderr_str(&sess);
    assert!(
        out.contains("\x1b[0m\x1b[27m\x1b[24m\x1b[2J\x1b[H\x1b[0m\x1b[27m\x1b[24m"),
        "expected double SGR reset across clear-screen: {out:?}"
    );
    assert!(
        out.contains(": clear-screen"),
        "expected ': clear-screen' in stderr: {out:?}"
    );
}

#[test]
fn zle_transform_tc_registers_lists_removes_and_suppresses_termcap() {
    let world = MockWorld::new();
    let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
    let script = r#"
tcfunc() { REPLY=""; }
zle -T tc tcfunc
zle -T
zle -TL
zle -Tr tc
zle -T
"#;
    assert_eq!(sess.eval_source(script.as_bytes()), ExitStatus::SUCCESS);
    assert_eq!(
        String::from_utf8_lossy(sess.world.stdout_bytes()),
        "tc tcfunc\nzle -T tc tcfunc\n"
    );

    let world = MockWorld::new();
    let mut bad = ShellSession::new_fast(world, DialectId::Zsh, true);
    assert_ne!(
        bad.eval_source(b"zle -T unknown tcfunc"),
        ExitStatus::SUCCESS
    );
    assert_ne!(bad.eval_source(b"zle -Tr unknown"), ExitStatus::SUCCESS);

    let setup = r#"
PS1=
tcfunc() { REPLY=""; }
zle -T tc tcfunc
zle_highlight=( fg_start_code:"CDE|3" fg_end_code:"|" bg_start_code:"BCDE|4" bg_end_code:"|" )
bindkey -e
f() { zle clear-screen; zle g -f nolast; BUFFER=": ${(q)LASTWIDGET}"; }
g() { }
zle -N f
zle -N g
bindkey '^A' f
"#;
    let tc_sess = run_zle_session(setup, b"\x01\r");
    let out = stderr_str(&tc_sess);
    assert!(
        !out.contains("\x1b[J") && !out.contains("\x1b[2J\x1b[H"),
        "expected termcap clears suppressed under zle -T tc: {out:?}"
    );
    assert!(
        out.contains("\x1b[0m\x1b[27m\x1b[24m\x1b[0m\x1b[27m\x1b[24m: clear-screen"),
        "expected clean clear-screen output: {out:?}"
    );
}
