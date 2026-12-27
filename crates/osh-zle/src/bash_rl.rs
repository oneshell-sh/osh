//! Bash GNU Readline (`bind -x`, macros, and multi-byte bindings) dispatch for [`ZleEditor`].

use osh_core::SmallBytes;
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::{LoopAction, ZleEditor};
use crate::input::KeyEvent;
use crate::sync::{read_scalar_bytes, set_scalar, unset_var};

fn bash_keymap_name(active_keymap: &[u8]) -> &'static [u8] {
    match active_keymap {
        b"viins" => b"vi-insert",
        b"vicmd" => b"vi-command",
        _ => b"emacs",
    }
}

/// Decodes a GNU Readline quoted key sequence or macro string into raw terminal bytes.
#[must_use]
pub(crate) fn decode_readline_keyseq(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        if src[i] != b'\\' || i + 1 >= src.len() {
            out.push(src[i]);
            i += 1;
            continue;
        }
        i += 1;
        match src[i] {
            b'C' if i + 1 < src.len() && src[i + 1] == b'-' => {
                i += 2;
                if i < src.len() {
                    let b = if src[i] == b'\\' && i + 1 < src.len() {
                        i += 1;
                        let esc = src[i];
                        if esc == b'e' { 0x1b } else { esc }
                    } else {
                        src[i]
                    };
                    i += 1;
                    let ctrl = match b {
                        b'?' => 0x7f,
                        b'@' => 0x00,
                        b'_' => 0x1f,
                        other => other & 0x1f,
                    };
                    out.push(ctrl);
                }
            }
            b'M' if i + 1 < src.len() && src[i + 1] == b'-' => {
                out.push(0x1b);
                i += 2;
            }
            b'e' => {
                out.push(0x1b);
                i += 1;
            }
            b'a' => {
                out.push(0x07);
                i += 1;
            }
            b'b' => {
                out.push(0x08);
                i += 1;
            }
            b'd' => {
                out.push(0x7f);
                i += 1;
            }
            b'f' => {
                out.push(0x0c);
                i += 1;
            }
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'v' => {
                out.push(0x0b);
                i += 1;
            }
            b'x' => {
                i += 1;
                let mut val = 0u8;
                let mut digits = 0;
                while digits < 2 && i < src.len() {
                    let Some(d) = hex_digit(src[i]) else {
                        break;
                    };
                    val = (val << 4) | d;
                    digits += 1;
                    i += 1;
                }
                if digits > 0 {
                    out.push(val);
                } else {
                    out.push(b'x');
                }
            }
            b'0'..=b'7' => {
                let mut val = 0u8;
                let mut digits = 0;
                while digits < 3 && i < src.len() && matches!(src[i], b'0'..=b'7') {
                    val = val.wrapping_mul(8).wrapping_add(src[i] - b'0');
                    digits += 1;
                    i += 1;
                }
                out.push(val);
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    out
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses Bash `READLINE_POINT` supporting decimal, optional sign, and `0x`/`0X` hex.
#[must_use]
pub(crate) fn parse_readline_point(raw: &[u8]) -> usize {
    let trimmed = raw.trim_ascii();
    if trimmed.is_empty() || trimmed.starts_with(b"-") {
        return 0;
    }
    let body = trimmed.strip_prefix(b"+").unwrap_or(trimmed);
    let (radix, digits) = if let Some(h) = body
        .strip_prefix(b"0x")
        .or_else(|| body.strip_prefix(b"0X"))
    {
        (16u32, h)
    } else {
        (10u32, body)
    };
    let Ok(s) = std::str::from_utf8(digits) else {
        return 0;
    };
    if s.is_empty() {
        return 0;
    }
    match usize::from_str_radix(s, radix) {
        Ok(v) => v,
        Err(e) if *e.kind() == std::num::IntErrorKind::PosOverflow => usize::MAX,
        Err(_) => 0,
    }
}

fn find_decoded<'a>(
    map: &'a std::collections::BTreeMap<SmallBytes, SmallBytes>,
    target: &[u8],
) -> Option<&'a SmallBytes> {
    map.iter().find_map(|(raw_key, val)| {
        let decoded = decode_readline_keyseq(raw_key.as_bytes());
        (decoded.as_slice() == target).then_some(val)
    })
}

fn has_decoded_prefix(
    map: &std::collections::BTreeMap<SmallBytes, SmallBytes>,
    prefix: &[u8],
    only_multibyte_non_esc: bool,
) -> bool {
    map.keys().any(|raw_key| {
        let decoded = decode_readline_keyseq(raw_key.as_bytes());
        if only_multibyte_non_esc && (decoded.len() <= 1 || decoded.first() == Some(&0x1b)) {
            return false;
        }
        decoded.len() > prefix.len() && decoded.starts_with(prefix)
    })
}

fn active_bash_rl(state: &ShellState) -> Option<&osh_state::zle_state::BashReadlineState> {
    if !state.core.options.dialect.caps().bash_ext {
        return None;
    }
    state.zle_ref().and_then(|z| z.bash_rl.as_deref())
}

/// Returns `true` when Bash Readline has an exact binding for `seq` in `active_keymap`.
#[must_use]
pub(crate) fn has_exact_binding(state: &ShellState, active_keymap: &[u8], seq: &[u8]) -> bool {
    let Some(rl) = active_bash_rl(state) else {
        return false;
    };
    let km = bash_keymap_name(active_keymap);
    if rl
        .x_bindings
        .get(km)
        .is_some_and(|m| find_decoded(m, seq).is_some())
    {
        return true;
    }
    if rl
        .macros
        .get(km)
        .is_some_and(|m| find_decoded(m, seq).is_some())
    {
        return true;
    }
    seq.len() > 1
        && seq.first() != Some(&0x1b)
        && rl
            .bindings
            .get(km)
            .is_some_and(|m| find_decoded(m, seq).is_some())
}

/// Returns `true` when Bash Readline has a longer binding starting with `prefix`.
#[must_use]
pub(crate) fn has_longer_prefix(state: &ShellState, active_keymap: &[u8], prefix: &[u8]) -> bool {
    let Some(rl) = active_bash_rl(state) else {
        return false;
    };
    let km = bash_keymap_name(active_keymap);
    rl.x_bindings
        .get(km)
        .is_some_and(|m| has_decoded_prefix(m, prefix, false))
        || rl
            .macros
            .get(km)
            .is_some_and(|m| has_decoded_prefix(m, prefix, false))
        || rl
            .bindings
            .get(km)
            .is_some_and(|m| has_decoded_prefix(m, prefix, true))
}

impl ZleEditor {
    /// Dispatches Bash `bind -x`, macro, and multi-byte/mode-switch Readline bindings.
    pub(crate) fn try_dispatch_bash_rl<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> Option<LoopAction> {
        let rl = active_bash_rl(state)?;
        let km = bash_keymap_name(self.active_keymap.as_bytes());
        let raw = event.raw.as_bytes();

        if let Some(cmd) = rl
            .x_bindings
            .get(km)
            .and_then(|m| find_decoded(m, raw))
            .cloned()
        {
            let line = self.buffer.text().to_owned();
            let point_chars = self.buffer.text()[..self.buffer.cursor_byte()]
                .chars()
                .count();
            let mark_chars = self.buffer.mark_char();
            set_scalar(state, "READLINE_LINE", line.as_bytes());
            set_scalar(state, "READLINE_POINT", point_chars.to_string().as_bytes());
            set_scalar(state, "READLINE_MARK", mark_chars.to_string().as_bytes());

            let _ = host.eval_bash_x_command(state, world, cmd.as_bytes());

            let new_line = read_scalar_bytes(state, "READLINE_LINE")
                .map(|b| String::from_utf8_lossy(b.as_bytes()).into_owned())
                .unwrap_or_default();
            let pt_chars = read_scalar_bytes(state, "READLINE_POINT")
                .map_or(new_line.chars().count(), |b| {
                    parse_readline_point(b.as_bytes())
                });
            let clamped_pt = pt_chars.min(new_line.chars().count());
            let cursor_byte = new_line
                .char_indices()
                .nth(clamped_pt)
                .map_or(new_line.len(), |(idx, _)| idx);
            self.buffer.set_text_and_cursor_byte(new_line, cursor_byte);
            self.history_nav.reset();

            unset_var(state, "READLINE_LINE");
            unset_var(state, "READLINE_POINT");
            unset_var(state, "READLINE_MARK");
            self.renderer.reset();
            return Some(LoopAction::Continue);
        }

        if let Some(mac) = rl
            .macros
            .get(km)
            .and_then(|m| find_decoded(m, raw))
            .cloned()
        {
            let decoded = decode_readline_keyseq(mac.as_bytes());
            if !decoded.is_empty() && self.macro_depth < 64 {
                self.macro_depth = self.macro_depth.saturating_add(1);
                self.decoder.prepend_bytes(&decoded);
            }
            return Some(LoopAction::Continue);
        }

        let func = rl
            .bindings
            .get(km)
            .and_then(|m| find_decoded(m, raw))
            .cloned()?;
        match func.as_bytes() {
            b"accept-line" => Some(LoopAction::Accept),
            b"redraw-current-line" => {
                self.renderer.reset();
                Some(LoopAction::Continue)
            }
            b"vi-insertion-mode" | b"vi-editing-mode" => {
                self.switch_keymap(b"viins");
                Some(LoopAction::Continue)
            }
            b"vi-movement-mode" => {
                self.switch_keymap(b"vicmd");
                Some(LoopAction::Continue)
            }
            b"emacs-editing-mode" => {
                self.switch_keymap(b"emacs");
                Some(LoopAction::Continue)
            }
            b"beginning-of-line" | b"end-of-line" | b"kill-line" | b"clear-screen"
                if raw.len() > 1 =>
            {
                Some(self.run_builtin_widget(func.as_bytes(), event, state, world, host))
            }
            b"unix-line-discard" if raw.len() > 1 => {
                Some(self.run_builtin_widget(b"backward-kill-line", event, state, world, host))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReadLineResult, ZleEditor, ZleHost};
    use osh_core::DialectId;
    use osh_core::Fd;
    use osh_sys::MockWorld;

    struct BashTestHost {
        last_cmd: Vec<u8>,
    }

    impl ZleHost<MockWorld> for BashTestHost {
        fn expand_prompt(&mut self, _: &mut ShellState, _: &mut MockWorld, _: &[u8]) -> SmallBytes {
            SmallBytes::from("$ ")
        }
        fn run_hook_list(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: &[u8],
            _: &[SmallBytes],
        ) {
        }
        fn invoke_widget_fn(
            &mut self,
            _: &mut ShellState,
            _: &mut MockWorld,
            _: &[u8],
            _: &[SmallBytes],
        ) -> i32 {
            0
        }
        fn eval_bash_x_command(
            &mut self,
            state: &mut ShellState,
            _: &mut MockWorld,
            command: &[u8],
        ) -> i32 {
            self.last_cmd = command.to_vec();
            match command {
                b"rewrite" => {
                    set_scalar(state, "READLINE_LINE", b"echo replaced");
                    set_scalar(state, "READLINE_POINT", b"0x7fffffff");
                }
                b"chain_one" => {
                    let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
                    rl.bindings
                        .entry(SmallBytes::from("emacs"))
                        .or_default()
                        .insert(
                            SmallBytes::from("\\C-x\\C-_2"),
                            SmallBytes::from("accept-line"),
                        );
                    set_scalar(state, "READLINE_LINE", b"chained");
                    set_scalar(state, "READLINE_POINT", b"7");
                }
                _ => {}
            }
            0
        }
    }

    #[test]
    fn decode_readline_keyseq_handles_common_escapes() {
        assert_eq!(decode_readline_keyseq(br"\C-r"), vec![0x12]);
        assert_eq!(
            decode_readline_keyseq(br"\C-x\C-_1"),
            vec![0x18, 0x1f, b'1']
        );
        assert_eq!(decode_readline_keyseq(br"\M-c"), vec![0x1b, b'c']);
        assert_eq!(decode_readline_keyseq(br"\M-\C-x"), vec![0x1b, 0x18]);
        assert_eq!(
            decode_readline_keyseq(br"\a\e\x1b\033"),
            vec![0x07, 0x1b, 0x1b, 0x1b]
        );
        assert_eq!(decode_readline_keyseq(br"\C-?"), vec![0x7f]);
        assert_eq!(decode_readline_keyseq(br"\C-@"), vec![0x00]);
    }

    #[test]
    fn parse_readline_point_handles_decimal_hex_and_negative() {
        assert_eq!(parse_readline_point(b"0"), 0);
        assert_eq!(parse_readline_point(b"42"), 42);
        assert_eq!(parse_readline_point(b"0x7fffffff"), 0x7fffffff);
        assert_eq!(parse_readline_point(b"0X10"), 16);
        assert_eq!(parse_readline_point(b"-1"), 0);
        assert_eq!(parse_readline_point(b"  +9 "), 9);
    }

    #[test]
    fn bash_bind_x_updates_buffer_and_unsets_readline_vars() {
        let mut state = ShellState::new(DialectId::Bash, true);
        let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
        rl.initialized = true;
        rl.x_bindings
            .entry(SmallBytes::from("emacs"))
            .or_default()
            .insert(SmallBytes::from("\\C-r"), SmallBytes::from("rewrite"));

        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_stdin(b"abc\x12!\r");

        let mut ed = ZleEditor::new();
        let mut host = BashTestHost {
            last_cmd: Vec::new(),
        };
        assert_eq!(
            ed.read_line(&mut state, &mut world, &mut host),
            ReadLineResult::Line(SmallBytes::from("echo replaced!"))
        );
        assert_eq!(host.last_cmd, b"rewrite");
        assert!(read_scalar_bytes(&state, "READLINE_LINE").is_none());
        assert!(read_scalar_bytes(&state, "READLINE_POINT").is_none());
        assert!(read_scalar_bytes(&state, "READLINE_MARK").is_none());
    }

    #[test]
    fn bash_macro_chains_x_binding_and_accept_line() {
        let mut state = ShellState::new(DialectId::Bash, true);
        let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
        rl.initialized = true;
        rl.macros
            .entry(SmallBytes::from("emacs"))
            .or_default()
            .insert(
                SmallBytes::from("\\C-r"),
                SmallBytes::from("\\C-x\\C-_1\\C-x\\C-_2"),
            );
        rl.x_bindings
            .entry(SmallBytes::from("emacs"))
            .or_default()
            .insert(
                SmallBytes::from("\\C-x\\C-_1"),
                SmallBytes::from("chain_one"),
            );

        let mut world = MockWorld::new();
        world.set_tty(Fd::STDIN, "/dev/pts/0");
        world.set_stdin(b"\x12");

        let mut ed = ZleEditor::new();
        let mut host = BashTestHost {
            last_cmd: Vec::new(),
        };
        assert_eq!(
            ed.read_line(&mut state, &mut world, &mut host),
            ReadLineResult::Line(SmallBytes::from("chained"))
        );
        assert_eq!(host.last_cmd, b"chain_one");
    }
}
