//! Bash 5.x `@Q`, `@E`, `@P`, `@U`, `@u`, `@L`, `@a`, `@A`, `@K`, `@k` parameter transformations.

use osh_core::{SmallBytes, Symbol};
use osh_hir::{BashTransform, CaseMode};
use osh_state::ShellState;
use osh_state::{Value, bash_attribute_letters};
use osh_sys::OsWorld;

use crate::expand::param::slice_ops::active_str_indexing;
use crate::expand::zsh_flags::{ParamVal, to_lower_bytes, to_upper_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

use super::transform_case_string;

/// Evaluates Bash `${name@op}`.
pub(crate) fn apply_bash_transform<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    op: BashTransform,
    target_sym: Option<Symbol>,
    whole_array: bool,
) -> ParamVal {
    let indexing = &active_str_indexing(ctx);
    let quoter = ctx.state.bash_quoter();
    match op {
        BashTransform::Quote => {
            val.map_strings(|s| quoted(s.as_bytes(), |text, out| quoter.value(text, out)))
        }
        BashTransform::Escapes => val.map_strings(|s| decode_bash_ansi_escapes(s.as_bytes())),
        BashTransform::Prompt => {
            let promptvars = ctx.state.get_bash_shopt("promptvars").unwrap_or(true);
            let mut out =
                val.map_strings(|s| expand_bash_prompt_escapes(ctx.state, ctx.world, s.as_bytes()));
            if promptvars {
                out = match out {
                    ParamVal::Scalar(s) => {
                        let expanded = ctx.host.expand_text(ctx.state, ctx.world, s);
                        match expanded {
                            Ok(res) => ParamVal::Scalar(res),
                            Err(_) => ParamVal::Scalar(SmallBytes::empty()),
                        }
                    }
                    other => other,
                };
            }
            out
        }
        BashTransform::Upper => val.map_strings(|s| to_upper_bytes(s, indexing)),
        BashTransform::UpperFirst => val
            .map_strings(|s| transform_case_string(s, CaseMode::UpperFirst, true, None, indexing)),
        BashTransform::Lower => val.map_strings(|s| to_lower_bytes(s, indexing)),
        BashTransform::Attributes => ParamVal::Scalar(format_bash_attrs(ctx, target_sym)),
        BashTransform::Assignment => {
            ParamVal::Scalar(format_bash_assign_decl(ctx, target_sym, &val, whole_array))
        }
        BashTransform::QuotedPairs => format_bash_kv(ctx, val, target_sym, false),
        BashTransform::Pairs => format_bash_kv(ctx, val, target_sym, true),
    }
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

pub fn expand_bash_prompt_escapes<W: OsWorld>(
    state: &ShellState,
    world: &W,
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
                    if state.get_bash_shopt("promptvars").unwrap_or(true)
                        && input.get(i + 2) == Some(&b'\\')
                        && input.get(i + 3) == Some(&b'$')
                    {
                        out.extend_from_slice(b"\\\\");
                    } else {
                        out.push(b'\\');
                    }
                    i += 2;
                }
                b'[' => {
                    if state.get_bash_option("emacs") == Some(true)
                        || state.get_bash_option("vi") == Some(true)
                    {
                        out.push(0x01);
                    }
                    i += 2;
                }
                b']' => {
                    if state.get_bash_option("emacs") == Some(true)
                        || state.get_bash_option("vi") == Some(true)
                    {
                        out.push(0x02);
                    }
                    i += 2;
                }
                b'$' => {
                    out.push(if world.euid() == 0 { b'#' } else { b'$' });
                    i += 2;
                }
                b'#' => {
                    out.extend_from_slice((state.session.history.len() + 1).to_string().as_bytes());
                    i += 2;
                }
                b'd' => {
                    format_bash_prompt_time(state, b"%a %b %d", &mut out);
                    i += 2;
                }
                b't' => {
                    format_bash_prompt_time(state, b"%H:%M:%S", &mut out);
                    i += 2;
                }
                b'T' => {
                    format_bash_prompt_time(state, b"%I:%M:%S", &mut out);
                    i += 2;
                }
                b'@' => {
                    format_bash_prompt_time(state, b"%I:%M %p", &mut out);
                    i += 2;
                }
                b'A' => {
                    format_bash_prompt_time(state, b"%H:%M", &mut out);
                    i += 2;
                }
                b'D' => {
                    if input.get(i + 2) == Some(&b'{') {
                        let rest = &input[i + 3..];
                        let (fmt, consumed) = match rest.iter().position(|&b| b == b'}') {
                            Some(rel_end) => (&rest[..rel_end], 4 + rel_end),
                            None => (rest, 3 + rest.len()),
                        };
                        let eff_fmt = if fmt.is_empty() { b"%X" } else { fmt };
                        format_bash_prompt_time(state, eff_fmt, &mut out);
                        i += consumed;
                    } else {
                        out.extend_from_slice(b"\\D");
                        i += 2;
                    }
                }
                b'l' => {
                    let tty = world.ttyname(osh_core::Fd::STDIN);
                    let label = tty
                        .as_ref()
                        .map(SmallBytes::as_bytes)
                        .and_then(|b| b.rsplit(|&c| c == b'/').next())
                        .filter(|b| !b.is_empty())
                        .unwrap_or(b"tty");
                    out.extend_from_slice(label);
                    i += 2;
                }
                b'j' => {
                    out.extend_from_slice(state.session.jobs.len().to_string().as_bytes());
                    i += 2;
                }
                b'0'..=b'7' => {
                    let mut v = 0u32;
                    let mut n = 0usize;
                    let mut pos = i + 1;
                    while n < 3 && pos < input.len() && matches!(input[pos], b'0'..=b'7') {
                        v = (v << 3) | u32::from(input[pos] - b'0');
                        pos += 1;
                        n += 1;
                    }
                    out.push((v & 0xff) as u8);
                    i = pos;
                }
                b'h' => {
                    let host = world.hostname();
                    let short = host.as_bytes().split(|&b| b == b'.').next().unwrap_or(b"");
                    out.extend_from_slice(short);
                    i += 2;
                }
                b'H' => {
                    out.extend_from_slice(world.hostname().as_bytes());
                    i += 2;
                }
                b's' => {
                    let base = if !state.core.zsh_name.is_empty() {
                        state.core.zsh_name.as_bytes()
                    } else {
                        state
                            .core
                            .arg0
                            .as_bytes()
                            .rsplit(|&b| b == b'/')
                            .next()
                            .filter(|b| !b.is_empty())
                            .unwrap_or(b"bash")
                    };
                    out.extend_from_slice(base);
                    i += 2;
                }
                b'v' => {
                    out.extend_from_slice(b"5.3");
                    i += 2;
                }
                b'V' => {
                    out.extend_from_slice(b"5.3.0");
                    i += 2;
                }
                b'w' | b'W' => {
                    let cwd = world
                        .getcwd()
                        .map(|c| c.as_bytes().to_vec())
                        .unwrap_or_else(|_| b"/".to_vec());
                    let home = state
                        .core
                        .interner
                        .lookup(b"HOME")
                        .and_then(|sym| state.core.scopes.get(sym))
                        .and_then(|slot| slot.value.as_ref())
                        .map(|v| v.to_scalar_bytes(b' '))
                        .unwrap_or_default();
                    let home_b = home.as_bytes();
                    let display = if !home_b.is_empty() && home_b != b"/" && cwd == home_b {
                        b"~".to_vec()
                    } else if !home_b.is_empty()
                        && home_b != b"/"
                        && cwd.starts_with(home_b)
                        && cwd.get(home_b.len()) == Some(&b'/')
                    {
                        let mut buf = b"~".to_vec();
                        buf.extend_from_slice(&cwd[home_b.len()..]);
                        buf
                    } else {
                        cwd
                    };
                    if input[i + 1] == b'W' {
                        let base = display.rsplit(|&b| b == b'/').next().unwrap_or(b"/");
                        out.extend_from_slice(if base.is_empty() { b"/" } else { base });
                    } else {
                        out.extend_from_slice(&display);
                    }
                    i += 2;
                }
                b'!' => {
                    out.extend_from_slice((state.session.history.len() + 1).to_string().as_bytes());
                    i += 2;
                }
                b'u' => {
                    let user = state
                        .core
                        .interner
                        .lookup(b"USER")
                        .and_then(|sym| state.core.scopes.get(sym))
                        .and_then(|slot| slot.value.as_ref())
                        .map(|val| val.to_scalar_bytes(b' '))
                        .filter(|s| !s.is_empty());
                    match user {
                        Some(s) => out.extend_from_slice(s.as_bytes()),
                        None => out.extend_from_slice(
                            crate::expand::prompt::resolve_uid_username(world.euid()).as_bytes(),
                        ),
                    }
                    i += 2;
                }
                _ => {
                    out.push(b'\\');
                    out.push(input[i + 1]);
                    i += 2;
                }
            }
        } else if input[i] == b'!' && state.get_bash_option("posix") == Some(true) {
            if input.get(i + 1) == Some(&b'!') {
                out.push(b'!');
                i += 2;
            } else {
                out.extend_from_slice((state.session.history.len() + 1).to_string().as_bytes());
                i += 1;
            }
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

fn format_bash_prompt_time(state: &ShellState, fmt: &[u8], out: &mut Vec<u8>) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let tz_val = state
        .core
        .interner
        .lookup(b"TZ")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '));
    let tz = tz_val.as_ref().map(SmallBytes::as_bytes);
    let lc_val = state
        .core
        .interner
        .lookup(b"LC_TIME")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '));
    let lc_time = lc_val.as_ref().map(SmallBytes::as_bytes);
    if let Some(rendered) = osh_sys::format_strftime_with_tz(fmt, secs, tz, lc_time) {
        out.extend_from_slice(&rendered);
    }
}

