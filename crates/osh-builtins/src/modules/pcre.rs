//! `zsh/pcre` module builtins (`pcre_compile`, `pcre_study`, `pcre_match`).

use std::cell::RefCell;

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use regex::bytes::{Regex, RegexBuilder};

use crate::flags::FlagParser;
use crate::util::{is_utf8_locale, is_valid_ident, parse_int_arg, write_stderr};

const PCRE_SPEC_VAR: &str = "__osh_pcre_spec";

const FLAG_ANCHORED: u8 = 1 << 0;
const FLAG_CASELESS: u8 = 1 << 1;
const FLAG_MULTILINE: u8 = 1 << 2;
const FLAG_EXTENDED: u8 = 1 << 3;
const FLAG_DOTALL: u8 = 1 << 4;

struct CachedPcre {
    flags: u8,
    unicode: bool,
    pattern: Vec<u8>,
    regex: Regex,
}

thread_local! {
    static PCRE_CACHE: RefCell<Option<CachedPcre>> = const { RefCell::new(None) };
}

/// `pcre_compile [-aimxs] [--] PCRE`
pub(crate) fn builtin_pcre_compile<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut flags = 0u8;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' => flags |= FLAG_ANCHORED,
            b'i' => flags |= FLAG_CASELESS,
            b'm' => flags |= FLAG_MULTILINE,
            b'x' => flags |= FLAG_EXTENDED,
            b's' => flags |= FLAG_DOTALL,
            _ => return Ok(fp.bad_option(world, "pcre_compile", c)),
        }
    }
    let rest = fp.rest();
    let [pat] = rest else {
        let msg = if rest.is_empty() {
            "not enough arguments"
        } else {
            "too many arguments"
        };
        write_stderr(world, "pcre_compile", msg);
        return Ok(ExitStatus::FAILURE);
    };

    let unicode = is_utf8_locale(state);
    let re = match compile_pcre_regex(flags, pat.as_bytes(), unicode) {
        Ok(re) => re,
        Err(err) => {
            write_stderr(world, "pcre_compile", &err);
            return Ok(ExitStatus::FAILURE);
        }
    };

    store_pcre_spec(state, flags, pat.as_bytes())?;
    PCRE_CACHE.with(|cell| {
        *cell.borrow_mut() = Some(CachedPcre {
            flags,
            unicode,
            pattern: pat.as_bytes().to_vec(),
            regex: re,
        });
    });
    Ok(ExitStatus::SUCCESS)
}

/// `pcre_study`
pub(crate) fn builtin_pcre_study<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !args.is_empty() {
        write_stderr(world, "pcre_study", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }
    if load_pcre_spec(state).is_none() {
        write_stderr(
            world,
            "pcre_study",
            "no pattern has been compiled for study",
        );
        return Ok(ExitStatus::FAILURE);
    }
    Ok(ExitStatus::SUCCESS)
}

/// `pcre_match [-v var] [-a arr] [-n offset] [-b] [--] string`
pub(crate) fn builtin_pcre_match<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut match_var: SmallBytes = SmallBytes::from("MATCH");
    let mut submatch_arr: SmallBytes = SmallBytes::from("match");
    let mut offset: usize = 0;
    let mut want_offsets = false;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'v' => match fp.take_arg_or_err(world, "pcre_match", b'v') {
                Ok(v) => match_var = SmallBytes::from_slice(v),
                Err(st) => return Ok(st),
            },
            b'a' => match fp.take_arg_or_err(world, "pcre_match", b'a') {
                Ok(v) => submatch_arr = SmallBytes::from_slice(v),
                Err(st) => return Ok(st),
            },
            b'n' => match fp.take_arg_or_err(world, "pcre_match", b'n') {
                Ok(v) => match parse_int_arg(v) {
                    Some(n) if n >= 0 => offset = n as usize,
                    _ => {
                        write_stderr(world, "pcre_match", "invalid offset");
                        return Ok(ExitStatus::FAILURE);
                    }
                },
                Err(st) => return Ok(st),
            },
            b'b' => want_offsets = true,
            _ => return Ok(fp.bad_option(world, "pcre_match", c)),
        }
    }

    let rest = fp.rest();
    let [subject] = rest else {
        let msg = if rest.is_empty() {
            "not enough arguments"
        } else {
            "too many arguments"
        };
        write_stderr(world, "pcre_match", msg);
        return Ok(ExitStatus::FAILURE);
    };

    if !is_valid_ident(match_var.as_bytes()) || !is_valid_ident(submatch_arr.as_bytes()) {
        write_stderr(world, "pcre_match", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }

    let Some((flags, pattern)) = load_pcre_spec(state) else {
        write_stderr(world, "pcre_match", "no pattern has been compiled");
        return Ok(ExitStatus::FAILURE);
    };

    let haystack = subject.as_bytes();
    if offset > haystack.len() {
        return Ok(ExitStatus::FAILURE);
    }

    let unicode = is_utf8_locale(state);
    let regex = match get_or_compile_pcre(flags, &pattern, unicode) {
        Ok(re) => re,
        Err(err) => {
            write_stderr(world, "pcre_match", &err);
            return Ok(ExitStatus::FAILURE);
        }
    };

    let anchored = (flags & FLAG_ANCHORED) != 0;
    let (caps_opt, base_offset) = if anchored {
        (regex.captures(&haystack[offset..]), offset)
    } else {
        (regex.captures_at(haystack, offset), 0)
    };

    let Some(caps) = caps_opt else {
        return Ok(ExitStatus::FAILURE);
    };

    let Some(whole) = caps.get(0) else {
        return Ok(ExitStatus::FAILURE);
    };

    let whole_bytes = SmallBytes::from_slice(whole.as_bytes());
    let last_group = (1..caps.len())
        .rev()
        .find(|&idx| caps.get(idx).is_some())
        .unwrap_or(0);
    let mut submatches = Vec::with_capacity(last_group);
    for idx in 1..=last_group {
        let val = caps
            .get(idx)
            .map_or_else(SmallBytes::empty, |m| SmallBytes::from_slice(m.as_bytes()));
        submatches.push(val);
    }

    let policy = state.policy.clone();
    let var_sym = state.intern(match_var.as_bytes());
    let arr_sym = state.intern(submatch_arr.as_bytes());
    state.scopes.set_var(
        var_sym,
        Value::Scalar(whole_bytes),
        AssignScope::Default,
        &policy,
    )?;
    state.scopes.set_var(
        arr_sym,
        Value::DenseArray(submatches),
        AssignScope::Default,
        &policy,
    )?;

    if want_offsets {
        let start = base_offset + whole.start();
        let end = base_offset + whole.end();
        let op_sym = state.intern_str("ZPCRE_OP");
        state.scopes.set_var(
            op_sym,
            Value::Scalar(SmallBytes::from(format!("{start} {end}"))),
            AssignScope::Default,
            &policy,
        )?;
    }

    Ok(ExitStatus::SUCCESS)
}

