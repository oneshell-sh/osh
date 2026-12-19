//! Bash 5.3 canonical `declare -p` formatting (scalars, integers, sparse/dense arrays,
//! associative arrays, and namerefs).

use osh_core::{SmallBytes, Symbol, split_subscript};
use osh_state::{ShellState, Value, VarFlags, VarSlot};

use crate::util::{is_valid_ident, single_quote_bytes};

/// Declares a plain or subscripted nameref (`declare -n r=x` or `declare -n r='a[1]'`).
pub(super) fn declare_nameref_arg(
    state: &mut ShellState,
    sym: Symbol,
    target_b: &[u8],
    flags: VarFlags,
) {
    if let Some((name, subscript)) = split_subscript(target_b)
        && is_valid_ident(name)
    {
        let target = state.intern(name);
        let sub = SmallBytes::from_slice(subscript);
        state
            .scopes
            .declare_nameref_sub(sym, target, Some(sub), flags);
    } else {
        let target = state.intern(target_b);
        state.scopes.declare_nameref(sym, target, flags);
    }
}

pub(super) fn is_indexed_slot(slot: &VarSlot) -> bool {
    match slot.value {
        Some(Value::DenseArray(_) | Value::SparseArray(_)) => true,
        Some(_) => false,
        None => slot.flags.contains(VarFlags::ARRAY),
    }
}

pub(super) fn is_assoc_slot(slot: &VarSlot) -> bool {
    match slot.value {
        Some(Value::AssocArray(_)) => true,
        Some(_) => false,
        None => slot.flags.contains(VarFlags::ASSOC),
    }
}

/// Formats `name=value` as Bash's `set` does. A variable without a value is left out.
pub(super) fn format_bash_assignment(name: &[u8], value: Option<&Value>, out: &mut Vec<u8>) {
    let Some(value) = value else { return };
    out.extend_from_slice(name);
    out.push(b'=');
    match value {
        Value::DenseArray(_) | Value::SparseArray(_) | Value::AssocArray(_) => {
            format_bash_declare_rhs(value, out);
        }
        Value::Scalar(_) | Value::Integer(_) | Value::Float(_) => {
            let text = value.to_scalar_bytes(b' ');
            let text = text.as_bytes();
            if has_control_chars(text) {
                push_ansi_c_quoted(text, out);
            } else if contains_shell_metas(text) {
                out.extend_from_slice(&single_quote_bytes(text));
            } else {
                out.extend_from_slice(text);
            }
        }
    }
    out.push(b'\n');
}

/// Formats a Bash `declare -p` line for a `VarSlot` into `out`.
pub(super) fn format_bash_declare_p_slot(name: &[u8], slot: &VarSlot, out: &mut Vec<u8>) {
    let mut flag_str = Vec::new();
    if is_indexed_slot(slot) {
        flag_str.push(b'a');
    } else if is_assoc_slot(slot) {
        flag_str.push(b'A');
    }
    if slot.flags.contains(VarFlags::INTEGER) {
        flag_str.push(b'i');
    }
    if slot.flags.contains(VarFlags::LOWERCASE) {
        flag_str.push(b'l');
    }
    if slot.flags.contains(VarFlags::READONLY) {
        flag_str.push(b'r');
    }
    if slot.flags.contains(VarFlags::TAGGED) {
        flag_str.push(b't');
    }
    if slot.flags.contains(VarFlags::UPPERCASE) {
        flag_str.push(b'u');
    }
    if slot.flags.contains(VarFlags::EXPORT) {
        flag_str.push(b'x');
    }

    out.extend_from_slice(b"declare -");
    if flag_str.is_empty() {
        out.push(b'-');
    } else {
        out.extend_from_slice(&flag_str);
    }
    out.push(b' ');
    out.extend_from_slice(name);
    if let Some(ref val) = slot.value {
        out.push(b'=');
        format_bash_declare_rhs(val, out);
    }
    out.push(b'\n');
}

