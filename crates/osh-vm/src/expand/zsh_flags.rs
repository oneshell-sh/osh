//! Zsh parameter expansion flags `${(...)var}` and value transformation helpers.

use osh_core::SmallBytes;
use osh_hir::ZshParamFlag;
use osh_state::{ScopeFrame, ScopeKind, Value, VarFlags};
use osh_sys::OsWorld;
use rustc_hash::FxHashSet;

use crate::error::VmError;
use crate::expand::lazy_params::{resolve_arg0, resolve_named};
use crate::expand::modifiers::{
    natural_cmp, natural_cmp_ci, zsh_codepoint_to_utf8, zsh_quote_backslash, zsh_quote_double,
    zsh_quote_plus, zsh_quote_single, zsh_unquote,
};
use crate::expand::param::ops::has_raw_flag;
use crate::expand::param::quote_ops::{
    apply_pad_flags, zsh_decode_g_flag, zsh_quote_ansi_c, zsh_quote_minus, zsh_unquote_strict,
    zsh_visible_bytes,
};
use crate::expand::prompt::expand_prompt;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Tracks Zsh flags already applied during operator evaluation to avoid double-application.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct ConsumedZshFlags {
    pub(crate) keys: bool,
    pub(crate) word_count: bool,
    pub(crate) char_count: bool,
    pub(crate) hash_count: bool,
}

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

/// Applies Zsh parameter flags `${(f)(u)(o)(U)(%)(e)...}` in declaration order.
pub(crate) fn apply_zsh_flags<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    mut val: ParamVal,
    flags: &[ZshParamFlag],
    raw_type_info: Option<(&Value, VarFlags)>,
    consumed: ConsumedZshFlags,
) -> Result<ParamVal, VmError> {
    let has_keys_flag = !consumed.keys && flags.iter().any(|f| matches!(f, ZshParamFlag::Keys));
    let has_values_flag = flags.iter().any(|f| matches!(f, ZshParamFlag::Values));
    let mut assoc_kv_handled = false;

    if matches!(val, ParamVal::Assoc(_)) && (has_keys_flag || has_values_flag) {
        val = match val {
            ParamVal::Assoc(pairs) => {
                if has_keys_flag && has_values_flag {
                    let mut interleaved = Vec::with_capacity(pairs.len() * 2);
                    for (k, v) in pairs {
                        interleaved.push(k);
                        interleaved.push(v);
                    }
                    ParamVal::Array(interleaved)
                } else if has_keys_flag {
                    ParamVal::Array(pairs.into_iter().map(|(k, _)| k).collect())
                } else {
                    ParamVal::Array(pairs.into_iter().map(|(_, v)| v).collect())
                }
            }
            other => other,
        };
        assoc_kv_handled = true;
    }

    let has_sort_dir = flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::SortAsc | ZshParamFlag::SortDesc));
    let sort_ci = has_raw_flag(flags, b"i");
    let sort_num = has_raw_flag(flags, b"n");
    let has_x_flag = has_raw_flag(flags, b"X");
    let mut pad_applied = false;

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
                if consumed.word_count {
                    val
                } else {
                    let s = val.to_scalar(b" ");
                    ParamVal::Array(split_on_bytes(s.as_bytes(), sep.as_bytes()))
                }
            }
            ZshParamFlag::JoinWith(sep) => ParamVal::Scalar(val.to_scalar(sep.as_bytes())),
            ZshParamFlag::SplitWords => {
                let s = val.to_scalar(b" ");
                ParamVal::Array(shell_split_words(s.as_bytes()))
            }
            ZshParamFlag::Keys => {
                if consumed.keys || assoc_kv_handled {
                    val
                } else {
                    match val {
                        ParamVal::Assoc(pairs) => {
                            ParamVal::Array(pairs.into_iter().map(|(k, _)| k).collect())
                        }
                        ParamVal::Array(v) => ParamVal::Array(
                            (1..=v.len())
                                .map(|i| SmallBytes::from(i.to_string()))
                                .collect(),
                        ),
                        other => other,
                    }
                }
            }
            ZshParamFlag::Values => {
                if assoc_kv_handled {
                    val
                } else {
                    match val {
                        ParamVal::Assoc(pairs) => {
                            ParamVal::Array(pairs.into_iter().map(|(_, v)| v).collect())
                        }
                        other => other,
                    }
                }
            }
            ZshParamFlag::Unique => {
                let mut elems = val.into_elements();
                let mut seen = FxHashSet::default();
                elems.retain(|e| seen.insert(e.clone()));
                ParamVal::Array(elems)
            }
            ZshParamFlag::SortAsc => {
                let mut elems = val.into_elements();
                sort_zsh_elements(&mut elems, false, sort_ci, sort_num);
                ParamVal::Array(elems)
            }
            ZshParamFlag::SortDesc => {
                let mut elems = val.into_elements();
                sort_zsh_elements(&mut elems, true, sort_ci, sort_num);
                ParamVal::Array(elems)
            }
            ZshParamFlag::Upper => val.map_strings(to_upper_bytes),
            ZshParamFlag::Lower => val.map_strings(to_lower_bytes),
            ZshParamFlag::Capitalize => val.map_strings(capitalize_bytes),
            ZshParamFlag::Quote => val.map_strings(|s| zsh_quote_backslash(s.as_bytes())),
            ZshParamFlag::EvalParam => val,
            ZshParamFlag::Raw(raw) => {
                let rb = raw.as_bytes();
                if matches!(rb.first(), Some(b'l' | b'r')) && rb.len() >= 3 {
                    if pad_applied {
                        val
                    } else {
                        pad_applied = true;
                        apply_pad_flags(val, flags)
                    }
                } else {
                    apply_raw_zsh_flag(
                        ctx,
                        val,
                        rb,
                        raw_type_info,
                        consumed,
                        has_sort_dir,
                        has_x_flag,
                    )?
                }
            }
        };
    }
    Ok(val)
}