fn get_or_compile_pcre(flags: u8, pattern: &[u8], unicode: bool) -> Result<Regex, String> {
    if let Some(cached) = PCRE_CACHE.with(|cell| {
        cell.borrow().as_ref().and_then(|c| {
            (c.flags == flags && c.unicode == unicode && c.pattern.as_slice() == pattern)
                .then(|| c.regex.clone())
        })
    }) {
        return Ok(cached);
    }
    let re = compile_pcre_regex(flags, pattern, unicode)?;
    PCRE_CACHE.with(|cell| {
        *cell.borrow_mut() = Some(CachedPcre {
            flags,
            unicode,
            pattern: pattern.to_vec(),
            regex: re.clone(),
        });
    });
    Ok(re)
}

fn compile_pcre_regex(flags: u8, pattern: &[u8], unicode: bool) -> Result<Regex, String> {
    let raw_str =
        std::str::from_utf8(pattern).map_err(|_| "invalid UTF-8 in PCRE pattern".to_owned())?;
    let translated = translate_pcre_escapes(raw_str);
    let effective = if (flags & FLAG_ANCHORED) != 0 {
        format!("\\A(?:{translated})")
    } else {
        translated.into_owned()
    };
    RegexBuilder::new(&effective)
        .unicode(unicode)
        .case_insensitive((flags & FLAG_CASELESS) != 0)
        .multi_line((flags & FLAG_MULTILINE) != 0)
        .ignore_whitespace((flags & FLAG_EXTENDED) != 0)
        .dot_matches_new_line((flags & FLAG_DOTALL) != 0)
        .build()
        .map_err(|e| format!("failed to compile PCRE: {e}"))
}

fn translate_pcre_escapes(pat: &str) -> std::borrow::Cow<'_, str> {
    if !pat.contains("\\0") {
        return std::borrow::Cow::Borrowed(pat);
    }
    let bytes = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push_str("\\\\");
                    i += 2;
                    continue;
                }
                b'0' => {
                    out.push_str("\\x00");
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(ch) = pat[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    std::borrow::Cow::Owned(out)
}

fn store_pcre_spec(state: &mut ShellState, flags: u8, pattern: &[u8]) -> Result<(), VmError> {
    let sym = state.intern_str(PCRE_SPEC_VAR);
    let mut encoded = Vec::with_capacity(1 + pattern.len());
    encoded.push(flags);
    encoded.extend_from_slice(pattern);
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(encoded)),
        AssignScope::Global,
        &policy,
    )?;
    if let Some(fi) = state.scopes.frames.first_mut()
        && let Some(si) = fi.find_slot(sym)
        && let ScopeCell::Slot(ref mut slot) = fi.slots[si]
    {
        slot.flags |= VarFlags::HIDE;
    }
    Ok(())
}

fn load_pcre_spec(state: &ShellState) -> Option<(u8, Vec<u8>)> {
    let sym = state.interner.lookup(PCRE_SPEC_VAR.as_bytes())?;
    let frame = state.scopes.frames.first()?;
    let si = frame.find_slot(sym)?;
    let ScopeCell::Slot(slot) = &frame.slots[si] else {
        return None;
    };
    let Some(Value::Scalar(ref raw)) = slot.value else {
        return None;
    };
    let (&flags, pat) = raw.as_bytes().split_first()?;
    Some((flags, pat.to_vec()))
}
