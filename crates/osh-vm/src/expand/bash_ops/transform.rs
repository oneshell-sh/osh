//! Bash 5.x `@Q`, `@E`, `@P`, `@U`, `@u`, `@L`, `@a`, `@A`, `@K`, `@k` parameter transformations.

use osh_core::{SmallBytes, Symbol};
use osh_hir::{CaseMode, ZshParamFlag};
use osh_state::{Value, VarFlags};
use osh_sys::OsWorld;

use crate::expand::param::slice_ops::active_str_indexing;
use crate::expand::zsh_flags::{ParamVal, to_lower_bytes, to_upper_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

use super::transform_case_string;

/// Checks if `flags` contains a Bash `@op` transformation flag and applies it.
pub(crate) fn try_apply_bash_at_transform<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    flags: &[ZshParamFlag],
    target_sym: Option<Symbol>,
    has_array_sub: bool,
) -> Option<ParamVal> {
    let op_tag = flags.iter().find_map(|f| match f {
        ZshParamFlag::Raw(r) if r.as_bytes().starts_with(b"bash:@") => Some(r.as_bytes()),
        _ => None,
    })?;
    let indexing = active_str_indexing(ctx);
    let out = match op_tag {
        b"bash:@Q" => val.map_strings(|s| bash_quote_value(s.as_bytes())),
        b"bash:@E" => val.map_strings(|s| decode_bash_ansi_escapes(s.as_bytes())),
        b"bash:@P" => val.map_strings(|s| expand_bash_prompt_escapes(ctx, s.as_bytes())),
        b"bash:@U" => val.map_strings(|s| to_upper_bytes(s, indexing)),
        b"bash:@u" => val
            .map_strings(|s| transform_case_string(s, CaseMode::UpperFirst, true, None, indexing)),
        b"bash:@L" => val.map_strings(|s| to_lower_bytes(s, indexing)),
        b"bash:@a" => ParamVal::Scalar(format_bash_attrs(ctx, target_sym)),
        b"bash:@A" => ParamVal::Scalar(format_bash_assign_decl(
            ctx,
            target_sym,
            &val,
            has_array_sub,
        )),
        b"bash:@K" | b"bash:@k" => format_bash_kv(ctx, val, target_sym, op_tag == b"bash:@k"),
        _ => val,
    };
    Some(out)
}