fn resolve_nameref_final_sym<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: Symbol,
) -> Symbol {
    let mut current = sym;
    for _ in 0..64 {
        let Some((Some(next), sub, _)) = ctx.state.core.scopes.lookup_nameref_direct(current)
        else {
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
    ctx.state
        .core
        .scopes
        .get(sym)
        .map(|slot| SmallBytes::from(bash_attribute_letters(slot)))
        .unwrap_or_default()
}

fn format_bash_assign_decl<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    target_sym: Option<Symbol>,
    val: &ParamVal,
    has_array_sub: bool,
) -> SmallBytes {
    let Some(raw_sym) = target_sym else {
        if let ParamVal::Array(elems) = val {
            let quoter = ctx.state.bash_quoter();
            let mut out = b"set --".to_vec();
            for elem in elems {
                out.push(b' ');
                quoter.value(elem.as_bytes(), &mut out);
            }
            return SmallBytes::from(out);
        }
        return SmallBytes::empty();
    };
    let sym = resolve_nameref_final_sym(ctx, raw_sym);
    let Some(name) = ctx.state.core.interner.try_resolve(sym) else {
        return SmallBytes::empty();
    };
    let attrs = format_bash_attrs(ctx, Some(sym));
    let quoter = ctx.state.bash_quoter();
    let mut out = Vec::new();
    if !attrs.is_empty() {
        out.extend_from_slice(b"declare -");
        out.extend_from_slice(attrs.as_bytes());
        out.push(b' ');
    }
    out.extend_from_slice(name);
    if matches!(val, ParamVal::Unset) {
        if attrs.is_empty() {
            return SmallBytes::empty();
        }
        return SmallBytes::from(out);
    }
    out.push(b'=');
    if has_array_sub {
        match val {
            ParamVal::Array(elems) => {
                out.push(b'(');
                if let Some(slot) = ctx.state.core.scopes.get(sym)
                    && let Some(Value::SparseArray(map)) = slot.value.as_ref()
                {
                    for (pos, (idx, elem)) in map.iter().enumerate() {
                        if pos > 0 {
                            out.push(b' ');
                        }
                        out.extend_from_slice(format!("[{idx}]=").as_bytes());
                        quoter.double(elem.as_bytes(), &mut out);
                    }
                } else {
                    for (idx, elem) in elems.iter().enumerate() {
                        if idx > 0 {
                            out.push(b' ');
                        }
                        out.extend_from_slice(format!("[{idx}]=").as_bytes());
                        quoter.double(elem.as_bytes(), &mut out);
                    }
                }
                out.push(b')');
            }
            ParamVal::Assoc(pairs) => {
                out.push(b'(');
                for (k, v) in pairs {
                    out.push(b'[');
                    let key = k.as_bytes();
                    if quoter.needs_quotes(key) || key == b"@" {
                        quoter.double(key, &mut out);
                    } else {
                        out.extend_from_slice(key);
                    }
                    out.extend_from_slice(b"]=");
                    quoter.double(v.as_bytes(), &mut out);
                    out.push(b' ');
                }
                out.push(b')');
            }
            ParamVal::Scalar(s) => {
                quoter.value(s.as_bytes(), &mut out);
            }
            ParamVal::Unset => {}
        }
    } else {
        let s = val.to_scalar(b" ");
        quoter.value(s.as_bytes(), &mut out);
    }
    SmallBytes::from(out)
}

/// Quotes `text` with one of the methods of [`BashQuoter`].
fn quoted(text: &[u8], quote: impl FnOnce(&[u8], &mut Vec<u8>)) -> SmallBytes {
    let mut out = Vec::with_capacity(text.len() + 2);
    quote(text, &mut out);
    SmallBytes::from(out)
}

fn format_bash_kv<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    val: ParamVal,
    target_sym: Option<Symbol>,
    separate_fields: bool,
) -> ParamVal {
    let quoter = ctx.state.bash_quoter();
    if let Some(sym) = target_sym
        && let Some(slot) = ctx.state.core.scopes.get(sym)
        && let Some(Value::SparseArray(map)) = slot.value.as_ref()
    {
        let mut parts: Vec<SmallBytes> = Vec::with_capacity(map.len() * 2);
        for (&k, v) in map.iter() {
            parts.push(SmallBytes::from(k.to_string()));
            parts.push(if separate_fields {
                v.clone()
            } else {
                quoted(v.as_bytes(), |text, out| quoter.double(text, out))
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
    let is_pos_params = target_sym.is_none();
    match val {
        ParamVal::Array(elems) => {
            if is_pos_params {
                for v in elems {
                    parts.push(quoted(v.as_bytes(), |text, out| quoter.value(text, out)));
                }
                return ParamVal::Array(parts);
            }
            for (i, v) in elems.into_iter().enumerate() {
                parts.push(SmallBytes::from(i.to_string()));
                parts.push(if separate_fields {
                    v
                } else {
                    quoted(v.as_bytes(), |text, out| quoter.double(text, out))
                });
            }
        }
        ParamVal::Assoc(pairs) => {
            for (k, v) in pairs {
                let key_out = if separate_fields {
                    k
                } else {
                    let kb = k.as_bytes();
                    if quoter.needs_quotes(kb) || kb == b"@" || kb.is_empty() {
                        quoted(kb, |text, out| quoter.double(text, out))
                    } else {
                        k
                    }
                };
                parts.push(key_out);
                parts.push(if separate_fields {
                    v
                } else {
                    quoted(v.as_bytes(), |text, out| quoter.double(text, out))
                });
            }
        }
        ParamVal::Scalar(s) => {
            let _ = separate_fields;
            parts.push(quoted(s.as_bytes(), |text, out| quoter.value(text, out)));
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

/// Emits Bash's circular/max-depth nameref warning and returns global fallback (or `Unset`).
pub(crate) fn resolve_bash_nameref_cycle_expand<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: Symbol,
) -> ParamVal {
    let (is_circular, fallback) = ctx
        .state
        .core
        .scopes
        .resolve_bash_nameref_cycle_fallback(name);
    let vname = ctx
        .state
        .core
        .interner
        .try_resolve(name)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    let msg = if is_circular {
        format!("warning: {vname}: circular name reference")
    } else {
        format!(
            "warning: {vname}: maximum nameref depth ({}) exceeded",
            osh_state::MAX_NAMEREF_HOPS
        )
    };
    crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
    let Some(slot) = fallback else {
        return ParamVal::Unset;
    };
    match slot.value.as_ref() {
        None => ParamVal::Unset,
        Some(Value::Scalar(s)) => ParamVal::Scalar(s.clone()),
        Some(Value::Integer(n)) => ParamVal::Scalar(SmallBytes::from(n.to_string())),
        Some(Value::Float(f)) => ParamVal::Scalar(SmallBytes::from(f.to_string())),
        Some(Value::DenseArray(elems)) => ParamVal::Array(elems.clone()),
        Some(Value::SparseArray(map)) => ParamVal::Array(map.values().cloned().collect()),
        Some(Value::AssocArray(map)) => {
            ParamVal::Assoc(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        }
    }
}
