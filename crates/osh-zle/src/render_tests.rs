use osh_core::Fd;
use osh_sys::MockWorld;

use super::{
    RenderFrame, ScreenRenderer, char_display_width, measure_ansi_text, term_supports_modern_ux,
};

#[test]
fn term_supports_modern_ux_excludes_legacy_and_screen() {
    for legacy in [
        b"".as_slice(),
        b"dumb",
        b"DUMB",
        b"vt100",
        b"vt220",
        b"vt52",
        b"linux",
        b"ansi",
        b"screen",
        b"screen-256color",
        b"screen.xterm-256color",
        b"SCREEN.xterm",
    ] {
        assert!(!term_supports_modern_ux(legacy), "should reject {legacy:?}");
    }
    for modern in [
        b"xterm-256color".as_slice(),
        b"tmux-256color",
        b"xterm-kitty",
    ] {
        assert!(term_supports_modern_ux(modern), "should allow {modern:?}");
    }
}

#[test]
fn multiline_prompt_reuse_skips_header_and_osc133_a() {
    let mut world = MockWorld::new();
    let mut r = ScreenRenderer::default();
    fn base_frame(buffer: &str, cursor_byte: usize, term_cols: usize) -> RenderFrame<'_> {
        RenderFrame {
            prompt: b"\nheader\n> ",
            rprompt: b"",
            predisplay: "",
            buffer,
            cursor_byte,
            postdisplay: "",
            region_highlight: &[],
            zle_highlight: &[],
            nearcolor: false,
            status_line: None,
            menu_rows: &[],
            term_cols,
            clear_screen: false,
            suppress_termcap: false,
            modern_tty: true,
        }
    }

    r.render(
        &mut world,
        Fd::STDOUT,
        &base_frame("echo a\necho b\necho c", 6, 80),
    );
    let out0 = String::from_utf8_lossy(world.stdout_bytes()).into_owned();
    assert_eq!(out0.matches("\x1b]133;A\x07").count(), 1);
    assert!(out0.contains("header"));

    // Backspace on line 1 stays on the prompt input row: no OSC 133;A/B, no header, no up-escape.
    world = MockWorld::new();
    r.render(
        &mut world,
        Fd::STDOUT,
        &base_frame("echo \necho b\necho c", 5, 80),
    );
    let out1 = String::from_utf8_lossy(world.stdout_bytes()).into_owned();
    assert!(
        !out1.contains("\x1b]133;A\x07"),
        "re-emitted OSC 133;A: {out1:?}"
    );
    assert!(!out1.contains("header"), "re-printed header: {out1:?}");
    assert!(
        out1.starts_with("\x1b[?2026h\r\x1b[2C\x1b[J"),
        "unexpected prefix: {out1:?}"
    );

    // Edit on line 2 climbs ONLY 1 row (to prompt input row), never above prompt.
    r.render(
        &mut world,
        Fd::STDOUT,
        &base_frame("echo \necho b\necho c", 12, 80),
    );
    world = MockWorld::new();
    r.render(
        &mut world,
        Fd::STDOUT,
        &base_frame("echo \necho \necho c", 11, 80),
    );
    let out2 = String::from_utf8_lossy(world.stdout_bytes()).into_owned();
    assert!(
        out2.starts_with("\x1b[?2026h\x1b[1A\r\x1b[2C\x1b[J"),
        "unexpected prefix: {out2:?}"
    );
    assert!(!out2.contains("header"));

    // Terminal resize invalidates prompt reuse.
    world = MockWorld::new();
    r.render(
        &mut world,
        Fd::STDOUT,
        &base_frame("echo \necho \necho c", 11, 60),
    );
    let out3 = String::from_utf8_lossy(world.stdout_bytes()).into_owned();
    assert_eq!(out3.matches("\x1b]133;A\x07").count(), 1);
    assert!(out3.contains("header"));
}

#[test]
fn tab_and_emoji_display_widths_match_terminal() {
    assert_eq!(measure_ansi_text(b"a\tb", 80), (0, 9));
    assert_eq!(measure_ansi_text(b"\t", 4), (0, 3));
    assert_eq!(char_display_width('\u{fe0f}'), 0);
    assert_eq!(char_display_width('\u{1f3fb}'), 0);
    assert_eq!(char_display_width('\u{1fa84}'), 2);
    assert_eq!(char_display_width('\u{2728}'), 2);
}

#[test]
fn zle_r_redraw_preserves_multiline_prompt_reuse() {
    let mut state = osh_state::ShellState::new(osh_core::DialectId::Zsh, true);
    let mut ed = crate::ZleEditor::new();
    let mut world = MockWorld::new();
    fn frame(buffer: &str, cursor_byte: usize) -> RenderFrame<'_> {
        RenderFrame {
            prompt: b"\nheader\n> ",
            rprompt: b"",
            predisplay: "",
            buffer,
            cursor_byte,
            postdisplay: "",
            region_highlight: &[],
            zle_highlight: &[],
            nearcolor: false,
            status_line: None,
            menu_rows: &[],
            term_cols: 80,
            clear_screen: false,
            suppress_termcap: false,
            modern_tty: true,
        }
    }

    ed.renderer
        .render(&mut world, Fd::STDOUT, &frame("echo a", 6));
    let init = String::from_utf8_lossy(world.stdout_bytes()).into_owned();
    assert_eq!(init.matches("\x1b]133;A\x07").count(), 1);
    assert!(init.contains("header"));

    // Simulate `zle -R` (`display.redraw = true`) followed by a redraw.
    world = MockWorld::new();
    state.ensure_zle_mut().display.redraw = true;
    let applied = ed.apply_zle_display_requests(&mut state, &mut world, Fd::STDOUT);
    assert!(applied.requested_redraw);
    ed.renderer
        .render(&mut world, Fd::STDOUT, &frame("echo ab", 7));

    let after = String::from_utf8_lossy(world.stdout_bytes()).into_owned();
    assert!(
        !after.contains("\x1b]133;A\x07"),
        "zle -R should reuse prompt instead of re-emitting OSC 133;A: {after:?}"
    );
    assert!(
        !after.contains("header"),
        "zle -R should not reprint prompt header: {after:?}"
    );
}
