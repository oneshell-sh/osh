//! `bindkey` builtin from `zsh/zle`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{KeyBinding, ShellState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_utf8_locale, write_all_fd, write_builtin_stderr};

/// `bindkey [-ev] [-a] [-M keymap] [-N new [old]] [-A old new] [-D keymap] [-lL] [-rs] [key [widget]]`
pub(crate) fn builtin_bindkey<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.session.modules.load("zsh/zle");
    state.seed_zle_bracketed_paste();
    let mut keymap: SmallBytes = SmallBytes::from("main");
    let mut explicit_keymap = false;
    let mut list_keymaps = false;
    let mut as_commands = false;
    let mut remove_mode = false;
    let mut string_mode = false;
    let mut new_km = false;
    let mut link_km = false;
    let mut delete_km = false;
    let mut reset_defaults = false;
    let mut select_mode: Option<&'static str> = None;
    let mut prefix_filter: Option<Vec<u8>> = None;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'e' => select_mode = Some("emacs"),
            b'v' => select_mode = Some("viins"),
            b'a' => {
                keymap = SmallBytes::from("vicmd");
                explicit_keymap = true;
            }
            b'l' => list_keymaps = true,
            b'L' => as_commands = true,
            b'r' => remove_mode = true,
            b's' => string_mode = true,
            b'N' => new_km = true,
            b'A' => link_km = true,
            b'D' => delete_km = true,
            b'd' => reset_defaults = true,
            b'R' | b'm' => {}
            b'M' => match fp.take_arg_or_err(state, world, "bindkey", b'M') {
                Ok(km) => {
                    keymap = SmallBytes::from_slice(km);
                    explicit_keymap = true;
                }
                Err(st) => return Ok(st),
            },
            b'p' => match fp.take_arg_or_err(state, world, "bindkey", b'p') {
                Ok(pfx) => prefix_filter = Some(decode_bindkey_seq(pfx)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "bindkey", c)),
        }
    }

    let rest = fp.rest();

    if reset_defaults {
        state.ensure_zle_mut().keymaps.reset_defaults();
        if rest.is_empty() && !list_keymaps && !as_commands && select_mode.is_none() {
            return Ok(ExitStatus::SUCCESS);
        }
    }

    if let Some(target) = select_mode {
        state.ensure_zle_mut().keymaps.select_main(target);
        if rest.is_empty() && !list_keymaps && !as_commands {
            return Ok(ExitStatus::SUCCESS);
        }
    }

    if list_keymaps {
        return list_keymap_names(rest, as_commands, state, world);
    }

    if new_km {
        return create_new_keymap(rest, state, world);
    }

    if link_km {
        if rest.len() < 2 {
            write_builtin_stderr(state, world, "bindkey", "not enough arguments for -A");
            return Ok(ExitStatus::FAILURE);
        }
        if state
            .ensure_zle_mut()
            .keymaps
            .link_keymap(rest[1].clone(), rest[0].clone())
        {
            return Ok(ExitStatus::SUCCESS);
        }
        write_builtin_stderr(
            state,
            world,
            "bindkey",
            &format!(
                "no such keymap: {}",
                String::from_utf8_lossy(rest[0].as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }

    if delete_km {
        for km in rest {
            if !state.ensure_zle_mut().keymaps.delete_keymap(km.as_bytes()) {
                write_builtin_stderr(
                    state,
                    world,
                    "bindkey",
                    &format!("no such keymap: {}", String::from_utf8_lossy(km.as_bytes())),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if remove_mode {
        for key in rest {
            let seq = decode_bindkey_seq(key.as_bytes());
            let _ = state
                .ensure_zle_mut()
                .keymaps
                .unbind(keymap.as_bytes(), &seq);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if rest.is_empty() {
        let Some(bindings) = state
            .ensure_zle_mut()
            .keymaps
            .keymap_bindings(keymap.as_bytes())
        else {
            write_builtin_stderr(
                state,
                world,
                "bindkey",
                &format!(
                    "no such keymap: {}",
                    String::from_utf8_lossy(keymap.as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        };
        let mut pairs: Vec<(&[u8], &KeyBinding)> = bindings
            .iter()
            .filter_map(|(k, v)| {
                if let Some(ref pfx) = prefix_filter
                    && !k.as_bytes().starts_with(pfx)
                {
                    return None;
                }
                Some((k.as_bytes(), v))
            })
            .collect();
        pairs.sort_unstable_by_key(|(k, _)| *k);
        let mut out = Vec::new();
        for (k, v) in pairs {
            format_binding_line(
                k,
                Some(v),
                as_commands,
                explicit_keymap.then_some(keymap.as_bytes()),
                &mut out,
            );
        }
        let resolved_km = if keymap.as_bytes() == b"main" {
            state.ensure_zle_mut().keymaps.main_target()
        } else {
            keymap.as_bytes()
        };
        if prefix_filter.is_none()
            && !as_commands
            && matches!(resolved_km, b"emacs" | b"viins")
            && (is_utf8_locale(state) || state.core.options.get(osh_core::OptId::Multibyte))
        {
            out.extend_from_slice(b"\"\\M-^@\"-\"\\M-^?\" self-insert\n");
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if rest.len() == 1 {
        let seq = decode_bindkey_seq(rest[0].as_bytes());
        let binding = state
            .ensure_zle_mut()
            .keymaps
            .lookup_binding(keymap.as_bytes(), &seq);
        let mut out = Vec::new();
        format_binding_line(
            &seq,
            binding,
            as_commands,
            explicit_keymap.then_some(keymap.as_bytes()),
            &mut out,
        );
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut i = 0usize;
    while i + 1 < rest.len() {
        let seq = decode_bindkey_seq(rest[i].as_bytes());
        let ok = if string_mode {
            let rep = SmallBytes::from(decode_bindkey_seq(rest[i + 1].as_bytes()));
            state
                .ensure_zle_mut()
                .keymaps
                .bind_string(keymap.as_bytes(), seq, rep)
        } else {
            state
                .ensure_zle_mut()
                .keymaps
                .bind(keymap.as_bytes(), seq, rest[i + 1].clone())
        };
        if !ok {
            write_builtin_stderr(
                state,
                world,
                "bindkey",
                &format!(
                    "no such keymap: {}",
                    String::from_utf8_lossy(keymap.as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        i += 2;
    }
    Ok(ExitStatus::SUCCESS)
}

fn list_keymap_names<W: OsWorld>(
    filter: &[SmallBytes],
    as_commands: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut out = Vec::new();
    for name in state
        .zle_ref()
        .into_iter()
        .flat_map(|z| z.keymaps.keymap_names())
    {
        if !filter.is_empty() && !filter.iter().any(|r| r.as_bytes() == name.as_bytes()) {
            continue;
        }
        if as_commands {
            if name.as_bytes() == b"main" {
                out.extend_from_slice(b"bindkey -A ");
                if let Some(zle) = state.zle_ref() {
                    out.extend_from_slice(zle.keymaps.main_target());
                }
                out.extend_from_slice(b" main\n");
            } else {
                out.extend_from_slice(b"bindkey -N ");
                out.extend_from_slice(name.as_bytes());
                out.push(b'\n');
            }
        } else {
            out.extend_from_slice(name.as_bytes());
            out.push(b'\n');
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn create_new_keymap<W: OsWorld>(
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(new_name) = rest.first() else {
        write_builtin_stderr(state, world, "bindkey", "not enough arguments for -N");
        return Ok(ExitStatus::FAILURE);
    };
    let copied: Option<Vec<(SmallBytes, KeyBinding)>> = rest.get(1).and_then(|old| {
        state
            .ensure_zle_mut()
            .keymaps
            .keymap_bindings(old.as_bytes())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    });
    if rest.len() >= 2 && copied.is_none() {
        write_builtin_stderr(
            state,
            world,
            "bindkey",
            &format!(
                "no such keymap: {}",
                String::from_utf8_lossy(rest[1].as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let _ = state.ensure_zle_mut().keymaps.new_keymap(new_name.clone());
    if let Some(pairs) = copied {
        for (k, v) in pairs {
            state
                .ensure_zle_mut()
                .keymaps
                .bind_entry(new_name.as_bytes(), k, v);
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn format_binding_line(
    seq: &[u8],
    binding: Option<&KeyBinding>,
    as_command: bool,
    keymap: Option<&[u8]>,
    out: &mut Vec<u8>,
) {
    if as_command {
        out.extend_from_slice(b"bindkey ");
        if let Some(km) = keymap {
            out.extend_from_slice(b"-M ");
            out.extend_from_slice(km);
            out.push(b' ');
        }
        if matches!(binding, Some(KeyBinding::StringMacro(_))) {
            out.extend_from_slice(b"-s ");
        }
    }
    out.push(b'"');
    format_bindkey_seq(seq, out);
    out.extend_from_slice(b"\" ");
    match binding {
        Some(KeyBinding::Widget(w)) => out.extend_from_slice(w.as_bytes()),
        Some(KeyBinding::StringMacro(s)) => {
            out.push(b'"');
            format_bindkey_seq(s.as_bytes(), out);
            out.push(b'"');
        }
        None => out.extend_from_slice(b"undefined-key"),
    }
    out.push(b'\n');
}

fn decode_bindkey_seq(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'^' && i + 1 < raw.len() {
            out.push(ctrl_byte(raw[i + 1]));
            i += 2;
            continue;
        }
        if raw[i] == b'\\' && i + 1 < raw.len() {
            i += 1;
            match raw[i] {
                b'e' | b'E' => {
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
                b'\\' | b'^' | b'"' => {
                    out.push(raw[i]);
                    i += 1;
                }
                b'C' if i + 2 < raw.len() && raw[i + 1] == b'-' => {
                    out.push(ctrl_byte(raw[i + 2]));
                    i += 3;
                }
                b'M' if i + 2 < raw.len() && raw[i + 1] == b'-' => {
                    out.push(raw[i + 2] | 0x80);
                    i += 3;
                }
                b'x' => {
                    i += 1;
                    let mut val = 0u8;
                    let mut digits = 0;
                    while i < raw.len() && digits < 2 {
                        let Some(d) = hex_digit(raw[i]) else {
                            break;
                        };
                        val = (val << 4) | d;
                        i += 1;
                        digits += 1;
                    }
                    out.push(if digits > 0 { val } else { b'x' });
                }
                b'0'..=b'7' => {
                    let mut val = 0u16;
                    let mut digits = 0;
                    while i < raw.len() && digits < 3 && (b'0'..=b'7').contains(&raw[i]) {
                        val = (val << 3) | u16::from(raw[i] - b'0');
                        i += 1;
                        digits += 1;
                    }
                    out.push((val & 0xff) as u8);
                }
                other => {
                    out.push(other);
                    i += 1;
                }
            }
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn ctrl_byte(ch: u8) -> u8 {
    if ch == b'?' {
        0x7f
    } else {
        ch.to_ascii_uppercase() ^ 0x40
    }
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn format_bindkey_seq(seq: &[u8], out: &mut Vec<u8>) {
    for &b in seq {
        match b {
            0x1b => out.extend_from_slice(b"^["),
            0x7f => out.extend_from_slice(b"^?"),
            0..=0x1f => {
                out.push(b'^');
                out.push(b + 0x40);
            }
            b'"' | b'\\' => {
                out.push(b'\\');
                out.push(b);
            }
            0x20..=0x7e => out.push(b),
            _ => out.extend_from_slice(format!("\\x{b:02x}").as_bytes()),
        }
    }
}
