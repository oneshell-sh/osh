//! Zsh parameter expansion flags `${(...)var}` and value transformation helpers.

use osh_core::SmallBytes;
use osh_hir::ZshParamFlag;
use osh_state::{Value, VarFlags};
use rustc_hash::FxHashSet;

use crate::expand::modifiers::natural_cmp;

/// Intermediate parameter expansion value preserving scalar vs array shape.
#[derive(Clone, Debug)]
pub(crate) enum ParamVal {
    Unset,
    Scalar(SmallBytes),
    Array(Vec<SmallBytes>),
    Assoc(Vec<(SmallBytes, SmallBytes)>),
}

impl ParamVal {
    pub(crate) fn into_elements(self) -> Vec<SmallBytes> {
        match self {
            Self::Unset => Vec::new(),
            Self::Scalar(s) => vec![s],
            Self::Array(v) => v,
            Self::Assoc(pairs) => pairs.into_iter().map(|(_, v)| v).collect(),
        }
    }

    pub(crate) fn to_scalar(&self, sep: &[u8]) -> SmallBytes {
        match self {
            Self::Unset => SmallBytes::empty(),
            Self::Scalar(s) => s.clone(),
            Self::Array(v) => join_with_bytes(v, sep),
            Self::Assoc(pairs) => {
                let vals: Vec<SmallBytes> = pairs.iter().map(|(_, v)| v.clone()).collect();
                join_with_bytes(&vals, sep)
            }
        }
    }

    pub(crate) fn map_strings(self, mut f: impl FnMut(SmallBytes) -> SmallBytes) -> Self {
        match self {
            Self::Unset => Self::Unset,
            Self::Scalar(s) => Self::Scalar(f(s)),
            Self::Array(v) => Self::Array(v.into_iter().map(f).collect()),
            Self::Assoc(pairs) => Self::Assoc(pairs.into_iter().map(|(k, v)| (k, f(v))).collect()),
        }
    }
}

