//! Formatting and listing helpers for `typeset -p`, `typeset -f`, `export -p`, and `readonly -p`.

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_state::{ScopeCell, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::VmError;
use rustc_hash::FxHashMap;

use crate::util::{quote_zsh_minimal, single_quote_bytes, write_all_fd};

/// Bit shift inside `VarFlags` storing Zsh integer output radix (`2..=36`, `0` = base 10).
pub(super) const INT_BASE_SHIFT: u32 = 16;
pub(super) const INT_BASE_MASK: u32 = 0x3f << INT_BASE_SHIFT;
/// Bit 22 inside `VarFlags`: `1` = fixed-point `typeset -F`, `0` = scientific `typeset -E`.
pub(super) const FLOAT_FIXED_BIT: u32 = 1 << 22;
/// Bits 23..28 inside `VarFlags`: Zsh float precision (`1..=63`, `0` = default 10).
pub(super) const FLOAT_PREC_SHIFT: u32 = 23;
pub(super) const FLOAT_PREC_MASK: u32 = 0x3f << FLOAT_PREC_SHIFT;

pub(super) fn encode_float_fmt(fixed: bool, prec: Option<u8>) -> VarFlags {
    let mut bits = if fixed { FLOAT_FIXED_BIT } else { 0 };
    if let Some(p) = prec {
        bits |= (u32::from(p.min(63)) & 0x3f) << FLOAT_PREC_SHIFT;
    }
    VarFlags::from_bits_retain(bits)
}

pub(super) fn encode_int_base(base: u8) -> VarFlags {
    let b = if (2..=36).contains(&base) && base != 10 {
        u32::from(base)
    } else {
        0
    };
    VarFlags::from_bits_retain((b & 0x3f) << INT_BASE_SHIFT)
}

pub(super) fn decode_int_base(flags: VarFlags) -> Option<u8> {
    let base = ((flags.bits() & INT_BASE_MASK) >> INT_BASE_SHIFT) as u8;
    ((2..=36).contains(&base) && base != 10).then_some(base)
}

pub(crate) fn print_vars_matching<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    required: VarFlags,
    filter_names: Option<&[&[u8]]>,
    prefix: &str,
) -> Result<ExitStatus, VmError> {
    let mut visible: FxHashMap<Symbol, Option<&VarSlot>> = FxHashMap::default();
    for frame in &state.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell {
                visible.insert(slot.name, Some(slot));
            }
        }
    }
    let mut entries: Vec<(&[u8], &VarSlot)> = Vec::new();
    for slot in visible.into_values().flatten() {
        if !slot.flags.contains(required) || slot.flags.contains(VarFlags::HIDE) {
            continue;
        }
        let Some(name) = state.interner.try_resolve(slot.name) else {
            continue;
        };
        if let Some(names) = filter_names
            && !names.contains(&name)
        {
            continue;
        }
        entries.push((name, slot));
    }
    entries.sort_unstable_by_key(|(name, _)| *name);

    let mut out = Vec::new();
    for (name, slot) in entries {
        if prefix == "typeset " {
            format_typeset_p_line(name, slot, &mut out);
        } else {
            out.extend_from_slice(prefix.as_bytes());
            out.extend_from_slice(name);
            if let Some(ref val) = slot.value {
                out.push(b'=');
                let scalar = val.to_scalar_bytes(b' ');
                out.extend_from_slice(&single_quote_bytes(scalar.as_bytes()));
            }
            out.push(b'\n');
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn format_typeset_p_line(name: &[u8], slot: &VarSlot, out: &mut Vec<u8>) {
    let mut flag_str = String::new();
    if slot.flags.contains(VarFlags::INTEGER) {
        flag_str.push('i');
        if let Some(base) = decode_int_base(slot.flags) {
            flag_str.push_str(&base.to_string());
        }
    } else if slot.flags.contains(VarFlags::FLOAT) {
        if (slot.flags.bits() & FLOAT_FIXED_BIT) != 0 {
            flag_str.push('F');
        } else {
            flag_str.push('E');
        }
    } else if matches!(
        slot.value,
        Some(Value::DenseArray(_) | Value::SparseArray(_))
    ) {
        flag_str.push('a');
    } else if matches!(slot.value, Some(Value::AssocArray(_))) {
        flag_str.push('A');
    }
    if slot.flags.contains(VarFlags::READONLY) {
        flag_str.push('r');
    }
    if slot.flags.contains(VarFlags::UNIQUE) {
        flag_str.push('U');
    }
    if slot.flags.contains(VarFlags::LOWERCASE) {
        flag_str.push('l');
    }
    if slot.flags.contains(VarFlags::UPPERCASE) {
        flag_str.push('u');
    }
    if slot.flags.contains(VarFlags::EXPORT) {
        out.extend_from_slice(b"export ");
    } else {
        out.extend_from_slice(b"typeset ");
    }
    if !flag_str.is_empty() {
        out.push(b'-');
        out.extend_from_slice(flag_str.as_bytes());
        out.push(b' ');
    }
    out.extend_from_slice(name);
    if let Some(ref val) = slot.value {
        out.push(b'=');
        match val {
            Value::Integer(n) => out.extend_from_slice(n.to_string().as_bytes()),
            Value::Float(f) => out.extend_from_slice(format!("{f}").as_bytes()),
            Value::Scalar(s) => out.extend_from_slice(&quote_zsh_minimal(s.as_bytes())),
            Value::DenseArray(elems) => {
                if elems.is_empty() {
                    out.extend_from_slice(b"()");
                } else {
                    out.extend_from_slice(b"( ");
                    for elem in elems {
                        out.extend_from_slice(&quote_zsh_minimal(elem.as_bytes()));
                        out.push(b' ');
                    }
                    out.push(b')');
                }
            }
            Value::SparseArray(map) => {
                out.extend_from_slice(b"( ");
                for elem in map.values() {
                    out.extend_from_slice(&quote_zsh_minimal(elem.as_bytes()));
                    out.push(b' ');
                }
                out.push(b')');
            }
            Value::AssocArray(map) => {
                let mut pairs: Vec<(&SmallBytes, &SmallBytes)> = map.iter().collect();
                pairs.sort_unstable_by_key(|(k, _)| *k);
                out.extend_from_slice(b"( ");
                for (k, v) in pairs {
                    out.push(b'[');
                    out.extend_from_slice(k.as_bytes());
                    out.extend_from_slice(b"]=");
                    out.extend_from_slice(&quote_zsh_minimal(v.as_bytes()));
                    out.push(b' ');
                }
                out.push(b')');
            }
        }
    }
    out.push(b'\n');
}

pub(super) fn list_functions<W: OsWorld>(
    names: &[SmallBytes],
    names_only: bool,
    pattern_mode: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut list: Vec<&[u8]> = Vec::new();
    if names.is_empty() || pattern_mode {
        let mut all_names: Vec<&[u8]> = Vec::new();
        for (&sym, _) in state.functions.iter() {
            if let Some(n) = state.interner.try_resolve(sym) {
                all_names.push(n);
            }
        }
        for (&sym, _) in state.autoloads.iter() {
            if !state.functions.contains(sym)
                && let Some(n) = state.interner.try_resolve(sym)
            {
                all_names.push(n);
            }
        }
        all_names.sort_unstable();
        if pattern_mode && !names.is_empty() {
            let pat_opts = osh_pattern::PatternOpts {
                extended_glob: state.syntax.extended_glob,
                ksh_glob: state.syntax.ksh_glob,
                nocase: state.policy.glob_nocase,
            };
            for pat_arg in names {
                let pat = osh_pattern::compile_pattern_bytes(pat_arg.as_bytes(), pat_opts);
                for &n in &all_names {
                    if pat.is_match(n) {
                        list.push(n);
                    }
                }
            }
        } else {
            list = all_names;
        }
    } else {
        for n in names {
            if let Some(sym) = state.interner.lookup(n.as_bytes())
                && (state.functions.contains(sym) || state.autoloads.contains(sym))
            {
                list.push(n.as_bytes());
            } else {
                return Ok(ExitStatus::FAILURE);
            }
        }
    }
    let mut out = Vec::new();
    for n in list {
        if names_only {
            out.extend_from_slice(n);
            out.push(b'\n');
        } else if let Some(sym) = state.interner.lookup(n)
            && let Some(entry) = state.functions.get(sym)
        {
            format_function_entry(n, entry, None, &mut out);
        } else {
            out.extend_from_slice(n);
            out.extend_from_slice(b" () {\n\t# undefined\n\tbuiltin autoload -X\n}\n");
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// Applies `-t`/`+t`/`-T`/`+T` tracing flags to named functions (`functions` / `typeset -f`).
pub(crate) fn apply_function_trace_flags(
    names: &[SmallBytes],
    trace_t: Option<bool>,
    trace_cap_t: Option<bool>,
    state: &mut ShellState,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for name in names {
        let Some(sym) = state.interner.lookup(name.as_bytes()) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        if let Some(entry) = state.functions.get(sym).cloned() {
            let mut traced = entry.traced;
            let mut trace_local = entry.trace_local;
            if let Some(on) = trace_t {
                if on {
                    traced = true;
                } else {
                    traced = false;
                    trace_local = false;
                }
            }
            if let Some(on) = trace_cap_t {
                if on {
                    traced = true;
                    trace_local = true;
                } else {
                    traced = false;
                    trace_local = false;
                }
            }
            let _ = state.functions_mut().set_trace(sym, traced, trace_local);
        } else {
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// Copies a function or autoload definition (`functions -c src dst`).
pub(crate) fn copy_function_entry<W: OsWorld>(
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if rest.len() != 2 {
        crate::util::write_stderr(world, "functions", "-c requires two arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(src_sym) = state.interner.lookup(rest[0].as_bytes()) else {
        crate::util::write_stderr(world, "functions", "no such function");
        return Ok(ExitStatus::FAILURE);
    };
    if let Some(entry) = state.functions.get(src_sym).cloned() {
        let dst_sym = state.intern(rest[1].as_bytes());
        let _ = state.functions_mut().define(
            dst_sym,
            entry.dialect,
            entry.hir.clone(),
            entry.defined_at,
            entry.source_text.clone(),
        );
        if entry.traced {
            let _ = state
                .functions_mut()
                .set_trace(dst_sym, entry.traced, entry.trace_local);
        }
        return Ok(ExitStatus::SUCCESS);
    }
    if let Some(aspec) = state.autoloads.get(src_sym).copied() {
        let dst_sym = state.intern(rest[1].as_bytes());
        state.autoloads.register(dst_sym, aspec);
        return Ok(ExitStatus::SUCCESS);
    }
    crate::util::write_stderr(world, "functions", "no such function");
    Ok(ExitStatus::FAILURE)
}

/// Formats a shell function definition for `functions`, `typeset -f`, and `which`.
pub(crate) fn format_function_entry(
    name: &[u8],
    entry: &osh_state::FunctionEntry,
    tab_spaces: Option<usize>,
    out: &mut Vec<u8>,
) {
    let indent_str: String = match tab_spaces {
        Some(n) => " ".repeat(n),
        None => "\t".to_owned(),
    };
    let indent = indent_str.as_bytes();
    out.extend_from_slice(name);
    out.extend_from_slice(b" () {\n");
    if entry.traced {
        out.extend_from_slice(indent);
        out.extend_from_slice(b"# traced\n");
    }
    if let Some(ref src) = entry.source_text {
        let trimmed = src.trim();
        let body = if trimmed.starts_with('{') && trimmed.ends_with('}') {
            trimmed[1..trimmed.len() - 1].trim()
        } else {
            trimmed
        };
        if !body.is_empty() {
            for line in body.lines() {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                out.extend_from_slice(indent);
                out.extend_from_slice(l.as_bytes());
                out.push(b'\n');
            }
        }
    } else {
        out.extend_from_slice(indent);
        out.extend_from_slice(b"# function\n");
    }
    out.extend_from_slice(b"}\n");
}
