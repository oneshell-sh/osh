//! Zsh prompt escape expansion used by `print -P`.

use osh_core::SmallBytes;
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::util::get_var_scalar;

/// Expands Zsh prompt escapes (`%N`, `%n`, `%m`, `%M`, `%~`, `%d`, `%/`, `%c`, `%C`, `%.`,
/// `%i`, `%?`, `%#`, `%F{...}`, `%f`, `%K{...}`, `%k`, `%B`/`%b`, `%U`/`%u`, `%S`/`%s`,
/// `%{...%}`, `%%`) into `out`.
pub(crate) fn expand_prompt<W: OsWorld>(
    input: &[u8],
    state: &ShellState,
    world: &W,
    out: &mut Vec<u8>,
) {
    let mut i = 0usize;
    while i < input.len() {
        if input[i] != b'%' || i + 1 >= input.len() {
            out.push(input[i]);
            i += 1;
            continue;
        }
        i += 1;
        // Skip optional leading numeric argument (e.g. `%2~`, `%1c`).
        let num_start = i;
        while i < input.len() && input[i].is_ascii_digit() {
            i += 1;
        }
        if i >= input.len() {
            out.push(b'%');
            out.extend_from_slice(&input[num_start..]);
            break;
        }
        let num_arg: Option<usize> = if i > num_start {
            std::str::from_utf8(&input[num_start..i])
                .ok()
                .and_then(|s| s.parse().ok())
        } else {
            None
        };

        match input[i] {
            b'%' => out.push(b'%'),
            b'?' => out.extend_from_slice(state.last_status.code().to_string().as_bytes()),
            b'n' => {
                let user = get_var_scalar(state, b"USER")
                    .or_else(|| get_var_scalar(state, b"LOGNAME"))
                    .unwrap_or_else(SmallBytes::empty);
                out.extend_from_slice(user.as_bytes());
            }
            b'N' => {
                let name = state
                    .script_name
                    .as_ref()
                    .map(SmallBytes::as_bytes)
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!state.arg0.is_empty()).then_some(state.arg0.as_bytes()))
                    .or_else(|| {
                        state
                            .current_source_file
                            .as_ref()
                            .map(SmallBytes::as_bytes)
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        (!state.zsh_argzero.is_empty()).then_some(state.zsh_argzero.as_bytes())
                    })
                    .unwrap_or(b"osh");
                out.extend_from_slice(name);
            }
            b'i' => out.extend_from_slice(state.current_lineno.to_string().as_bytes()),
            b'M' => {
                let host = world.hostname();
                out.extend_from_slice(host.as_bytes());
            }
            b'm' => {
                let host = world.hostname();
                let bytes = host.as_bytes();
                let short = match bytes.iter().position(|&b| b == b'.') {
                    Some(dot) => &bytes[..dot],
                    None => bytes,
                };
                out.extend_from_slice(short);
            }
            b'/' | b'd' => {
                if let Ok(cwd) = world.getcwd() {
                    emit_path_tail(cwd.as_bytes(), num_arg, out);
                }
            }
            b'~' => {
                if let Ok(cwd) = world.getcwd() {
                    let tilde = format_tilde_path(cwd.as_bytes(), state);
                    emit_path_tail(&tilde, num_arg, out);
                }
            }
            b'c' | b'.' => {
                if let Ok(cwd) = world.getcwd() {
                    let tilde = format_tilde_path(cwd.as_bytes(), state);
                    emit_path_tail(&tilde, Some(num_arg.unwrap_or(1)), out);
                }
            }
            b'C' => {
                if let Ok(cwd) = world.getcwd() {
                    emit_path_tail(cwd.as_bytes(), Some(num_arg.unwrap_or(1)), out);
                }
            }
            b'#' => out.push(if world.euid() == 0 { b'#' } else { b'%' }),
            b'B' => out.extend_from_slice(b"\x1b[1m"),
            b'b' => out.extend_from_slice(b"\x1b[22m"),
            b'U' => out.extend_from_slice(b"\x1b[4m"),
            b'u' => out.extend_from_slice(b"\x1b[24m"),
            b'S' => out.extend_from_slice(b"\x1b[7m"),
            b's' => out.extend_from_slice(b"\x1b[27m"),
            b'f' => out.extend_from_slice(b"\x1b[39m"),
            b'k' => out.extend_from_slice(b"\x1b[49m"),
            b'F' | b'K' => {
                let is_fg = input[i] == b'F';
                if i + 1 < input.len() && input[i + 1] == b'{' {
                    if let Some(rel_end) = input[i + 2..].iter().position(|&b| b == b'}') {
                        let color = &input[i + 2..i + 2 + rel_end];
                        emit_ansi_color(color, is_fg, out);
                        i += 2 + rel_end;
                    }
                } else if let Some(n) = num_arg {
                    let code = n.to_string();
                    emit_ansi_color(code.as_bytes(), is_fg, out);
                }
            }
            b'{' => {
                // Zero-width literal sequence `%{...%}`: emit inner bytes verbatim.
                let start = i + 1;
                let mut pos = start;
                while pos + 1 < input.len() {
                    if input[pos] == b'%' && input[pos + 1] == b'}' {
                        out.extend_from_slice(&input[start..pos]);
                        i = pos + 1;
                        break;
                    }
                    pos += 1;
                }
            }
            other => {
                out.push(b'%');
                out.extend_from_slice(&input[num_start..i]);
                out.push(other);
            }
        }
        i += 1;
    }
}

