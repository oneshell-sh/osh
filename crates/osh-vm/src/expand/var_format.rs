//! Zsh variable read-time formatting (`-u`, `-l`, `-L n`, `-R n`, `-Z n`, integer/float flags).

use osh_core::SmallBytes;
use osh_state::{Value, VarFlags};

use crate::expand::zsh_flags::ParamVal;

/// Variable flags that alter read-time value representation (case, justification, numeric format).
pub(crate) const FORMAT_FLAGS: VarFlags = VarFlags::INTEGER
    .union(VarFlags::FLOAT)
    .union(VarFlags::LOWERCASE)
    .union(VarFlags::UPPERCASE)
    .union(VarFlags::LEFT_JUSTIFY)
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL);

/// Formats a borrowed [`Value`] into a [`ParamVal`] without cloning `VarSlot` or rebuilding
/// an intermediate `FxHashMap` for associative arrays.
#[must_use]
pub(crate) fn format_borrowed_slot_value(
    val: &Value,
    flags: VarFlags,
    justify_width: u16,
    c_bases: bool,
    octal_zeroes: bool,
) -> ParamVal {
    if !flags.intersects(FORMAT_FLAGS) {
        return match val {
            Value::Scalar(s) => ParamVal::Scalar(s.clone()),
            Value::DenseArray(v) => ParamVal::Array(v.clone()),
            Value::AssocArray(m) => {
                ParamVal::Assoc(m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            }
            Value::SparseArray(m) => ParamVal::Array(m.values().cloned().collect()),
            Value::Integer(n) => format_slot_value(
                Value::Integer(*n),
                flags,
                justify_width,
                c_bases,
                octal_zeroes,
            ),
            Value::Float(f) => format_slot_value(
                Value::Float(*f),
                flags,
                justify_width,
                c_bases,
                octal_zeroes,
            ),
        };
    }
    match val {
        Value::Scalar(s) => {
            let cased = apply_case_bytes(s.clone(), flags);
            ParamVal::Scalar(apply_justify(cased, flags, justify_width, NumKind::Scalar))
        }
        Value::Integer(n) => format_slot_value(
            Value::Integer(*n),
            flags,
            justify_width,
            c_bases,
            octal_zeroes,
        ),
        Value::Float(f) => format_slot_value(
            Value::Float(*f),
            flags,
            justify_width,
            c_bases,
            octal_zeroes,
        ),
        Value::DenseArray(v) => ParamVal::Array(
            v.iter()
                .map(|s| apply_case_bytes(s.clone(), flags))
                .collect(),
        ),
        Value::SparseArray(m) => ParamVal::Array(
            m.values()
                .map(|s| apply_case_bytes(s.clone(), flags))
                .collect(),
        ),
        Value::AssocArray(m) => {
            let mut pairs: Vec<(SmallBytes, SmallBytes)> = m
                .iter()
                .map(|(k, v)| (k.clone(), apply_case_bytes(v.clone(), flags)))
                .collect();
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            ParamVal::Assoc(pairs)
        }
    }
}

/// Converts a stored variable [`Value`] into an expanded [`ParamVal`], applying
/// integer/float formatting, `-u`/`-l` case conversion, and `-L`/`-R`/`-Z` justification.
#[must_use]
pub(crate) fn format_slot_value(
    val: Value,
    flags: VarFlags,
    justify_width: u16,
    c_bases: bool,
    octal_zeroes: bool,
) -> ParamVal {
    match val {
        Value::Scalar(s) => {
            let cased = apply_case_bytes(s, flags);
            let justified = apply_justify(cased, flags, justify_width, NumKind::Scalar);
            ParamVal::Scalar(justified)
        }
        Value::Integer(n) => {
            let formatted = crate::arith::mathfunc::format_var_int(n, flags, c_bases, octal_zeroes);
            let cased = apply_case_bytes(formatted, flags);
            let justified = apply_justify(cased, flags, justify_width, NumKind::Integer);
            ParamVal::Scalar(justified)
        }
        Value::Float(f) => {
            let formatted = crate::arith::mathfunc::format_var_float(f, flags);
            let cased = apply_case_bytes(formatted, flags);
            let justified = apply_justify(cased, flags, justify_width, NumKind::Float);
            ParamVal::Scalar(justified)
        }
        Value::DenseArray(v) => {
            let mapped = v.into_iter().map(|s| apply_case_bytes(s, flags)).collect();
            ParamVal::Array(mapped)
        }
        Value::SparseArray(m) => {
            let mapped = (*m)
                .into_values()
                .map(|s| apply_case_bytes(s, flags))
                .collect();
            ParamVal::Array(mapped)
        }
        Value::AssocArray(m) => {
            let mut pairs: Vec<(SmallBytes, SmallBytes)> = (*m)
                .into_iter()
                .map(|(k, v)| (k, apply_case_bytes(v, flags)))
                .collect();
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            ParamVal::Assoc(pairs)
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum NumKind {
    Scalar,
    Integer,
    Float,
}

fn apply_case_bytes(input: SmallBytes, flags: VarFlags) -> SmallBytes {
    let to_lower = flags.contains(VarFlags::LOWERCASE);
    let to_upper = !to_lower && flags.contains(VarFlags::UPPERCASE);
    if !to_lower && !to_upper {
        return input;
    }
    if let Ok(s) = input.as_str() {
        let converted = if to_lower {
            s.to_lowercase()
        } else {
            s.to_uppercase()
        };
        SmallBytes::from(converted)
    } else {
        let mut bytes = input.as_bytes().to_vec();
        if to_lower {
            bytes.make_ascii_lowercase();
        } else {
            bytes.make_ascii_uppercase();
        }
        SmallBytes::from(bytes)
    }
}

fn apply_justify(input: SmallBytes, flags: VarFlags, width: u16, kind: NumKind) -> SmallBytes {
    let left = flags.contains(VarFlags::LEFT_JUSTIFY);
    let right = flags.contains(VarFlags::RIGHT_JUSTIFY);
    let zero = flags.contains(VarFlags::ZERO_FILL);
    if !left && !right && !zero {
        return input;
    }
    let w = usize::from(width);
    let raw = input.as_bytes();

    if left {
        // Strip leading spaces/tabs; if `-Z` is also set, strip leading '0's before digits.
        let mut start = 0usize;
        while start < raw.len() && matches!(raw[start], b' ' | b'\t') {
            start += 1;
        }
        let mut trimmed = &raw[start..];
        if zero && trimmed.starts_with(b"0") {
            let mut z = 0usize;
            while z + 1 < trimmed.len() && trimmed[z] == b'0' && trimmed[z + 1].is_ascii_digit() {
                z += 1;
            }
            trimmed = &trimmed[z..];
        }
        if w == 0 {
            return SmallBytes::from_slice(trimmed);
        }
        if trimmed.len() >= w {
            return SmallBytes::from_slice(&trimmed[..w]);
        }
        let mut out = Vec::with_capacity(w);
        out.extend_from_slice(trimmed);
        out.resize(w, b' ');
        return SmallBytes::from(out);
    }

    if w == 0 {
        return input;
    }

    if zero {
        match kind {
            NumKind::Integer => {
                if raw.len() >= w {
                    return SmallBytes::from_slice(&raw[raw.len() - w..]);
                }
                let prefix_len = integer_zero_prefix_len(raw);
                let mut out = Vec::with_capacity(w);
                out.extend_from_slice(&raw[..prefix_len]);
                out.resize(prefix_len + (w - raw.len()), b'0');
                out.extend_from_slice(&raw[prefix_len..]);
                return SmallBytes::from(out);
            }
            NumKind::Float => {
                if raw.len() >= w {
                    return SmallBytes::from_slice(&raw[raw.len() - w..]);
                }
                let prefix_len = usize::from(raw.starts_with(b"-") || raw.starts_with(b"+"));
                let mut out = Vec::with_capacity(w);
                out.extend_from_slice(&raw[..prefix_len]);
                out.resize(prefix_len + (w - raw.len()), b'0');
                out.extend_from_slice(&raw[prefix_len..]);
                return SmallBytes::from(out);
            }
            NumKind::Scalar => {
                if raw.len() >= w {
                    return SmallBytes::from_slice(&raw[raw.len() - w..]);
                }
                let first_non_ws = raw
                    .iter()
                    .position(|&b| !matches!(b, b' ' | b'\t'))
                    .unwrap_or(raw.len());
                if raw.get(first_non_ws).is_some_and(u8::is_ascii_digit) {
                    let mut out = Vec::with_capacity(w);
                    out.extend_from_slice(&raw[..first_non_ws]);
                    out.resize(first_non_ws + (w - raw.len()), b'0');
                    out.extend_from_slice(&raw[first_non_ws..]);
                    return SmallBytes::from(out);
                }
                let mut out = Vec::with_capacity(w);
                out.resize(w - raw.len(), b' ');
                out.extend_from_slice(raw);
                return SmallBytes::from(out);
            }
        }
    }

    // `-R n`: right-justify with spaces (keep rightmost `w` bytes on overflow).
    if raw.len() >= w {
        return SmallBytes::from_slice(&raw[raw.len() - w..]);
    }
    let mut out = Vec::with_capacity(w);
    out.resize(w - raw.len(), b' ');
    out.extend_from_slice(raw);
    SmallBytes::from(out)
}

fn integer_zero_prefix_len(raw: &[u8]) -> usize {
    let mut i = usize::from(raw.starts_with(b"-") || raw.starts_with(b"+"));
    let rest = &raw[i..];
    if rest.starts_with(b"0x") || rest.starts_with(b"0X") {
        i += 2;
    } else if let Some(hash) = rest.iter().position(|&b| b == b'#')
        && rest[..hash].iter().all(u8::is_ascii_digit)
    {
        i += hash + 1;
    }
    i
}