/// Formats a Bash `declare -p` line for a `ScopeCell::Nameref` into `out`.
pub(super) fn format_bash_declare_p_nameref(
    state: &ShellState,
    name: &[u8],
    target: Symbol,
    subscript: Option<&SmallBytes>,
    flags: VarFlags,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(b"declare -n");
    if flags.contains(VarFlags::READONLY) {
        out.push(b'r');
    }
    if flags.contains(VarFlags::EXPORT) {
        out.push(b'x');
    }
    out.push(b' ');
    out.extend_from_slice(name);
    if let Some(target_bytes) = state.interner.try_resolve(target) {
        let mut full = target_bytes.to_vec();
        if let Some(sub) = subscript {
            full.push(b'[');
            full.extend_from_slice(sub.as_bytes());
            full.push(b']');
        }
        out.push(b'=');
        push_bash_dquoted(&full, out);
    }
    out.push(b'\n');
}

fn format_bash_declare_rhs(val: &Value, out: &mut Vec<u8>) {
    match val {
        Value::Scalar(s) => push_bash_dquoted(s.as_bytes(), out),
        Value::Integer(n) => push_bash_dquoted(n.to_string().as_bytes(), out),
        Value::Float(f) => push_bash_dquoted(format!("{f}").as_bytes(), out),
        Value::DenseArray(elems) => {
            out.push(b'(');
            for (idx, elem) in elems.iter().enumerate() {
                if idx > 0 {
                    out.push(b' ');
                }
                out.extend_from_slice(format!("[{idx}]=").as_bytes());
                push_bash_dquoted(elem.as_bytes(), out);
            }
            out.push(b')');
        }
        Value::SparseArray(map) => {
            out.push(b'(');
            for (pos, (&idx, elem)) in map.iter().enumerate() {
                if pos > 0 {
                    out.push(b' ');
                }
                out.extend_from_slice(format!("[{idx}]=").as_bytes());
                push_bash_dquoted(elem.as_bytes(), out);
            }
            out.push(b')');
        }
        Value::AssocArray(map) => {
            out.push(b'(');
            let mut pairs: Vec<(&SmallBytes, &SmallBytes)> = map.iter().collect();
            pairs.sort_unstable_by_key(|(k, _)| *k);
            for (k, v) in pairs {
                out.push(b'[');
                let key = k.as_bytes();
                if contains_shell_metas(key) || has_control_chars(key) || key == b"@" {
                    push_bash_dquoted(key, out);
                } else {
                    out.extend_from_slice(key);
                }
                out.extend_from_slice(b"]=");
                push_bash_dquoted(v.as_bytes(), out);
                out.push(b' ');
            }
            out.push(b')');
        }
    }
}

fn push_bash_dquoted(bytes: &[u8], out: &mut Vec<u8>) {
    if has_control_chars(bytes) {
        push_ansi_c_quoted(bytes, out);
        return;
    }
    out.push(b'"');
    for &b in bytes {
        if matches!(b, b'\\' | b'"' | b'$' | b'`') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'"');
}

fn has_control_chars(bytes: &[u8]) -> bool {
    bytes.iter().any(u8::is_ascii_control)
}

/// Whether Bash quotes `bytes` when it writes them as a word.
fn contains_shell_metas(bytes: &[u8]) -> bool {
    bytes.iter().enumerate().any(|(i, byte)| match byte {
        b' ' | b'\t' | b'\n' | b'\'' | b'"' | b'\\' | b'|' | b'&' | b';' | b'(' | b')' | b'<'
        | b'>' | b'!' | b'{' | b'}' | b'*' | b'[' | b'?' | b']' | b'^' | b'$' | b'`' => true,
        b'~' => i == 0 || matches!(bytes[i - 1], b'=' | b':'),
        b'#' => i == 0,
        _ => false,
    })
}

fn push_ansi_c_quoted(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(b"$'");
    for &b in bytes {
        match b {
            0x07 => out.extend_from_slice(b"\\a"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x1b => out.extend_from_slice(b"\\E"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x0b => out.extend_from_slice(b"\\v"),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\'' => out.extend_from_slice(b"\\'"),
            0..=0x1f | 0x7f => out.extend_from_slice(format!("\\x{b:02x}").as_bytes()),
            _ => out.push(b),
        }
    }
    out.push(b'\'');
}