fn format_tilde_path(cwd: &[u8], state: &ShellState) -> Vec<u8> {
    if let Some(home) = get_var_scalar(state, b"HOME")
        && !home.is_empty()
        && let Some(rest) = cwd.strip_prefix(home.as_bytes())
        && (rest.is_empty() || rest.starts_with(b"/"))
    {
        let mut res = Vec::with_capacity(1 + rest.len());
        res.push(b'~');
        res.extend_from_slice(rest);
        return res;
    }
    cwd.to_vec()
}

fn emit_path_tail(path: &[u8], trailing: Option<usize>, out: &mut Vec<u8>) {
    let Some(count) = trailing.filter(|&c| c > 0) else {
        out.extend_from_slice(path);
        return;
    };
    if path == b"/" || path == b"~" {
        out.extend_from_slice(path);
        return;
    }
    let parts: Vec<&[u8]> = path
        .split(|&b| b == b'/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() <= count {
        out.extend_from_slice(path);
        return;
    }
    for (idx, part) in parts[parts.len() - count..].iter().enumerate() {
        if idx > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
}

fn emit_ansi_color(spec: &[u8], fg: bool, out: &mut Vec<u8>) {
    let base: u8 = if fg { 30 } else { 40 };
    let text = String::from_utf8_lossy(spec);
    let lower = text.trim().to_ascii_lowercase();
    let named: Option<u8> = match lower.as_str() {
        "black" => Some(base),
        "red" => Some(base + 1),
        "green" => Some(base + 2),
        "yellow" => Some(base + 3),
        "blue" => Some(base + 4),
        "magenta" => Some(base + 5),
        "cyan" => Some(base + 6),
        "white" => Some(base + 7),
        "default" => Some(base + 9),
        _ => None,
    };
    if let Some(code) = named {
        out.extend_from_slice(format!("\x1b[{code}m").as_bytes());
        return;
    }
    if let Ok(idx) = lower.parse::<u8>() {
        if idx < 8 {
            out.extend_from_slice(format!("\x1b[{}m", base + idx).as_bytes());
        } else {
            let prefix = if fg { 38 } else { 48 };
            out.extend_from_slice(format!("\x1b[{prefix};5;{idx}m").as_bytes());
        }
        return;
    }
    if let Some(hex) = lower.strip_prefix('#')
        && hex.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        )
    {
        let prefix = if fg { 38 } else { 48 };
        out.extend_from_slice(format!("\x1b[{prefix};2;{r};{g};{b}m").as_bytes());
    }
}