/// Applies Zsh parameter flags `${(f)(u)(o)(U)...}` in declaration order.
pub(crate) fn apply_zsh_flags(
    mut val: ParamVal,
    flags: &[ZshParamFlag],
    raw_type_info: Option<(&Value, VarFlags)>,
) -> ParamVal {
    for flag in flags {
        val = match flag {
            ZshParamFlag::SplitLines => {
                let s = val.to_scalar(b"\n");
                let parts: Vec<SmallBytes> = s
                    .as_bytes()
                    .split(|&b| b == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(SmallBytes::from_slice)
                    .collect();
                ParamVal::Array(parts)
            }
            ZshParamFlag::SplitOn(sep) => {
                let s = val.to_scalar(b" ");
                ParamVal::Array(split_on_bytes(s.as_bytes(), sep.as_bytes()))
            }
            ZshParamFlag::JoinWith(sep) => ParamVal::Scalar(val.to_scalar(sep.as_bytes())),
            ZshParamFlag::SplitWords => {
                let s = val.to_scalar(b" ");
                ParamVal::Array(shell_split_words(s.as_bytes()))
            }
            ZshParamFlag::Keys => match val {
                ParamVal::Assoc(pairs) => {
                    ParamVal::Array(pairs.into_iter().map(|(k, _)| k).collect())
                }
                ParamVal::Array(v) => ParamVal::Array(
                    (1..=v.len())
                        .map(|i| SmallBytes::from(i.to_string()))
                        .collect(),
                ),
                other => other,
            },
            ZshParamFlag::Values => match val {
                ParamVal::Assoc(pairs) => {
                    ParamVal::Array(pairs.into_iter().map(|(_, v)| v).collect())
                }
                other => other,
            },
            ZshParamFlag::Unique => {
                let mut elems = val.into_elements();
                let mut seen = FxHashSet::default();
                elems.retain(|e| seen.insert(e.clone()));
                ParamVal::Array(elems)
            }
            ZshParamFlag::SortAsc => {
                let mut elems = val.into_elements();
                elems.sort();
                ParamVal::Array(elems)
            }
            ZshParamFlag::SortDesc => {
                let mut elems = val.into_elements();
                elems.sort_by(|a, b| b.cmp(a));
                ParamVal::Array(elems)
            }
            ZshParamFlag::Upper => val.map_strings(to_upper_bytes),
            ZshParamFlag::Lower => val.map_strings(to_lower_bytes),
            ZshParamFlag::Capitalize => val.map_strings(capitalize_bytes),
            ZshParamFlag::Quote => val.map_strings(|s| zsh_quote_backslash(s.as_bytes())),
            ZshParamFlag::EvalParam => val,
            ZshParamFlag::Raw(raw) => apply_raw_zsh_flag(val, raw.as_bytes(), raw_type_info),
        };
    }
    val
}

fn apply_raw_zsh_flag(
    val: ParamVal,
    raw: &[u8],
    raw_type_info: Option<(&Value, VarFlags)>,
) -> ParamVal {
    match raw {
        b"qq" => val.map_strings(|s| zsh_quote_single(s.as_bytes())),
        b"qqq" => val.map_strings(|s| zsh_quote_double(s.as_bytes())),
        b"Q" => val.map_strings(|s| zsh_unquote(s.as_bytes())),
        b"t" => ParamVal::Scalar(describe_param_type(raw_type_info)),
        b"a" => {
            let mut elems = val.into_elements();
            elems.reverse();
            ParamVal::Array(elems)
        }
        b"i" => {
            let mut elems = val.into_elements();
            elems.sort_by(|a, b| {
                a.as_bytes()
                    .to_ascii_lowercase()
                    .cmp(&b.as_bytes().to_ascii_lowercase())
            });
            ParamVal::Array(elems)
        }
        b"n" => {
            let mut elems = val.into_elements();
            elems.sort_by(|a, b| natural_cmp(a.as_bytes(), b.as_bytes()));
            ParamVal::Array(elems)
        }
        b"w" => {
            let s = val.to_scalar(b" ");
            let count = s
                .as_bytes()
                .split(|b| b.is_ascii_whitespace())
                .filter(|w| !w.is_empty())
                .count();
            ParamVal::Scalar(SmallBytes::from(count.to_string()))
        }
        b"c" => {
            let s = val.to_scalar(b" ");
            let count = match s.as_str() {
                Ok(text) => text.chars().count(),
                Err(_) => s.len(),
            };
            ParamVal::Scalar(SmallBytes::from(count.to_string()))
        }
        _ => val,
    }
}

pub(crate) fn join_with_bytes(items: &[SmallBytes], sep: &[u8]) -> SmallBytes {
    match items {
        [] => SmallBytes::empty(),
        [only] => only.clone(),
        many => {
            let total: usize = many.iter().map(SmallBytes::len).sum::<usize>()
                + sep.len() * many.len().saturating_sub(1);
            let mut buf = Vec::with_capacity(total);
            for (idx, item) in many.iter().enumerate() {
                if idx > 0 {
                    buf.extend_from_slice(sep);
                }
                buf.extend_from_slice(item.as_bytes());
            }
            SmallBytes::from(buf)
        }
    }
}

fn split_on_bytes(input: &[u8], sep: &[u8]) -> Vec<SmallBytes> {
    if sep.is_empty() {
        return vec![SmallBytes::from_slice(input)];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start <= input.len() {
        if let Some(rel) = input[start..].windows(sep.len()).position(|w| w == sep) {
            let piece = &input[start..start + rel];
            if !piece.is_empty() {
                out.push(SmallBytes::from_slice(piece));
            }
            start += rel + sep.len();
        } else {
            let piece = &input[start..];
            if !piece.is_empty() {
                out.push(SmallBytes::from_slice(piece));
            }
            break;
        }
    }
    out
}

fn shell_split_words(input: &[u8]) -> Vec<SmallBytes> {
    let mut words = Vec::new();
    let mut cur = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if in_single {
            cur.push(b);
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
        } else if in_double {
            cur.push(b);
            if b == b'\\' && i + 1 < input.len() {
                i += 1;
                cur.push(input[i]);
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
        } else if b.is_ascii_whitespace() {
            if !cur.is_empty() {
                words.push(SmallBytes::from(std::mem::take(&mut cur)));
            }
            i += 1;
        } else if b == b'\\' && i + 1 < input.len() {
            cur.push(b);
            cur.push(input[i + 1]);
            i += 2;
        } else {
            if b == b'\'' {
                in_single = true;
            } else if b == b'"' {
                in_double = true;
            }
            cur.push(b);
            i += 1;
        }
    }
    if !cur.is_empty() {
        words.push(SmallBytes::from(cur));
    }
    words
}

pub(crate) fn to_upper_bytes(s: SmallBytes) -> SmallBytes {
    if let Ok(text) = s.as_str() {
        SmallBytes::from(text.to_uppercase())
    } else {
        let mut v = s.as_bytes().to_vec();
        v.make_ascii_uppercase();
        SmallBytes::from(v)
    }
}

pub(crate) fn to_lower_bytes(s: SmallBytes) -> SmallBytes {
    if let Ok(text) = s.as_str() {
        SmallBytes::from(text.to_lowercase())
    } else {
        let mut v = s.as_bytes().to_vec();
        v.make_ascii_lowercase();
        SmallBytes::from(v)
    }
}

fn capitalize_bytes(s: SmallBytes) -> SmallBytes {
    let mut out = Vec::with_capacity(s.len());
    let mut new_word = true;
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() {
            if new_word {
                out.push(b.to_ascii_uppercase());
                new_word = false;
            } else {
                out.push(b.to_ascii_lowercase());
            }
        } else {
            out.push(b);
            new_word = true;
        }
    }
    SmallBytes::from(out)
}

fn zsh_quote_backslash(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 8);
    for &b in input {
        if matches!(
            b,
            b' ' | b'\t'
                | b'\n'
                | b'\\'
                | b'\''
                | b'"'
                | b'$'
                | b'`'
                | b'*'
                | b'?'
                | b'['
                | b']'
                | b'('
                | b')'
                | b'{'
                | b'}'
                | b'|'
                | b'&'
                | b';'
                | b'<'
                | b'>'
                | b'#'
                | b'~'
                | b'!'
        ) {
            out.push(b'\\');
        }
        out.push(b);
    }
    SmallBytes::from(out)
}