fn sort_zsh_elements(elems: &mut [SmallBytes], desc: bool, ci: bool, num: bool) {
    elems.sort_by(|a, b| {
        let ord = match (ci, num) {
            (false, false) => a.cmp(b),
            (true, false) => a
                .as_bytes()
                .to_ascii_lowercase()
                .cmp(&b.as_bytes().to_ascii_lowercase()),
            (false, true) => natural_cmp(a.as_bytes(), b.as_bytes()),
            (true, true) => natural_cmp_ci(a.as_bytes(), b.as_bytes()),
        };
        if desc { ord.reverse() } else { ord }
    });
}

fn apply_raw_zsh_flag<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    raw: &[u8],
    raw_type_info: Option<(&Value, VarFlags)>,
    consumed: ConsumedZshFlags,
    has_sort_dir: bool,
    has_x_flag: bool,
) -> Result<ParamVal, VmError> {
    match raw {
        b"F" => Ok(ParamVal::Scalar(val.to_scalar(b"\n"))),
        b"%" => Ok(val.map_strings(|s| expand_prompt(s.as_bytes(), ctx.state, ctx.world))),
        b"%%" => {
            let expanded = val.map_strings(|s| expand_prompt(s.as_bytes(), ctx.state, ctx.world));
            if ctx.state.get_zsh_option("promptsubst").unwrap_or(false) {
                eval_zsh_e_flag(ctx, expanded)
            } else {
                Ok(expanded)
            }
        }
        b"e" => eval_zsh_e_flag(ctx, val),
        b"q+" => Ok(val.map_strings(|s| zsh_quote_plus(s.as_bytes()))),
        b"q-" => Ok(val.map_strings(|s| zsh_quote_minus(s.as_bytes()))),
        b"qq" => Ok(val.map_strings(|s| zsh_quote_single(s.as_bytes()))),
        b"qqq" => Ok(val.map_strings(|s| zsh_quote_double(s.as_bytes()))),
        b"qqqq" => Ok(val.map_strings(|s| zsh_quote_ansi_c(s.as_bytes()))),
        b"V" => Ok(val.map_strings(|s| zsh_visible_bytes(s.as_bytes()))),
        b"Q" => {
            if has_x_flag {
                match val {
                    ParamVal::Unset => Ok(ParamVal::Unset),
                    ParamVal::Scalar(s) => Ok(ParamVal::Scalar(zsh_unquote_strict(s.as_bytes())?)),
                    ParamVal::Array(v) => {
                        let mut out = Vec::with_capacity(v.len());
                        for e in v {
                            out.push(zsh_unquote_strict(e.as_bytes())?);
                        }
                        Ok(ParamVal::Array(out))
                    }
                    ParamVal::Assoc(pairs) => {
                        let mut out = Vec::with_capacity(pairs.len());
                        for (k, v) in pairs {
                            out.push((k, zsh_unquote_strict(v.as_bytes())?));
                        }
                        Ok(ParamVal::Assoc(out))
                    }
                }
            } else {
                Ok(val.map_strings(|s| zsh_unquote(s.as_bytes())))
            }
        }
        other if other.starts_with(b"g") && other.len() >= 3 => {
            Ok(val.map_strings(|s| zsh_decode_g_flag(s.as_bytes(), other)))
        }
        b"#" => {
            if consumed.hash_count {
                Ok(val)
            } else {
                Ok(val.map_strings(|s| zsh_codepoint_to_utf8(s.as_bytes())))
            }
        }
        b"t" => Ok(ParamVal::Scalar(describe_param_type(raw_type_info))),
        b"a" => {
            let mut elems = val.into_elements();
            elems.reverse();
            Ok(ParamVal::Array(elems))
        }
        b"i" => {
            if has_sort_dir {
                return Ok(val);
            }
            let mut elems = val.into_elements();
            sort_zsh_elements(&mut elems, false, true, false);
            Ok(ParamVal::Array(elems))
        }
        b"n" => {
            if has_sort_dir {
                return Ok(val);
            }
            let mut elems = val.into_elements();
            sort_zsh_elements(&mut elems, false, false, true);
            Ok(ParamVal::Array(elems))
        }
        b"w" => {
            if consumed.word_count {
                return Ok(val);
            }
            let s = val.to_scalar(b" ");
            let count = count_words_bytes(s.as_bytes());
            Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())))
        }
        b"c" => {
            if consumed.char_count {
                return Ok(val);
            }
            let s = val.to_scalar(b" ");
            let count = match s.as_str() {
                Ok(text) => text.chars().count(),
                Err(_) => s.len(),
            };
            Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())))
        }
        _ => Ok(val),
    }
}

