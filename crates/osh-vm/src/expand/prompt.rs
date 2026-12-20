//! Zsh prompt escape expansion (`%N`, `%x`, `%i`, `%~`, `%F{...}`, `%(?.t.f)`, etc.).

use osh_core::SmallBytes;
use osh_state::{ScopeKind, ShellState};
use osh_sys::OsWorld;

use crate::expand::prompt_date::emit_prompt_date;
use crate::traits::EvalHost;

/// Expands Zsh prompt escape sequences in `input` against `state` and `world`.
///
/// Visual formatting directives (`%F{...}`, `%f`, `%K{...}`, `%k`, `%B`, `%b`, `%U`, `%u`,
/// `%S`, `%s`) emit ANSI SGR escapes when `state.interactive` is `true` and are stripped
/// when non-interactive, matching Zsh prompt expansion behavior.
#[must_use]
pub fn expand_prompt(input: &[u8], state: &ShellState, world: &dyn OsWorld) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 16);
    expand_prompt_into(input, state, world, None, &mut out);
    SmallBytes::from(out)
}

/// Expands Zsh prompt escapes with [`EvalHost`] support for `zsh_directory_name` (`%~` / `%c`).
#[must_use]
pub fn expand_prompt_with_host<W: OsWorld>(
    input: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> SmallBytes {
    let dyn_pwd = if input.contains(&b'%')
        && (input.contains(&b'~') || input.contains(&b'c') || input.contains(&b'.'))
    {
        let cwd = resolve_cwd(state, world);
        crate::expand::dyn_dir::contract_dynamic_named_dir(state, world, host, cwd.as_bytes())
    } else {
        None
    };
    let mut out = Vec::with_capacity(input.len() + 16);
    expand_prompt_into(
        input,
        state,
        world,
        dyn_pwd.as_ref().map(SmallBytes::as_bytes),
        &mut out,
    );
    SmallBytes::from(out)
}

fn expand_prompt_into(
    input: &[u8],
    state: &ShellState,
    world: &dyn OsWorld,
    dyn_pwd: Option<&[u8]>,
    out: &mut Vec<u8>,
) {
    let mut i = 0usize;
    while i < input.len() {
        if input[i] != b'%' {
            out.push(input[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= input.len() {
            out.push(b'%');
            break;
        }

        // Parse optional signed numeric prefix (e.g. `%1~`, `%-2/`, `%2m`).
        let num = parse_optional_number(input, &mut i);
        let Some(&code) = input.get(i) else {
            out.push(b'%');
            break;
        };
        i += 1;

        match code {
            b'%' => out.push(b'%'),
            b')' => out.push(b')'),
            b'N' => out.extend_from_slice(resolve_prompt_n(state).as_bytes()),
            b'x' => {
                let x = resolve_prompt_x(state);
                append_path_components(x.as_bytes(), num, out);
            }
            b'i' | b'I' => out.extend_from_slice(state.current_lineno.to_string().as_bytes()),
            b'v' => {
                let idx = num.unwrap_or(1).max(1) as i64;
                if let Some(sym) = state.interner.lookup(b"psvar")
                    && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
                    && let Some(ref val) = slot.value
                    && let Some(elem) = val.get_indexed(idx, osh_core::ArrayBase::OneBased)
                {
                    out.extend_from_slice(elem.as_bytes());
                }
            }
            b'n' => out.extend_from_slice(resolve_prompt_user(state, world).as_bytes()),
            b'M' => out.extend_from_slice(resolve_prompt_host(state, world).as_bytes()),
            b'm' => {
                let host = resolve_prompt_host(state, world);
                let count = num.unwrap_or(1);
                append_host_components(host.as_bytes(), count, out);
            }
            b'd' | b'/' => {
                let cwd = resolve_cwd(state, world);
                append_path_components(cwd.as_bytes(), num, out);
            }
            b'~' => {
                let fallback;
                let bytes = match dyn_pwd {
                    Some(dp) => dp,
                    None => {
                        fallback = resolve_tilde_cwd(state, world);
                        fallback.as_bytes()
                    }
                };
                append_path_components(bytes, num, out);
            }
            b'c' | b'.' => {
                let fallback;
                let bytes = match dyn_pwd {
                    Some(dp) => dp,
                    None => {
                        fallback = resolve_tilde_cwd(state, world);
                        fallback.as_bytes()
                    }
                };
                append_path_components(bytes, Some(num.unwrap_or(1)), out);
            }
            b'C' => {
                let cwd = resolve_cwd(state, world);
                append_path_components(cwd.as_bytes(), Some(num.unwrap_or(1)), out);
            }
            b'?' => out.extend_from_slice(state.last_status.code().to_string().as_bytes()),
            b'#' => out.push(if world.euid() == 0 { b'#' } else { b'%' }),
            b'h' | b'!' => out.extend_from_slice(state.history.len().to_string().as_bytes()),
            b'_' => {
                let slice = match num {
                    Some(n) if n > 0 => {
                        let keep = (n as usize).min(state.prompt_cmdstack.len());
                        &state.prompt_cmdstack[state.prompt_cmdstack.len() - keep..]
                    }
                    _ => state.prompt_cmdstack.as_slice(),
                };
                for (idx, word) in slice.iter().enumerate() {
                    if idx > 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(word.as_bytes());
                }
            }
            b'L' => out.extend_from_slice(resolve_shlvl(state).to_string().as_bytes()),
            b'B' => emit_sgr(term_supports_sgr(state), b"\x1b[1m", out),
            b'b' => emit_sgr(term_supports_sgr(state), b"\x1b[0m", out),
            b'U' => emit_sgr(term_supports_sgr(state), b"\x1b[4m", out),
            b'u' => emit_sgr(term_supports_sgr(state), b"\x1b[24m", out),
            b'S' => emit_sgr(term_supports_sgr(state), b"\x1b[7m", out),
            b's' => emit_sgr(term_supports_sgr(state), b"\x1b[27m", out),
            b'f' => out.extend_from_slice(b"\x1b[39m"),
            b'k' => out.extend_from_slice(b"\x1b[49m"),
            b'F' | b'K' => {
                let is_bg = code == b'K';
                let color_arg = parse_braced_arg(input, &mut i);
                if let Some(arg) = color_arg {
                    emit_color_sgr(arg, is_bg, out);
                } else if let Some(n) = num {
                    let s = n.to_string();
                    emit_color_sgr(s.as_bytes(), is_bg, out);
                } else {
                    emit_color_sgr(b"default", is_bg, out);
                }
            }
            b'<' | b'>' => {
                let trunc_left = code == b'<';
                expand_truncation(
                    input,
                    &mut i,
                    num.unwrap_or(0),
                    trunc_left,
                    state,
                    world,
                    out,
                );
            }
            b'w' | b'W' | b'D' | b'T' | b't' | b'*' => {
                let fmt_arg = if code == b'D' {
                    parse_braced_arg(input, &mut i)
                } else {
                    None
                };
                emit_prompt_date(code, fmt_arg, out);
            }
            b'{' => {
                // Literal escape sequence `% {... %}` terminated by `%} `.
                while i < input.len() {
                    if input[i] == b'%' && input.get(i + 1) == Some(&b'}') {
                        i += 2;
                        break;
                    }
                    out.push(input[i]);
                    i += 1;
                }
            }
            b'(' => {
                expand_ternary(input, &mut i, state, world, out);
            }
            other => {
                out.push(b'%');
                out.push(other);
            }
        }
    }
}

fn parse_optional_number(input: &[u8], pos: &mut usize) -> Option<i32> {
    let start = *pos;
    if input.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    let digits_start = *pos;
    while input.get(*pos).is_some_and(u8::is_ascii_digit) {
        *pos += 1;
    }
    if *pos == digits_start {
        *pos = start;
        return None;
    }
    std::str::from_utf8(&input[start..*pos]).ok()?.parse().ok()
}

fn parse_braced_arg<'a>(input: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    if input.get(*pos) != Some(&b'{') {
        return None;
    }
    let start = *pos + 1;
    let rel_end = input[start..].iter().position(|&b| b == b'}')?;
    *pos = start + rel_end + 1;
    Some(&input[start..start + rel_end])
}

fn term_supports_sgr(state: &ShellState) -> bool {
    let Some(sym) = state.interner.lookup(b"TERM") else {
        return false;
    };
    let Some(slot) = state.scopes.get(sym, state.policy.scope_mode) else {
        return false;
    };
    let Some(ref val) = slot.value else {
        return false;
    };
    let term = val.to_scalar_bytes(b' ');
    let tb = term.as_bytes();
    !tb.is_empty() && tb != b"dumb" && tb != b"unknown"
}

fn emit_sgr(enabled: bool, seq: &[u8], out: &mut Vec<u8>) {
    if enabled {
        out.extend_from_slice(seq);
    }
}

fn emit_color_sgr(arg: &[u8], is_bg: bool, out: &mut Vec<u8>) {
    let base: u8 = if is_bg { 40 } else { 30 };
    let ext_code: u8 = if is_bg { 48 } else { 38 };
    let default_code: u8 = if is_bg { 49 } else { 39 };

    let named = match arg {
        b"black" => Some(0u8),
        b"red" => Some(1),
        b"green" => Some(2),
        b"yellow" => Some(3),
        b"blue" => Some(4),
        b"magenta" => Some(5),
        b"cyan" => Some(6),
        b"white" => Some(7),
        b"default" => {
            out.extend_from_slice(format!("\x1b[{default_code}m").as_bytes());
            return;
        }
        _ => None,
    };
    if let Some(c) = named {
        out.extend_from_slice(format!("\x1b[{}m", base + c).as_bytes());
        return;
    }
    if let Some(hex) = arg.strip_prefix(b"#")
        && hex.len() == 6
        && let Ok(s) = std::str::from_utf8(hex)
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        )
    {
        out.extend_from_slice(format!("\x1b[{ext_code};2;{r};{g};{b}m").as_bytes());
        return;
    }
    if let Ok(s) = std::str::from_utf8(arg)
        && let Ok(n) = s.parse::<u8>()
    {
        if n < 8 {
            out.extend_from_slice(format!("\x1b[{}m", base + n).as_bytes());
        } else {
            out.extend_from_slice(format!("\x1b[{ext_code};5;{n}m").as_bytes());
        }
        return;
    }
    // Unrecognized color strings emit the default color reset sequence (Zsh workers/44029).
    out.extend_from_slice(format!("\x1b[{default_code}m").as_bytes());
}

fn expand_truncation(
    input: &[u8],
    pos: &mut usize,
    width: i32,
    trunc_left: bool,
    state: &ShellState,
    world: &dyn OsWorld,
    out: &mut Vec<u8>,
) {
    let delim = if trunc_left { b'<' } else { b'>' };
    let str_start = *pos;
    let Some(rel_end) = input[str_start..].iter().position(|&b| b == delim) else {
        return;
    };
    let trunc_str = &input[str_start..str_start + rel_end];
    *pos = str_start + rel_end + 1;
    if width <= 0 {
        return;
    }
    let max_len = width as usize;
    // Collect content until closing `%<<` / `%>>` or another `%N<` / `%N>` truncation or end.
    let content_start = *pos;
    let mut content_end = input.len();
    let mut scan = *pos;
    while scan < input.len() {
        if input[scan] == b'%' {
            let mut p = scan + 1;
            let has_num = parse_optional_number(input, &mut p).is_some();
            if let Some(&c) = input.get(p) {
                if (c == b'<' || c == b'>') && !has_num && input.get(p + 1) == Some(&c) {
                    content_end = scan;
                    *pos = p + 2;
                    break;
                }
                if (c == b'<' || c == b'>') && has_num {
                    content_end = scan;
                    *pos = scan;
                    break;
                }
                scan = p + 1;
                continue;
            }
        }
        scan += 1;
    }
    if content_end == input.len() {
        *pos = input.len();
    }
    let mut expanded = Vec::new();
    expand_prompt_into(
        &input[content_start..content_end],
        state,
        world,
        None,
        &mut expanded,
    );
    let mut tstr = Vec::new();
    expand_prompt_into(trunc_str, state, world, None, &mut tstr);
    if expanded.len() <= max_len {
        out.extend_from_slice(&expanded);
    } else if tstr.len() >= max_len {
        out.extend_from_slice(&tstr);
    } else {
        let keep = max_len - tstr.len();
        if trunc_left {
            out.extend_from_slice(&tstr);
            out.extend_from_slice(&expanded[expanded.len() - keep..]);
        } else {
            out.extend_from_slice(&expanded[..keep]);
            out.extend_from_slice(&tstr);
        }
    }
}

fn expand_ternary(
    input: &[u8],
    pos: &mut usize,
    state: &ShellState,
    world: &dyn OsWorld,
    out: &mut Vec<u8>,
) {
    let num = parse_optional_number(input, pos);
    let Some(&test_char) = input.get(*pos) else {
        return;
    };
    *pos += 1;
    let Some(&delim) = input.get(*pos) else {
        return;
    };
    *pos += 1;

    let true_start = *pos;
    let true_end = scan_ternary_branch(input, pos, Some(delim));
    let false_start = *pos;
    let false_end = scan_ternary_branch(input, pos, None);

    let cond = eval_ternary_cond(test_char, num, state, world);
    let chosen = if cond {
        &input[true_start..true_end]
    } else {
        &input[false_start..false_end]
    };
    expand_prompt_into(chosen, state, world, None, out);
}

fn scan_ternary_branch(input: &[u8], pos: &mut usize, stop_delim: Option<u8>) -> usize {
    let mut depth = 0usize;
    while *pos < input.len() {
        let b = input[*pos];
        if b == b'%' && *pos + 1 < input.len() {
            let next = input[*pos + 1];
            if next == b'(' {
                depth += 1;
                *pos += 2;
                continue;
            }
            if matches!(next, b'%' | b')') || stop_delim == Some(next) {
                *pos += 2;
                continue;
            }
        }
        if depth == 0 {
            if let Some(d) = stop_delim {
                if b == d {
                    let end = *pos;
                    *pos += 1;
                    return end;
                }
            } else if b == b')' {
                let end = *pos;
                *pos += 1;
                return end;
            }
        } else if b == b')' {
            depth -= 1;
        }
        *pos += 1;
    }
    *pos
}

fn eval_ternary_cond(
    test_char: u8,
    num: Option<i32>,
    state: &ShellState,
    world: &dyn OsWorld,
) -> bool {
    let n = num.unwrap_or(0);
    match test_char {
        b'?' => state.last_status.code() == n,
        b'!' => world.euid() == 0,
        b'#' => u32::try_from(n).is_ok_and(|target| world.euid() == target),
        b'g' => u32::try_from(n).is_ok_and(|target| world.egid() == target),
        b'j' => usize::try_from(n).is_ok_and(|min| state.jobs.len() >= min),
        b'L' => resolve_shlvl(state) >= n,
        b'e' => {
            let depth = state
                .scopes
                .frames
                .iter()
                .filter(|f| matches!(f.kind, ScopeKind::Function { .. }))
                .count();
            usize::try_from(n).is_ok_and(|min| depth >= min)
        }
        b'_' => usize::try_from(n).is_ok_and(|min| state.prompt_cmdstack.len() >= min),
        b'/' | b'd' => {
            let cwd = resolve_cwd(state, world);
            let comps = cwd
                .as_bytes()
                .split(|&b| b == b'/')
                .filter(|s| !s.is_empty())
                .count();
            usize::try_from(n).is_ok_and(|min| comps >= min)
        }
        b'~' | b'c' | b'.' | b'C' => {
            let tilde = resolve_tilde_cwd(state, world);
            let comps = tilde
                .as_bytes()
                .split(|&b| b == b'/')
                .filter(|s| !s.is_empty())
                .count();
            usize::try_from(n).is_ok_and(|min| comps >= min)
        }
        _ => false,
    }
}

fn resolve_prompt_n(state: &ShellState) -> SmallBytes {
    if let Some(ref name) = state.script_name
        && !name.is_empty()
    {
        return name.clone();
    }
    if let Some(ref src) = state.current_source_file
        && !src.is_empty()
    {
        return src.clone();
    }
    if !state.arg0.is_empty() {
        let bytes = state.arg0.as_bytes();
        let base = bytes
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(bytes, |p| &bytes[p + 1..]);
        if !base.is_empty() {
            return SmallBytes::from_slice(base);
        }
        return state.arg0.clone();
    }
    SmallBytes::from("osh")
}

fn resolve_prompt_x(state: &ShellState) -> SmallBytes {
    if let Some(ref src) = state.current_source_file {
        return src.clone();
    }
    for frame in state.scopes.frames.iter().rev() {
        if let ScopeKind::Function { name, .. } = frame.kind
            && let Some(entry) = state.functions.get(name)
            && let Some(ref src) = entry.source_file
        {
            return src.clone();
        }
    }
    resolve_prompt_n(state)
}

pub(crate) fn resolve_uid_username(uid: u32) -> SmallBytes {
    let uid = uid.to_string();
    find_passwd_entry(|fields| fields[2] == uid.as_bytes() && !fields[0].is_empty())
        .map_or_else(|| SmallBytes::from(uid.clone()), |[name, _]| name)
}

/// Returns the home directory of the user `name`.
pub(crate) fn user_home(name: &[u8]) -> Option<SmallBytes> {
    find_passwd_entry(|fields| fields[0] == name).map(|[_, home]| home)
}

/// Returns the name and the home directory of the first user that `pred` accepts.
fn find_passwd_entry(pred: impl Fn(&[&[u8]]) -> bool) -> Option<[SmallBytes; 2]> {
    let passwd = std::fs::read("/etc/passwd").ok()?;
    passwd.split(|&b| b == b'\n').find_map(|line| {
        let fields: Vec<&[u8]> = line.split(|&b| b == b':').collect();
        (fields.len() >= 7 && pred(&fields))
            .then(|| [fields[0], fields[5]].map(SmallBytes::from_slice))
    })
}

fn resolve_prompt_user(state: &ShellState, world: &dyn OsWorld) -> SmallBytes {
    for key in [b"USERNAME".as_slice(), b"USER".as_slice()] {
        if let Some(sym) = state.interner.lookup(key)
            && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
            && let Some(ref val) = slot.value
        {
            let s = val.to_scalar_bytes(b' ');
            if !s.is_empty() {
                return s;
            }
        }
    }
    resolve_uid_username(world.euid())
}

fn resolve_prompt_host(state: &ShellState, world: &dyn OsWorld) -> SmallBytes {
    if let Some(sym) = state.interner.lookup(b"HOST")
        && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        let s = val.to_scalar_bytes(b' ');
        if !s.is_empty() {
            return s;
        }
    }
    world.hostname()
}

fn resolve_shlvl(state: &ShellState) -> i32 {
    state
        .interner
        .lookup(b"SHLVL")
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .and_then(|val| val.to_scalar_bytes(b' ').as_str().ok()?.parse::<i32>().ok())
        .unwrap_or(1)
}

fn resolve_cwd(state: &ShellState, world: &dyn OsWorld) -> SmallBytes {
    if let Ok(cwd) = world.getcwd() {
        return SmallBytes::from_slice(cwd.as_bytes());
    }
    state
        .interner
        .lookup(b"PWD")
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map_or_else(|| SmallBytes::from("/"), |v| v.to_scalar_bytes(b' '))
}

fn resolve_tilde_cwd(state: &ShellState, world: &dyn OsWorld) -> SmallBytes {
    let cwd = resolve_cwd(state, world);
    match abbreviate_dir(state, cwd.as_bytes()) {
        Some((name, rest)) => {
            let mut out = name.as_bytes().to_vec();
            out.extend_from_slice(rest);
            SmallBytes::from(out)
        }
        None => cwd,
    }
}

/// Splits `path` into `~name` for its longest named directory (or `~` for `$HOME`) and the rest.
pub(crate) fn abbreviate_dir<'a>(
    state: &ShellState,
    path: &'a [u8],
) -> Option<(SmallBytes, &'a [u8])> {
    // Check `hash -d` named directories (longest matching prefix wins).
    let mut best_named: Option<(&[u8], usize)> = None;
    for (name, dir) in &state.named_dirs {
        let db = dir.as_bytes();
        if db.is_empty() || db == b"/" {
            continue;
        }
        let matches = path == db
            || path
                .strip_prefix(db)
                .is_some_and(|rest| rest.starts_with(b"/"));
        if matches && best_named.is_none_or(|(_, len)| db.len() > len) {
            best_named = Some((name.as_bytes(), db.len()));
        }
    }
    if let Some((name, prefix_len)) = best_named {
        let mut out = Vec::with_capacity(1 + name.len());
        out.push(b'~');
        out.extend_from_slice(name);
        return Some((SmallBytes::from(out), &path[prefix_len..]));
    }
    if let Some(sym) = state.interner.lookup(b"HOME")
        && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        let home = val.to_scalar_bytes(b' ');
        let hb = home.as_bytes();
        if !hb.is_empty()
            && hb != b"/"
            && let Some(rest) = path.strip_prefix(hb)
            && (rest.is_empty() || rest.starts_with(b"/"))
        {
            return Some((SmallBytes::from("~"), rest));
        }
    }
    None
}