/// Bash `${var@Q}` quoting: `$'...'` when control bytes are present, else `'...'`.
pub(crate) fn bash_quote_value(input: &[u8]) -> SmallBytes {
    if input.is_empty() {
        return SmallBytes::from_slice(b"''");
    }
    let needs_ansi = input.iter().any(|&b| b < 0x20 || b == 0x7f);
    if needs_ansi {
        let mut out = Vec::with_capacity(input.len() + 6);
        out.extend_from_slice(b"$'");
        for &b in input {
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
        return SmallBytes::from(out);
    }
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

fn decode_bash_ansi_escapes(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i] == b'\\' && i + 1 < input.len() {
            i += 1;
            match input[i] {
                b'a' => {
                    out.push(0x07);
                    i += 1;
                }
                b'b' => {
                    out.push(0x08);
                    i += 1;
                }
                b'e' | b'E' => {
                    out.push(0x1b);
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
                b'\\' => {
                    out.push(b'\\');
                    i += 1;
                }
                b'\'' => {
                    out.push(b'\'');
                    i += 1;
                }
                b'"' => {
                    out.push(b'"');
                    i += 1;
                }
                b'x' => {
                    i += 1;
                    let (v, n) = read_hex_digits(&input[i..], 2);
                    if n > 0 {
                        out.push(v as u8);
                        i += n;
                    } else {
                        out.extend_from_slice(b"\\x");
                    }
                }
                b'u' | b'U' => {
                    let max_d = if input[i] == b'u' { 4 } else { 8 };
                    let esc = input[i];
                    i += 1;
                    let (v, n) = read_hex_digits(&input[i..], max_d);
                    if n > 0
                        && let Some(ch) = char::from_u32(v)
                    {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        i += n;
                    } else {
                        out.push(b'\\');
                        out.push(esc);
                    }
                }
                b'0'..=b'7' => {
                    let mut v = 0u32;
                    let mut n = 0;
                    while n < 3 && i < input.len() && matches!(input[i], b'0'..=b'7') {
                        v = (v << 3) | u32::from(input[i] - b'0');
                        i += 1;
                        n += 1;
                    }
                    out.push((v & 0xff) as u8);
                }
                other => {
                    out.push(b'\\');
                    out.push(other);
                    i += 1;
                }
            }
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

fn read_hex_digits(slice: &[u8], max_digits: usize) -> (u32, usize) {
    let mut val = 0u32;
    let mut n = 0usize;
    while n < max_digits && n < slice.len() {
        let Some(d) = (slice[n] as char).to_digit(16) else {
            break;
        };
        val = (val << 4) | d;
        n += 1;
    }
    (val, n)
}

fn expand_bash_prompt_escapes<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    input: &[u8],
) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i] == b'\\' && i + 1 < input.len() {
            match input[i + 1] {
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'e' => {
                    out.push(0x1b);
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'[' | b']' => {
                    i += 2;
                }
                b'$' => {
                    out.push(if ctx.world.euid() == 0 { b'#' } else { b'$' });
                    i += 2;
                }
                b'h' => {
                    let host = ctx.world.hostname();
                    let short = host.as_bytes().split(|&b| b == b'.').next().unwrap_or(b"");
                    out.extend_from_slice(short);
                    i += 2;
                }
                b'H' => {
                    out.extend_from_slice(ctx.world.hostname().as_bytes());
                    i += 2;
                }
                b's' => {
                    let arg0 = ctx.state.arg0.as_bytes();
                    let base = arg0.rsplit(|&b| b == b'/').next().unwrap_or(b"bash");
                    out.extend_from_slice(base);
                    i += 2;
                }
                b'v' => {
                    out.extend_from_slice(b"5.2");
                    i += 2;
                }
                b'V' => {
                    out.extend_from_slice(b"5.2.0");
                    i += 2;
                }
                b'w' | b'W' => {
                    let cwd = ctx
                        .world
                        .getcwd()
                        .map(|c| c.as_bytes().to_vec())
                        .unwrap_or_else(|_| b"/".to_vec());
                    if input[i + 1] == b'W' {
                        let base = cwd.rsplit(|&b| b == b'/').next().unwrap_or(b"/");
                        out.extend_from_slice(if base.is_empty() { b"/" } else { base });
                    } else {
                        out.extend_from_slice(&cwd);
                    }
                    i += 2;
                }
                b'u' => {
                    if let Some(sym) = ctx.state.interner.lookup(b"USER")
                        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
                        && let Some(ref val) = slot.value
                    {
                        out.extend_from_slice(val.to_scalar_bytes(b' ').as_bytes());
                    }
                    i += 2;
                }
                _ => {
                    out.push(b'\\');
                    out.push(input[i + 1]);
                    i += 2;
                }
            }
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

fn resolve_nameref_final_sym<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> Symbol {
    let mode = ctx.state.policy.scope_mode;
    let mut current = sym;
    for _ in 0..64 {
        let Some((next, sub, _)) = ctx.state.scopes.lookup_nameref_direct(current, mode) else {
            break;
        };
        if sub.is_some() {
            break;
        }
        current = next;
    }
    current
}

fn format_bash_attrs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    target_sym: Option<Symbol>,
) -> SmallBytes {
    let Some(sym) = target_sym else {
        return SmallBytes::empty();
    };
    let mut out = Vec::new();
    let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode) else {
        return SmallBytes::empty();
    };
    let f = slot.flags;
    if matches!(
        slot.value,
        Some(Value::DenseArray(_) | Value::SparseArray(_))
    ) || f.contains(VarFlags::ARRAY)
    {
        out.push(b'a');
    } else if matches!(slot.value, Some(Value::AssocArray(_))) || f.contains(VarFlags::ASSOC) {
        out.push(b'A');
    }
    if f.contains(VarFlags::INTEGER) {
        out.push(b'i');
    }
    if f.contains(VarFlags::LOWERCASE) {
        out.push(b'l');
    }
    if f.contains(VarFlags::READONLY) {
        out.push(b'r');
    }
    if f.contains(VarFlags::TAGGED) {
        out.push(b't');
    }
    if f.contains(VarFlags::UPPERCASE) {
        out.push(b'u');
    }
    if f.contains(VarFlags::EXPORT) {
        out.push(b'x');
    }
    SmallBytes::from(out)
}

fn format_bash_assign_decl<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    target_sym: Option<Symbol>,
    val: &ParamVal,
    has_array_sub: bool,
) -> SmallBytes {
    let Some(raw_sym) = target_sym else {
        return SmallBytes::empty();
    };
    let sym = resolve_nameref_final_sym(ctx, raw_sym);
    let Some(name) = ctx.state.interner.try_resolve(sym) else {
        return SmallBytes::empty();
    };
    let attrs = format_bash_attrs(ctx, Some(sym));
    let mut out = Vec::new();
    if !attrs.is_empty() {
        out.extend_from_slice(b"declare -");
        out.extend_from_slice(attrs.as_bytes());
        out.push(b' ');
    }
    out.extend_from_slice(name);
    if matches!(val, ParamVal::Unset) {
        return SmallBytes::from(out);
    }
    out.push(b'=');
    if has_array_sub {
        match val {
            ParamVal::Array(elems) => {
                out.push(b'(');
                if let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
                    && let Some(Value::SparseArray(map)) = slot.value.as_ref()
                {
                    for (pos, (idx, elem)) in map.iter().enumerate() {
                        if pos > 0 {
                            out.push(b' ');
                        }
                        out.extend_from_slice(format!("[{idx}]=").as_bytes());
                        out.extend_from_slice(bash_double_quote_value(elem.as_bytes()).as_bytes());
                    }
                } else {
                    for (idx, elem) in elems.iter().enumerate() {
                        if idx > 0 {
                            out.push(b' ');
                        }
                        out.extend_from_slice(format!("[{idx}]=").as_bytes());
                        out.extend_from_slice(bash_double_quote_value(elem.as_bytes()).as_bytes());
                    }
                }
                out.push(b')');
            }
            ParamVal::Assoc(pairs) => {
                out.push(b'(');
                for (idx, (k, v)) in pairs.iter().enumerate() {
                    if idx > 0 {
                        out.push(b' ');
                    }
                    out.push(b'[');
                    out.extend_from_slice(k.as_bytes());
                    out.extend_from_slice(b"]=");
                    out.extend_from_slice(bash_double_quote_value(v.as_bytes()).as_bytes());
                }
                if !pairs.is_empty() {
                    out.push(b' ');
                }
                out.push(b')');
            }
            ParamVal::Scalar(s) => {
                out.extend_from_slice(bash_quote_value(s.as_bytes()).as_bytes());
            }
            ParamVal::Unset => {}
        }
    } else {
        let s = val.to_scalar(b" ");
        out.extend_from_slice(bash_quote_value(s.as_bytes()).as_bytes());
    }
    SmallBytes::from(out)
}

fn bash_double_quote_value(input: &[u8]) -> SmallBytes {
    if input.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return bash_quote_value(input);
    }
    let mut out = Vec::with_capacity(input.len() + 2);
    out.push(b'"');
    for &b in input {
        if matches!(b, b'\\' | b'"' | b'$' | b'`') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'"');
    SmallBytes::from(out)
}