pub(crate) fn count_words_bytes(bytes: &[u8]) -> usize {
    bytes
        .split(u8::is_ascii_whitespace)
        .filter(|w| !w.is_empty())
        .count()
}

fn eval_zsh_e_flag<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
) -> Result<ParamVal, VmError> {
    match val {
        ParamVal::Unset => Ok(ParamVal::Unset),
        ParamVal::Scalar(s) => Ok(ParamVal::Scalar(eval_e_string(ctx, s)?)),
        ParamVal::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for elem in elems {
                out.push(eval_e_string(ctx, elem)?);
            }
            Ok(ParamVal::Array(out))
        }
        ParamVal::Assoc(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k, eval_e_string(ctx, v)?));
            }
            Ok(ParamVal::Assoc(out))
        }
    }
}

fn eval_e_string<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    input: SmallBytes,
) -> Result<SmallBytes, VmError> {
    let raw = input.as_bytes();
    if !raw.contains(&b'$') && !raw.contains(&b'`') {
        return Ok(input);
    }

    if let Some(fast) = try_expand_simple_dollar(ctx, raw) {
        return Ok(fast);
    }

    // Full `(e)` evaluation via `EvalHost::eval_bytes` inside an isolated `LexicalBlock` slot.
    let tmp_name = b"__osh_e_flag_tmp__";
    let tmp_sym = ctx.state.intern(tmp_name);
    ctx.state
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
    let _ = ctx.state.scopes.declare_local(
        tmp_sym,
        Some(Value::Scalar(SmallBytes::empty())),
        VarFlags::LOCAL,
    );

    let script = build_e_eval_script(tmp_name, raw);
    let dialect = ctx.state.policy.dialect;
    let eval_res = ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &script);
    let captured = ctx
        .state
        .scopes
        .get(tmp_sym, ctx.state.policy.scope_mode)
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '));
    let _ = ctx.state.scopes.pop_frame();

    match eval_res {
        Ok(_) => Ok(captured.unwrap_or(input)),
        Err(VmError::Runtime(ref msg)) if msg.contains("NoopEvalHost") => {
            Ok(expand_simple_dollar_lossy(ctx, raw))
        }
        Err(err) => Err(err),
    }
}