fn append_host_components(host: &[u8], count: i32, out: &mut Vec<u8>) {
    let parts: Vec<&[u8]> = host.split(|&b| b == b'.').collect();
    if count == 0 || parts.is_empty() {
        out.extend_from_slice(host);
        return;
    }
    let slice = if count > 0 {
        let take = (count as usize).min(parts.len());
        &parts[..take]
    } else {
        let take = count.unsigned_abs() as usize;
        let start = parts.len().saturating_sub(take);
        &parts[start..]
    };
    for (idx, part) in slice.iter().enumerate() {
        if idx > 0 {
            out.push(b'.');
        }
        out.extend_from_slice(part);
    }
}

fn append_path_components(path: &[u8], count: Option<i32>, out: &mut Vec<u8>) {
    let Some(n) = count else {
        out.extend_from_slice(path);
        return;
    };
    if n == 0 || path == b"/" || path == b"~" {
        out.extend_from_slice(path);
        return;
    }
    let leading_slash = path.starts_with(b"/");
    let comps: Vec<&[u8]> = path
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .collect();
    if comps.is_empty() {
        out.extend_from_slice(path);
        return;
    }
    if n > 0 {
        let take = (n as usize).min(comps.len());
        let start = comps.len() - take;
        if leading_slash && start == 0 {
            out.push(b'/');
        }
        for (idx, comp) in comps[start..].iter().enumerate() {
            if idx > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(comp);
        }
    } else {
        let take = (n.unsigned_abs() as usize).min(comps.len());
        if leading_slash {
            out.push(b'/');
        }
        for (idx, comp) in comps[..take].iter().enumerate() {
            if idx > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(comp);
        }
    }
}
