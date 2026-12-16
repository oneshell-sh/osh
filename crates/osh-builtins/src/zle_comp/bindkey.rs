//! `bindkey` builtin from `zsh/zle`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{write_all_fd, write_stderr};

/// `bindkey [-ev] [-a] [-M keymap] [-N new [old]] [-A old new] [-D keymap] [-lL] [-rs] [key [widget]]`
pub(crate) fn builtin_bindkey<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.modules.load("zsh/zle");
    let mut keymap: SmallBytes = SmallBytes::from("main");
    let mut explicit_keymap = false;
    let mut list_keymaps = false;
    let mut as_commands = false;
    let mut remove_mode = false;
    let mut string_mode = false;
    let mut new_km = false;
    let mut link_km = false;
    let mut delete_km = false;
    let mut select_mode: Option<&'static str> = None;
    let mut prefix_filter: Option<Vec<u8>> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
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
                b'R' | b'm' => {}
                b'M' => {
                    let km = if ci + 1 < b.len() {
                        SmallBytes::from_slice(&b[ci + 1..])
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.clone()
                    } else {
                        write_stderr(world, "bindkey", "option requires an argument: -M");
                        return Ok(ExitStatus::FAILURE);
                    };
                    keymap = km;
                    explicit_keymap = true;
                    break;
                }
                b'p' => {
                    let pfx = if ci + 1 < b.len() {
                        &b[ci + 1..]
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.as_bytes()
                    } else {
                        write_stderr(world, "bindkey", "option requires an argument: -p");
                        return Ok(ExitStatus::FAILURE);
                    };
                    prefix_filter = Some(decode_bindkey_seq(pfx));
                    break;
                }
                _ => {
                    write_stderr(
                        world,
                        "bindkey",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let rest = &args[idx..];

    if let Some(target) = select_mode {
        state.keymaps.select_main(target);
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
            write_stderr(world, "bindkey", "not enough arguments for -A");
            return Ok(ExitStatus::FAILURE);
        }
        if state.keymaps.link_keymap(rest[1].clone(), rest[0].clone()) {
            return Ok(ExitStatus::SUCCESS);
        }
        write_stderr(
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
            let keys: Vec<SmallBytes> = state
                .keymaps
                .keymap_bindings(km.as_bytes())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            for k in keys {
                let _ = state.keymaps.unbind(km.as_bytes(), k.as_bytes());
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if remove_mode {
        for key in rest {
            let seq = decode_bindkey_seq(key.as_bytes());
            let _ = state.keymaps.unbind(keymap.as_bytes(), &seq);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if rest.is_empty() {
        let Some(bindings) = state.keymaps.keymap_bindings(keymap.as_bytes()) else {
            write_stderr(
                world,
                "bindkey",
                &format!(
                    "no such keymap: {}",
                    String::from_utf8_lossy(keymap.as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        };
        let mut pairs: Vec<(&[u8], &[u8])> = bindings
            .iter()
            .filter_map(|(k, v)| {
                if let Some(ref pfx) = prefix_filter
                    && !k.as_bytes().starts_with(pfx)
                {
                    return None;
                }
                Some((k.as_bytes(), v.as_bytes()))
            })
            .collect();
        pairs.sort_unstable_by_key(|(k, _)| *k);
        let mut out = Vec::new();
        for (k, v) in pairs {
            format_binding_line(
                k,
                v,
                as_commands,
                explicit_keymap.then_some(keymap.as_bytes()),
                &mut out,
            );
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if rest.len() == 1 {
        let seq = decode_bindkey_seq(rest[0].as_bytes());
        let widget = state
            .keymaps
            .lookup(keymap.as_bytes(), &seq)
            .map_or(b"undefined-key".as_slice(), SmallBytes::as_bytes);
        let mut out = Vec::new();
        format_binding_line(
            &seq,
            widget,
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
        let target = if string_mode {
            SmallBytes::from(decode_bindkey_seq(rest[i + 1].as_bytes()))
        } else {
            rest[i + 1].clone()
        };
        if !state.keymaps.bind(keymap.as_bytes(), seq, target) {
            write_stderr(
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
    for name in state.keymaps.keymap_names() {
        if !filter.is_empty() && !filter.iter().any(|r| r.as_bytes() == name.as_bytes()) {
            continue;
        }
        if as_commands {
            if name.as_bytes() == b"main" {
                out.extend_from_slice(b"bindkey -A ");
                out.extend_from_slice(state.keymaps.main_target());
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
        write_stderr(world, "bindkey", "not enough arguments for -N");
        return Ok(ExitStatus::FAILURE);
    };
    let copied: Option<Vec<(SmallBytes, SmallBytes)>> = rest.get(1).and_then(|old| {
        state
            .keymaps
            .keymap_bindings(old.as_bytes())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    });
    if rest.len() >= 2 && copied.is_none() {
        write_stderr(
            world,
            "bindkey",
            &format!(
                "no such keymap: {}",
                String::from_utf8_lossy(rest[1].as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let _ = state.keymaps.new_keymap(new_name.clone());
    if let Some(pairs) = copied {
        for (k, v) in pairs {
            state.keymaps.bind(new_name.as_bytes(), k, v);
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn format_binding_line(
    seq: &[u8],
    widget: &[u8],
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
    }
    out.push(b'"');
    format_bindkey_seq(seq, out);
    out.extend_from_slice(b"\" ");
    out.extend_from_slice(widget);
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