fn build_e_eval_script(tmp_name: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut script = Vec::with_capacity(tmp_name.len() + raw.len() + 8);
    script.extend_from_slice(tmp_name);
    script.extend_from_slice(b"=\"");
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if depth == 0 && b == b'"' {
            script.push(b'\\');
            script.push(b'"');
            i += 1;
            continue;
        }
        if b == b'$' && matches!(raw.get(i + 1), Some(b'(' | b'{')) {
            depth += 1;
        } else if depth > 0 && matches!(b, b')' | b'}') {
            depth -= 1;
        }
        script.push(b);
        i += 1;
    }
    script.push(b'"');
    script
}

fn try_expand_simple_dollar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> Option<SmallBytes> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if b == b'`' {
            return None;
        }
        if b != b'$' {
            out.push(b);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&next) = raw.get(i) else {
            out.push(b'$');
            break;
        };
        if next == b'(' {
            return None;
        }
        if next == b'{' {
            i += 1;
            let start = i;
            while i < raw.len() && (raw[i].is_ascii_alphanumeric() || raw[i] == b'_') {
                i += 1;
            }
            if raw.get(i) != Some(&b'}') || i == start {
                return None;
            }
            let name = &raw[start..i];
            i += 1;
            append_simple_var(ctx, name, &mut out);
        } else if next.is_ascii_alphabetic() || next == b'_' {
            let start = i;
            while i < raw.len() && (raw[i].is_ascii_alphanumeric() || raw[i] == b'_') {
                i += 1;
            }
            append_simple_var(ctx, &raw[start..i], &mut out);
        } else if next.is_ascii_digit() || matches!(next, b'?' | b'$' | b'#') {
            i += 1;
            append_simple_special(ctx, next, &mut out);
        } else {
            out.push(b'$');
            out.push(next);
            i += 1;
        }
    }
    Some(SmallBytes::from(out))
}

fn expand_simple_dollar_lossy<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
) -> SmallBytes {
    try_expand_simple_dollar(ctx, raw).unwrap_or_else(|| SmallBytes::from_slice(raw))
}

fn append_simple_var<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    out: &mut Vec<u8>,
) {
    if name == b"0" {
        out.extend_from_slice(resolve_arg0(ctx).as_bytes());
        return;
    }
    if let Ok(s) = std::str::from_utf8(name)
        && let Ok(idx) = s.parse::<usize>()
        && idx > 0
    {
        if let Some(arg) = ctx.state.scopes.positional_params().get(idx - 1) {
            out.extend_from_slice(arg.as_bytes());
        }
        return;
    }
    let sym = ctx.state.intern(name);
    if let Ok(resolved) = resolve_named(ctx, sym) {
        let s = resolved.val.to_scalar(b" ");
        out.extend_from_slice(s.as_bytes());
    }
}

fn append_simple_special<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    ch: u8,
    out: &mut Vec<u8>,
) {
    match ch {
        b'?' => out.extend_from_slice(ctx.state.last_status.code().to_string().as_bytes()),
        b'$' => out.extend_from_slice(ctx.world.pid().0.to_string().as_bytes()),
        b'#' => out.extend_from_slice(
            ctx.state
                .scopes
                .positional_params()
                .len()
                .to_string()
                .as_bytes(),
        ),
        b'0' => out.extend_from_slice(resolve_arg0(ctx).as_bytes()),
        d if d.is_ascii_digit() => {
            let idx = usize::from(d - b'0');
            if let Some(arg) = ctx.state.scopes.positional_params().get(idx - 1) {
                out.extend_from_slice(arg.as_bytes());
            }
        }
        _ => {}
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

pub(crate) fn describe_param_type(info: Option<(&Value, VarFlags)>) -> SmallBytes {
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