fn format_bash_kv<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    val: ParamVal,
    target_sym: Option<Symbol>,
    separate_fields: bool,
) -> ParamVal {
    if let Some(sym) = target_sym
        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && let Some(Value::SparseArray(map)) = slot.value.as_ref()
    {
        let mut parts: Vec<SmallBytes> = Vec::with_capacity(map.len() * 2);
        for (&k, v) in map.iter() {
            parts.push(SmallBytes::from(k.to_string()));
            parts.push(if separate_fields {
                v.clone()
            } else {
                bash_double_quote_value(v.as_bytes())
            });
        }
        return if separate_fields {
            ParamVal::Array(parts)
        } else {
            ParamVal::Scalar(crate::expand::zsh_flags::join_with_bytes(&parts, b" "))
        };
    }
    let mut parts: Vec<SmallBytes> = Vec::new();
    let is_assoc = matches!(val, ParamVal::Assoc(_));
    match val {
        ParamVal::Array(elems) => {
            for (i, v) in elems.into_iter().enumerate() {
                parts.push(SmallBytes::from(i.to_string()));
                parts.push(if separate_fields {
                    v
                } else {
                    bash_double_quote_value(v.as_bytes())
                });
            }
        }
        ParamVal::Assoc(pairs) => {
            for (k, v) in pairs {
                parts.push(k);
                parts.push(if separate_fields {
                    v
                } else {
                    bash_double_quote_value(v.as_bytes())
                });
            }
        }
        ParamVal::Scalar(s) => {
            parts.push(if separate_fields {
                s
            } else {
                bash_quote_value(s.as_bytes())
            });
        }
        ParamVal::Unset => return ParamVal::Unset,
    }
    if separate_fields {
        ParamVal::Array(parts)
    } else {
        let mut joined = crate::expand::zsh_flags::join_with_bytes(&parts, b" ");
        if is_assoc && !parts.is_empty() {
            let mut buf = joined.as_bytes().to_vec();
            buf.push(b' ');
            joined = SmallBytes::from(buf);
        }
        ParamVal::Scalar(joined)
    }
}
