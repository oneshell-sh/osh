//! Bash 5.3 canonical `declare -p` formatting (scalars, integers, sparse/dense arrays,
//! associative arrays, and namerefs).

use osh_core::{BashQuoter, SmallBytes, Symbol, split_subscript};
use osh_state::{CaseMap, ShellState, Value, VarFlags, VarSlot, bash_attribute_letters};

use crate::util::is_valid_ident;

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
            .core
            .scopes
            .declare_nameref_sub(sym, target, Some(sub), flags);
    } else {
        let target = state.intern(target_b);
        state.core.scopes.declare_nameref(sym, target, flags);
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
pub(super) fn format_bash_assignment(
    quoter: BashQuoter,
    name: &[u8],
    value: Option<&Value>,
    out: &mut Vec<u8>,
) {
    let Some(value) = value else { return };
    out.extend_from_slice(name);
    out.push(b'=');
    match value {
        Value::DenseArray(_) | Value::SparseArray(_) | Value::AssocArray(_) => {
            format_bash_declare_rhs(quoter, value, osh_state::ASSOC_HASH_BUCKETS, out);
        }
        Value::Scalar(_) | Value::Integer(_) | Value::Float(_) => {
            let text = value.to_scalar_bytes(b' ');
            let text = text.as_bytes();
            if !text.is_empty() {
                quoter.word(text, out);
            }
        }
    }
    out.push(b'\n');
}

/// Formats a Bash `declare -p` line for a `VarSlot` into `out`.
pub(super) fn format_bash_declare_p_slot(
    quoter: BashQuoter,
    name: &[u8],
    slot: &VarSlot,
    posix_cmd: Option<&str>,
    out: &mut Vec<u8>,
) {
    format_bash_declare_p_slot_buckets(
        quoter,
        name,
        slot,
        posix_cmd,
        osh_state::ASSOC_HASH_BUCKETS,
        out,
    );
}

/// Formats a Bash `declare -p` line for a `VarSlot` using an explicit initial assoc bucket count.
pub(super) fn format_bash_declare_p_slot_buckets(
    quoter: BashQuoter,
    name: &[u8],
    slot: &VarSlot,
    posix_cmd: Option<&str>,
    initial_buckets: usize,
    out: &mut Vec<u8>,
) {
    let mut letters = bash_attribute_letters(slot);
    match posix_cmd {
        Some("readonly") => {
            letters.retain(|&b| b != b'r');
            out.extend_from_slice(b"readonly");
            if !letters.is_empty() {
                out.extend_from_slice(b" -");
                out.extend_from_slice(&letters);
            }
        }
        Some("export") => {
            letters.retain(|&b| b != b'x');
            out.extend_from_slice(b"export");
            if !letters.is_empty() {
                out.extend_from_slice(b" -");
                out.extend_from_slice(&letters);
            }
        }
        _ => {
            out.extend_from_slice(b"declare -");
            if letters.is_empty() {
                out.push(b'-');
            } else {
                out.extend_from_slice(&letters);
            }
        }
    }
    out.push(b' ');
    out.extend_from_slice(name);
    if let Some(ref val) = slot.value {
        out.push(b'=');
        format_bash_declare_rhs(quoter, val, initial_buckets, out);
    }
    out.push(b'\n');
}

/// Formats a Bash `declare -p` line for a `ScopeCell::Nameref` into `out`.
pub(super) fn format_bash_declare_p_nameref(
    state: &ShellState,
    name: &[u8],
    target: Option<Symbol>,
    subscript: Option<&SmallBytes>,
    flags: VarFlags,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(b"declare -");
    if flags.contains(VarFlags::INTEGER) {
        out.push(b'i');
    }
    out.push(b'n');
    for (flag, letter) in [
        (VarFlags::READONLY, b'r'),
        (VarFlags::TAGGED, b't'),
        (VarFlags::EXPORT, b'x'),
    ] {
        if flags.contains(flag) {
            out.push(letter);
        }
    }
    if let Some(map) = CaseMap::of(flags, osh_core::DialectId::Bash) {
        out.push(match map {
            CaseMap::Capital => b'c',
            CaseMap::Lower => b'l',
            CaseMap::Upper => b'u',
        });
    }
    out.push(b' ');
    out.extend_from_slice(name);
    if let Some(target) = target
        && let Some(target_bytes) = state.core.interner.try_resolve(target)
    {
        let mut full = target_bytes.to_vec();
        if let Some(sub) = subscript {
            full.push(b'[');
            full.extend_from_slice(sub.as_bytes());
            full.push(b']');
        }
        out.push(b'=');
        state.bash_quoter().double(&full, out);
    }
    out.push(b'\n');
}

fn format_bash_declare_rhs(
    quoter: BashQuoter,
    val: &Value,
    initial_buckets: usize,
    out: &mut Vec<u8>,
) {
    match val {
        Value::Scalar(s) => quoter.double(s.as_bytes(), out),
        Value::Integer(n) => quoter.double(n.to_string().as_bytes(), out),
        Value::Float(f) => quoter.double(format!("{f}").as_bytes(), out),
        Value::DenseArray(elems) => {
            out.push(b'(');
            for (idx, elem) in elems.iter().enumerate() {
                if idx > 0 {
                    out.push(b' ');
                }
                out.extend_from_slice(format!("[{idx}]=").as_bytes());
                quoter.double(elem.as_bytes(), out);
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
                quoter.double(elem.as_bytes(), out);
            }
            out.push(b')');
        }
        Value::AssocArray(map) => {
            out.push(b'(');
            for (k, v) in osh_state::bash_hash::sorted_assoc_entries_buckets(map, initial_buckets) {
                out.push(b'[');
                let key = k.as_bytes();
                if quoter.needs_quotes(key) || key == b"@" {
                    quoter.double(key, out);
                } else {
                    out.extend_from_slice(key);
                }
                out.extend_from_slice(b"]=");
                quoter.double(v.as_bytes(), out);
                out.push(b' ');
            }
            out.push(b')');
        }
    }
}