pub(crate) fn zsh_quote_single(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 2);
    out.push(b'\'');
    for &b in input {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    SmallBytes::from(out)
}

fn zsh_quote_double(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 2);
    out.push(b'"');
    for &b in input {
        if matches!(b, b'"' | b'\\' | b'$' | b'`') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'"');
    SmallBytes::from(out)
}

pub(crate) fn zsh_unquote(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < input.len() {
        let b = input[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            } else {
                out.push(b);
            }
            i += 1;
        } else if in_double {
            if b == b'"' {
                in_double = false;
                i += 1;
            } else if b == b'\\' && i + 1 < input.len() {
                out.push(input[i + 1]);
                i += 2;
            } else {
                out.push(b);
                i += 1;
            }
        } else if b == b'\'' {
            in_single = true;
            i += 1;
        } else if b == b'"' {
            in_double = true;
            i += 1;
        } else if b == b'\\' && i + 1 < input.len() {
            out.push(input[i + 1]);
            i += 2;
        } else {
            out.push(b);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

fn describe_param_type(info: Option<(&Value, VarFlags)>) -> SmallBytes {
    let Some((val, flags)) = info else {
        return SmallBytes::empty();
    };
    let mut parts: Vec<&str> = Vec::new();
    parts.push(match val {
        Value::Scalar(_) => "scalar",
        Value::Integer(_) => "integer",
        Value::Float(_) => "float",
        Value::DenseArray(_) | Value::SparseArray(_) => "array",
        Value::AssocArray(_) => "association",
    });
    if flags.contains(VarFlags::LOCAL) {
        parts.push("local");
    }
    if flags.contains(VarFlags::EXPORT) {
        parts.push("export");
    }
    if flags.contains(VarFlags::READONLY) {
        parts.push("readonly");
    }
    if flags.contains(VarFlags::UNIQUE) {
        parts.push("unique");
    }
    if flags.contains(VarFlags::SPECIAL) {
        parts.push("special");
    }
    SmallBytes::from(parts.join("-"))
}
