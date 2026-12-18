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

#[derive(Copy, Clone, Eq, PartialEq)]
enum NumKind {
    Scalar,
    Integer,
    Float,
}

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
    let has_fmt = flags.intersects(FORMAT_FLAGS);
    match val {
        Value::Scalar(s) => {
            if !has_fmt {
                return ParamVal::Scalar(s.clone());
            }
            let cased = apply_case_bytes(s.clone(), flags);
            ParamVal::Scalar(apply_justify(cased, flags, justify_width, NumKind::Scalar))
        }
        Value::Integer(n) => {
            let formatted =
                crate::arith::mathfunc::format_var_int(*n, flags, c_bases, octal_zeroes);
            let cased = apply_case_bytes(formatted, flags);
            ParamVal::Scalar(apply_justify(cased, flags, justify_width, NumKind::Integer))
        }
        Value::Float(f) => {
            let formatted = crate::arith::mathfunc::format_var_float(*f, flags);
            let cased = apply_case_bytes(formatted, flags);
            ParamVal::Scalar(apply_justify(cased, flags, justify_width, NumKind::Float))
        }
        Value::DenseArray(v) => ParamVal::Array(if !has_fmt {
            v.clone()
        } else {
            v.iter()
                .map(|s| apply_case_bytes(s.clone(), flags))
                .collect()
        }),
        Value::SparseArray(m) => ParamVal::Array(if !has_fmt {
            m.values().cloned().collect()
        } else {
            m.values()
                .map(|s| apply_case_bytes(s.clone(), flags))
                .collect()
        }),
        Value::AssocArray(m) => {
            let mut pairs: Vec<(SmallBytes, SmallBytes)> = m
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if has_fmt {
                            apply_case_bytes(v.clone(), flags)
                        } else {
                            v.clone()
                        },
                    )
                })
                .collect();
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            ParamVal::Assoc(pairs)
        }
    }
}

fn apply_case_bytes(input: SmallBytes, flags: VarFlags) -> SmallBytes {
    let to_lower = flags.contains(VarFlags::LOWERCASE);
    let to_upper = !to_lower && flags.contains(VarFlags::UPPERCASE);
    if !to_lower && !to_upper {
        return input;
    }
    if let Ok(s) = input.as_str() {
        SmallBytes::from(if to_lower {
            s.to_lowercase()
        } else {
            s.to_uppercase()
        })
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

fn pad_with_prefix(raw: &[u8], w: usize, prefix_len: usize, fill: u8) -> SmallBytes {
    let mut out = Vec::with_capacity(w);
    out.extend_from_slice(&raw[..prefix_len]);
    out.resize(prefix_len + (w - raw.len()), fill);
    out.extend_from_slice(&raw[prefix_len..]);
    SmallBytes::from(out)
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
        let start = raw
            .iter()
            .position(|&b| !matches!(b, b' ' | b'\t'))
            .unwrap_or(raw.len());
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
    if raw.len() >= w {
        return SmallBytes::from_slice(&raw[raw.len() - w..]);
    }
    if zero {
        match kind {
            NumKind::Integer => return pad_with_prefix(raw, w, integer_zero_prefix_len(raw), b'0'),
            NumKind::Float => {
                let prefix = usize::from(raw.starts_with(b"-") || raw.starts_with(b"+"));
                return pad_with_prefix(raw, w, prefix, b'0');
            }
            NumKind::Scalar => {
                let first_non_ws = raw
                    .iter()
                    .position(|&b| !matches!(b, b' ' | b'\t'))
                    .unwrap_or(raw.len());
                if raw.get(first_non_ws).is_some_and(u8::is_ascii_digit) {
                    return pad_with_prefix(raw, w, first_non_ws, b'0');
                }
            }
        }
    }
    pad_with_prefix(raw, w, 0, b' ')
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
