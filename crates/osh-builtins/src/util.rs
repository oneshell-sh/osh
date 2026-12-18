//! Shared byte, I/O, signal, escaping, and PATH helpers for `osh-builtins`.

use osh_core::{DialectId, Fd, NulFreeBytes, Signal, SmallBytes};
use osh_state::ShellState;
use osh_sys::{OsWorld, SysError};

/// POSIX `EBADF` errno value (Bad file descriptor).
pub(crate) const ERRNO_EBADF: i32 = 9;
/// POSIX `EPIPE` errno value (Broken pipe).
pub(crate) const ERRNO_EPIPE: i32 = 32;

/// Writes every byte in `buf` to `fd`, retrying on `EINTR`.
pub(crate) fn write_all_fd<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    mut buf: &[u8],
) -> Result<(), SysError> {
    while !buf.is_empty() {
        match world.write_fd(fd, buf) {
            Ok(0) => return Err(SysError::new(32, "write_fd")),
            Ok(n) => buf = &buf[n..],
            Err(err) if err.is_interrupted() => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn builtin_diag_prefix(state: &ShellState, builtin: Option<&str>) -> Vec<u8> {
    if state.policy.dialect == DialectId::Zsh {
        for frame in state.eval_context.iter().rev() {
            match frame.as_bytes() {
                b"shfunc" | b"file" => return state.zsh_diag_prefix(builtin),
                b"eval" if state.hot_opt(osh_state::HotOptions::EVAL_LINENO) => {
                    return state.zsh_diag_prefix(builtin);
                }
                b"cmdarg" => {
                    let label: &[u8] = state
                        .current_source_file
                        .as_ref()
                        .filter(|s| !s.is_empty())
                        .map_or(b"zsh".as_slice(), SmallBytes::as_bytes);
                    let mut buf =
                        Vec::with_capacity(label.len() + builtin.map_or(16, |b| b.len() + 20));
                    buf.extend_from_slice(label);
                    buf.push(b':');
                    if let Some(b) = builtin {
                        buf.extend_from_slice(b.as_bytes());
                        buf.push(b':');
                    }
                    buf.extend_from_slice(state.current_lineno.max(1).to_string().as_bytes());
                    buf.extend_from_slice(b": ");
                    return buf;
                }
                b"toplevel" => {
                    if let Some(src) = state.current_source_file.as_ref().filter(|s| !s.is_empty())
                    {
                        let mut buf =
                            Vec::with_capacity(src.len() + builtin.map_or(16, |b| b.len() + 20));
                        buf.extend_from_slice(src.as_bytes());
                        buf.push(b':');
                        if let Some(b) = builtin {
                            buf.extend_from_slice(b.as_bytes());
                            buf.push(b':');
                        }
                        buf.extend_from_slice(state.current_lineno.max(1).to_string().as_bytes());
                        buf.extend_from_slice(b": ");
                        return buf;
                    }
                    let mut buf = Vec::with_capacity(builtin.map_or(8, |b| b.len() + 4));
                    if let Some(b) = builtin {
                        buf.extend_from_slice(b.as_bytes());
                    } else {
                        buf.extend_from_slice(b"zsh");
                    }
                    buf.extend_from_slice(b": ");
                    return buf;
                }
                _ => {}
            }
        }
    }
    state.zsh_diag_prefix(builtin)
}

/// Writes a shell-level diagnostic line without a builtin prefix, matching Zsh `zerr`.
pub(crate) fn write_shell_stderr<W: OsWorld>(state: &ShellState, world: &mut W, msg: &str) {
    let mut buf = builtin_diag_prefix(state, None);
    buf.reserve(msg.len() + 1);
    buf.extend_from_slice(msg.as_bytes());
    buf.push(b'\n');
    let _ = write_all_fd(world, Fd::STDERR, &buf);
}

/// Writes a builtin diagnostic line with the active Zsh context prefix, matching Zsh `zerrnam`.
pub(crate) fn write_builtin_stderr<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd: &str,
    msg: &str,
) {
    let mut buf = builtin_diag_prefix(state, Some(cmd));
    buf.reserve(msg.len() + 1);
    buf.extend_from_slice(msg.as_bytes());
    buf.push(b'\n');
    let _ = write_all_fd(world, Fd::STDERR, &buf);
}

/// Formats a POSIX `errno` in Zsh's lowercase `strerror` style (e.g. `no such file or directory`).
#[must_use]
pub(crate) fn zsh_errno_msg(errno: i32) -> String {
    match errno {
        2 => "no such file or directory".to_owned(),
        9 => "bad file descriptor".to_owned(),
        13 => "permission denied".to_owned(),
        20 => "not a directory".to_owned(),
        36 => "file name too long".to_owned(),
        40 => "too many levels of symbolic links".to_owned(),
        other => {
            let raw = std::io::Error::from_raw_os_error(other).to_string();
            let trimmed = raw
                .rsplit_once(" (os error ")
                .map_or(raw.as_str(), |(head, _)| head);
            let mut chars = trimmed.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_lowercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

/// Returns `true` when `MULTIBYTE` is enabled and the effective locale (`LC_ALL` > `LC_CTYPE` >
/// `LANG`) is UTF-8 rather than `C`/`POSIX`.
#[must_use]
pub(crate) fn is_utf8_locale(state: &ShellState) -> bool {
    if !state.hot_opt(osh_state::HotOptions::MULTIBYTE) {
        return false;
    }
    for var in [b"LC_ALL".as_slice(), b"LC_CTYPE", b"LANG"] {
        if let Some(val) = get_var_scalar(state, var)
            && !val.is_empty()
        {
            let lower = String::from_utf8_lossy(val.as_bytes()).to_ascii_lowercase();
            if lower == "c" || lower == "posix" {
                return false;
            }
            return lower.contains("utf-8") || lower.contains("utf8");
        }
    }
    true
}

/// Returns `true` when `bytes` is a valid ASCII shell identifier (`[A-Za-z_][A-Za-z0-9_]*`).
#[must_use]
pub(crate) fn is_valid_ident(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Parses a signed decimal or prefixed (`0x`, `0`, `base#num`) integer from bytes.
#[must_use]
pub(crate) fn parse_int_arg(bytes: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let (neg, rest) = if let Some(r) = text.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = text.strip_prefix('+') {
        (false, r)
    } else {
        (false, text)
    };
    let mag = if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()?
    } else if let Some((base_s, digits)) = rest.split_once('#') {
        let base: u32 = base_s.parse().ok()?;
        if !(2..=36).contains(&base) {
            return None;
        }
        u64::from_str_radix(digits, base).ok()?
    } else if rest.len() > 1
        && rest.starts_with('0')
        && rest.bytes().all(|b| (b'0'..=b'7').contains(&b))
    {
        u64::from_str_radix(&rest[1..], 8).ok()?
    } else {
        rest.parse::<u64>().ok()?
    };
    let val = if neg {
        (mag as i64).wrapping_neg()
    } else {
        mag as i64
    };
    Some(val)
}

/// Decodes Zsh/POSIX backslash escapes into `out`.
///
/// Returns `true` if `\c` was encountered (meaning all further output must stop).
pub(crate) fn unescape_bytes(
    input: &[u8],
    out: &mut Vec<u8>,
    allow_bare_octal: bool,
    strip_unknown_bs: bool,
) -> bool {
    let mut i = 0;
    while i < input.len() {
        if input[i] != b'\\' || i + 1 >= input.len() {
            out.push(input[i]);
            i += 1;
            continue;
        }
        i += 1;
        match input[i] {
            b'c' => return true,
            b'a' | b'b' | b'e' | b'E' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\' => {
                out.push(match input[i] {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b'e' | b'E' => 0x1b,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    _ => b'\\',
                });
                i += 1;
            }
            b'\'' | b'"' if allow_bare_octal => {
                out.push(input[i]);
                i += 1;
            }
            b'0' | b'1'..=b'7' if input[i] == b'0' || allow_bare_octal => {
                if input[i] == b'0' {
                    i += 1;
                }
                let mut val = 0u32;
                let mut digits = 0;
                while i < input.len() && digits < 3 && (b'0'..=b'7').contains(&input[i]) {
                    val = (val << 3) | u32::from(input[i] - b'0');
                    i += 1;
                    digits += 1;
                }
                out.push((val & 0xff) as u8);
            }
            b'x' | b'u' | b'U' => {
                let esc = input[i];
                let max_digits = match esc {
                    b'x' => 2,
                    b'u' => 4,
                    _ => 8,
                };
                i += 1;
                let (val, digits) = scan_hex_digits(input, &mut i, max_digits);
                if digits == 0 {
                    out.extend_from_slice(&[b'\\', esc]);
                } else if esc == b'x' {
                    out.push((val & 0xff) as u8);
                } else if let Some(ch) = char::from_u32(val) {
                    let mut enc = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                } else {
                    out.extend_from_slice(&[b'\\', esc]);
                }
            }
            other => {
                if !strip_unknown_bs {
                    out.push(b'\\');
                }
                out.push(other);
                i += 1;
            }
        }
    }
    false
}

fn scan_hex_digits(input: &[u8], i: &mut usize, max_digits: usize) -> (u32, usize) {
    let (mut val, mut digits) = (0u32, 0usize);
    while *i < input.len() && digits < max_digits {
        let Some(d) = (input[*i] as char).to_digit(16) else {
            break;
        };
        val = (val << 4) | d;
        *i += 1;
        digits += 1;
    }
    (val, digits)
}

/// Shell-quotes `bytes` using Zsh backslash-quoting style (matches `printf '%q'`).
#[must_use]
pub(crate) fn shell_quote_zsh(bytes: &[u8]) -> Vec<u8> {
    if bytes.is_empty() {
        return b"''".to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len() + 8);
    for &b in bytes {
        match b {
            b'a'..=b'z'
            | b'A'..=b'Z'
            | b'0'..=b'9'
            | b'_'
            | b'-'
            | b'.'
            | b'/'
            | b'+'
            | b','
            | b':'
            | b'@'
            | b'%' => out.push(b),
            b'\n' => out.extend_from_slice(b"$'\\n'"),
            b'\t' => out.extend_from_slice(b"$'\\t'"),
            b'\r' => out.extend_from_slice(b"$'\\r'"),
            0..=0x1f | 0x7f => {
                out.extend_from_slice(format!("$'\\x{b:02x}'").as_bytes());
            }
            _ => {
                out.push(b'\\');
                out.push(b);
            }
        }
    }
    out
}

/// Single-quotes `bytes` for re-executable output (`alias`, `trap`, `typeset -p`).
#[must_use]
pub(crate) fn single_quote_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    out.push(b'\'');
    for &b in bytes {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

/// Minimal Zsh readable quoting (matches `(q+)`, `zstyle -L`, and `typeset -p`).
#[must_use]
pub(crate) fn quote_zsh_minimal(bytes: &[u8]) -> Vec<u8> {
    if bytes.is_empty() {
        return b"''".to_vec();
    }
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
        let mut out = Vec::with_capacity(bytes.len() + 6);
        out.extend_from_slice(b"$'");
        for &b in bytes {
            match b {
                0x07 => out.extend_from_slice(b"\\a"),
                0x08 => out.extend_from_slice(b"\\b"),
                0x1b => out.extend_from_slice(b"\\e"),
                0x0c => out.extend_from_slice(b"\\f"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x0b => out.extend_from_slice(b"\\v"),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\'' => out.extend_from_slice(b"\\'"),
                0 => out.extend_from_slice(b"\\C-@"),
                1..=0x1f | 0x7f => out.extend_from_slice(format!("\\x{b:02x}").as_bytes()),
                _ => out.push(b),
            }
        }
        out.push(b'\'');
        return out;
    }
    let all_safe = bytes.iter().all(|&b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b',' | b'+' | b'%'
            )
    });
    if bytes == b"'" {
        return b"\\'".to_vec();
    }
    if all_safe {
        bytes.to_vec()
    } else {
        single_quote_bytes(bytes)
    }
}

/// Looks up a scalar variable in `state` by ASCII name.
#[must_use]
pub(crate) fn get_var_scalar(state: &ShellState, name: &[u8]) -> Option<SmallBytes> {
    let sym = state.interner.lookup(name)?;
    let slot = state.scopes.get(sym, state.policy.scope_mode)?;
    slot.value.as_ref().map(|v| v.to_scalar_bytes(b':'))
}

fn scan_path_execs<W: OsWorld>(
    state: &ShellState,
    world: &W,
    cmd: &[u8],
    path_override: Option<&[u8]>,
    stop_first: bool,
) -> Vec<NulFreeBytes> {
    let mut out = Vec::new();
    if cmd.is_empty() || cmd.contains(&0) {
        return out;
    }
    if cmd.contains(&b'/') {
        if let Ok(nfb) = NulFreeBytes::new(cmd)
            && world
                .stat(&nfb)
                .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
        {
            out.push(nfb);
        }
        return out;
    }
    let path_owned;
    let path_bytes = match path_override {
        Some(p) => p,
        None => {
            path_owned = get_var_scalar(state, b"path")
                .or_else(|| get_var_scalar(state, b"PATH"))
                .unwrap_or_else(|| SmallBytes::from("/usr/local/bin:/usr/bin:/bin"));
            path_owned.as_bytes()
        }
    };
    for dir in path_bytes.split(|&b| b == b':') {
        let mut cand = Vec::with_capacity(dir.len() + 1 + cmd.len());
        cand.extend_from_slice(if dir.is_empty() { b"." } else { dir });
        if !cand.ends_with(b"/") {
            cand.push(b'/');
        }
        cand.extend_from_slice(cmd);
        if let Ok(nfb) = NulFreeBytes::new(cand)
            && world
                .stat(&nfb)
                .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
            && (stop_first || !out.contains(&nfb))
        {
            out.push(nfb);
            if stop_first {
                break;
            }
        }
    }
    out
}

/// Resolves an external executable on `path_override` or `$PATH`.
pub(crate) fn resolve_path_exec<W: OsWorld>(
    state: &ShellState,
    world: &W,
    cmd: &[u8],
    path_override: Option<&[u8]>,
) -> Option<NulFreeBytes> {
    scan_path_execs(state, world, cmd, path_override, true)
        .into_iter()
        .next()
}

/// Resolves every matching executable on `$PATH` (for `whence -a`).
pub(crate) fn resolve_all_path_execs<W: OsWorld>(
    state: &ShellState,
    world: &W,
    cmd: &[u8],
) -> Vec<NulFreeBytes> {
    scan_path_execs(state, world, cmd, None, false)
}

/// Static Linux POSIX signal table `(number, short_name)`.
#[rustfmt::skip]
pub(crate) const SIGNALS: &[(i32, &str)] = &[
    (1, "HUP"), (2, "INT"), (3, "QUIT"), (4, "ILL"), (5, "TRAP"), (6, "ABRT"),
    (7, "BUS"), (8, "FPE"), (9, "KILL"), (10, "USR1"), (11, "SEGV"), (12, "USR2"),
    (13, "PIPE"), (14, "ALRM"), (15, "TERM"), (17, "CHLD"), (18, "CONT"), (19, "STOP"),
    (20, "TSTP"), (21, "TTIN"), (22, "TTOU"), (23, "URG"), (24, "XCPU"), (25, "XFSZ"),
    (26, "VTALRM"), (27, "PROF"), (28, "WINCH"), (29, "IO"), (30, "PWR"), (31, "SYS"),
];

/// Parses a POSIX signal specification (number or name with optional `SIG` prefix).
#[must_use]
pub(crate) fn parse_signal(spec: &str) -> Option<Signal> {
    if let Ok(num) = spec.parse::<i32>() {
        return (0..=63).contains(&num).then_some(Signal(num));
    }
    let upper = spec.to_ascii_uppercase();
    let stripped = upper.strip_prefix("SIG").unwrap_or(&upper);
    if stripped == "IOT" {
        return Some(Signal(6));
    }
    if stripped == "CLD" {
        return Some(Signal(17));
    }
    SIGNALS
        .iter()
        .find(|(_, name)| *name == stripped)
        .map(|&(num, _)| Signal(num))
}

/// Returns the short canonical signal name (`INT`, `TERM`, ...) for `sig`.
#[must_use]
pub(crate) fn signal_name(sig: Signal) -> Option<&'static str> {
    SIGNALS
        .iter()
        .find(|&&(num, _)| num == sig.0)
        .map(|&(_, name)| name)
}

/// Evaluates `raw` as a Zsh integer or arithmetic expression (e.g., `return ret`, `shift OPTIND-1`).
pub(crate) fn eval_arith_int_arg<W: OsWorld>(
    raw: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn osh_vm::EvalHost<W>,
) -> Result<Option<i64>, osh_vm::VmError> {
    if let Some(n) = parse_int_arg(raw) {
        return Ok(Some(n));
    }
    if !matches!(
        state.policy.dialect,
        osh_core::DialectId::Zsh | osh_core::DialectId::Bash
    ) {
        return Ok(None);
    }
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(Some(0));
    }
    let tmp_sym = state.intern(b"__osh_arith_arg__");
    let prev = state
        .scopes
        .get(tmp_sym, state.policy.scope_mode)
        .and_then(|s| s.value.clone());
    let mut snippet = Vec::with_capacity(raw.len() + 28);
    snippet.extend_from_slice(b"(( __osh_arith_arg__ = (");
    snippet.extend_from_slice(raw);
    snippet.extend_from_slice(b") ))");
    let dialect = state.policy.dialect;
    let res = host.eval_bytes(state, world, dialect, &snippet);
    let val = state
        .scopes
        .get(tmp_sym, state.policy.scope_mode)
        .and_then(|s| s.value.as_ref())
        .and_then(|v| parse_int_arg(v.to_scalar_bytes(b' ').as_bytes()));
    let policy = state.policy.clone();
    match prev {
        Some(old) => {
            let _ = state
                .scopes
                .set_var(tmp_sym, old, osh_hir::AssignScope::Default, &policy);
        }
        None => {
            let _ = state.scopes.unset_var(tmp_sym, policy.scope_mode);
        }
    }
    if res.is_ok() { Ok(val) } else { Ok(None) }
}

/// Parses an optional Zsh arithmetic shift count (`shift 2`, `shift OPTIND-1`, `shift n`).
/// Returns `Ok(None)` when `raw` names an existing dense array (e.g., `shift _i_line`).
pub(crate) fn eval_shift_count<W: OsWorld>(
    raw: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn osh_vm::EvalHost<W>,
) -> Result<Option<i64>, osh_vm::VmError> {
    if let Some(n) = parse_int_arg(raw) {
        return Ok(Some(n));
    }
    if is_valid_ident(raw)
        && let Some(sym) = state.interner.lookup(raw)
        && state
            .scopes
            .get(sym, state.policy.scope_mode)
            .is_some_and(|s| matches!(s.value, Some(osh_state::Value::DenseArray(_))))
    {
        return Ok(None);
    }
    eval_arith_int_arg(raw, state, world, host)
}
