//! Formatting and listing helpers for `typeset -p`, `typeset -f`, `export -p`, and `readonly -p`.

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::VmError;
use rustc_hash::FxHashMap;

use crate::util::{quote_zsh_minimal, single_quote_bytes, write_all_fd, write_stderr};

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
    print_vars_with_mode(
        state,
        world,
        required,
        filter_names,
        prefix,
        PrintVarMode::Normal,
    )
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum PrintVarMode {
    Normal,
    PatternAssign,
    PatternTypes,
    PatternPrintP,
    ExplicitPrintP,
}

pub(super) fn print_vars_with_mode<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    required: VarFlags,
    filter_names: Option<&[&[u8]]>,
    prefix: &str,
    mode: PrintVarMode,
) -> Result<ExitStatus, VmError> {
    let mut visible: FxHashMap<Symbol, Option<&VarSlot>> = FxHashMap::default();
    for frame in &state.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell {
                visible.insert(slot.name, Some(slot));
            }
        }
    }
    let in_fn = state
        .scopes
        .frames
        .iter()
        .skip(2)
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }));

    let mut entries: Vec<(&[u8], &VarSlot)> = Vec::new();
    let mut status = ExitStatus::SUCCESS;

    if mode == PrintVarMode::ExplicitPrintP
        && let Some(names) = filter_names
    {
        for &want in names {
            if let Some(sym) = state.interner.lookup(want)
                && let Some(Some(slot)) = visible.get(&sym)
            {
                entries.push((want, slot));
            } else {
                write_stderr(
                    world,
                    "typeset",
                    &format!("no such variable: {}", String::from_utf8_lossy(want)),
                );
                status = ExitStatus::FAILURE;
            }
        }
    } else if matches!(
        mode,
        PrintVarMode::PatternAssign | PrintVarMode::PatternTypes | PrintVarMode::PatternPrintP
    ) && let Some(pats) = filter_names
    {
        let popts = PatternOpts {
            extended_glob: state.syntax.extended_glob,
            ksh_glob: state.syntax.ksh_glob,
            nocase: state.policy.glob_nocase,
        };
        let mut all_slots: Vec<(&[u8], &VarSlot)> = Vec::new();
        for slot in visible.into_values().flatten() {
            if !slot.flags.contains(required) {
                continue;
            }
            if let Some(name) = state.interner.try_resolve(slot.name) {
                all_slots.push((name, slot));
            }
        }
        all_slots.sort_unstable_by_key(|(name, _)| *name);
        for &pat_raw in pats {
            let pat = compile_pattern_bytes(pat_raw, popts);
            for &(name, slot) in &all_slots {
                if pat.is_match(name) && !entries.iter().any(|&(n, _)| n == name) {
                    entries.push((name, slot));
                }
            }
        }
    } else {
        for slot in visible.into_values().flatten() {
            if !slot.flags.contains(required)
                || (slot.flags.contains(VarFlags::HIDE) && mode == PrintVarMode::Normal)
            {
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
    }

    let mut out = Vec::new();
    for (name, slot) in entries {
        match mode {
            PrintVarMode::PatternAssign => format_var_assign_only(state, name, slot, &mut out),
            PrintVarMode::PatternTypes => format_var_type_words(state, name, slot, in_fn, &mut out),
            PrintVarMode::PatternPrintP | PrintVarMode::ExplicitPrintP => {
                format_typeset_p_line(state, name, slot, in_fn, &mut out);
            }
            PrintVarMode::Normal => {
                if prefix == "typeset " {
                    format_typeset_p_line(state, name, slot, in_fn, &mut out);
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
        }
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(status)
}

fn format_float_for_display(f: f64, flags: VarFlags) -> String {
    let fixed = (flags.bits() & FLOAT_FIXED_BIT) != 0;
    let prec_raw = ((flags.bits() & FLOAT_PREC_MASK) >> FLOAT_PREC_SHIFT) as usize;
    let prec = if prec_raw == 0 { 10 } else { prec_raw };
    if fixed {
        format!("{f:.prec$}")
    } else {
        let sig = prec.saturating_sub(1);
        let s = format!("{f:.sig$e}");
        // Normalize Rust `1.2e0` -> Zsh `1.2e+00`.
        if let Some((mant, exp_s)) = s.split_once('e')
            && let Ok(e) = exp_s.parse::<i32>()
        {
            return format!("{mant}e{e:+03}");
        }
        s
    }
}

fn format_var_value_rhs(val: &Value, flags: VarFlags, out: &mut Vec<u8>) {
    match val {
        Value::Integer(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::Float(f) => out.extend_from_slice(format_float_for_display(*f, flags).as_bytes()),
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

fn format_var_assign_only(_state: &ShellState, name: &[u8], slot: &VarSlot, out: &mut Vec<u8>) {
    out.extend_from_slice(name);
    if let Some(ref val) = slot.value {
        out.push(b'=');
        format_var_value_rhs(val, slot.flags, out);
    } else {
        out.extend_from_slice(b"=''");
    }
    out.push(b'\n');
}

fn format_var_type_words(
    state: &ShellState,
    name: &[u8],
    slot: &VarSlot,
    in_fn: bool,
    out: &mut Vec<u8>,
) {
    let mut words: Vec<String> = Vec::new();
    if slot.flags.contains(VarFlags::INTEGER) {
        words.push("integer".to_owned());
        if let Some(base) = decode_int_base(slot.flags) {
            words.push(base.to_string());
        }
    } else if slot.flags.contains(VarFlags::FLOAT) {
        words.push("float".to_owned());
    } else if matches!(
        slot.value,
        Some(Value::DenseArray(_) | Value::SparseArray(_))
    ) {
        words.push("array".to_owned());
    } else if matches!(slot.value, Some(Value::AssocArray(_))) {
        words.push("association".to_owned());
    }
    if in_fn && slot.flags.contains(VarFlags::LOCAL) {
        words.push("local".to_owned());
    }
    if slot.flags.contains(VarFlags::EXPORT) {
        words.push("exported".to_owned());
    }
    if slot.flags.contains(VarFlags::READONLY) {
        words.push("readonly".to_owned());
    }
    if slot.flags.contains(VarFlags::UNIQUE) {
        words.push("unique".to_owned());
    }
    if slot.flags.contains(VarFlags::UPPERCASE) {
        words.push("uppercase".to_owned());
    }
    if slot.flags.contains(VarFlags::LOWERCASE) {
        words.push("lowercase".to_owned());
    }
    if slot.flags.contains(VarFlags::LEFT_JUSTIFY) {
        words.push("left justified".to_owned());
        if slot.justify_width > 0 {
            words.push(slot.justify_width.to_string());
        }
    } else if slot.flags.contains(VarFlags::RIGHT_JUSTIFY) {
        words.push("right justified".to_owned());
        if slot.justify_width > 0 {
            words.push(slot.justify_width.to_string());
        }
    }
    if slot.flags.contains(VarFlags::TAGGED) {
        words.push("tagged".to_owned());
    }
    if let Some((peer_sym, _)) = slot.tied_peer
        && let Some(peer_name) = state.interner.try_resolve(peer_sym)
    {
        words.push("tied".to_owned());
        words.push(String::from_utf8_lossy(peer_name).into_owned());
    }
    for w in &words {
        out.extend_from_slice(w.as_bytes());
        out.push(b' ');
    }
    out.extend_from_slice(name);
    out.push(b'\n');
}

fn format_typeset_p_line(
    state: &ShellState,
    name: &[u8],
    slot: &VarSlot,
    in_fn: bool,
    out: &mut Vec<u8>,
) {
    let mut flag_str = String::new();
    let is_arr = matches!(
        slot.value,
        Some(Value::DenseArray(_) | Value::SparseArray(_))
    );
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
    } else if is_arr {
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
    if slot.flags.contains(VarFlags::LEFT_JUSTIFY) {
        flag_str.push('L');
        if slot.justify_width > 0 {
            flag_str.push_str(&slot.justify_width.to_string());
        }
    } else if slot.flags.contains(VarFlags::RIGHT_JUSTIFY) {
        flag_str.push('R');
        if slot.justify_width > 0 {
            flag_str.push_str(&slot.justify_width.to_string());
        }
    } else if slot.flags.contains(VarFlags::ZERO_FILL) {
        flag_str.push('Z');
        if slot.justify_width > 0 {
            flag_str.push_str(&slot.justify_width.to_string());
        }
    }
    if slot.flags.contains(VarFlags::EXPORT) && slot.tied_peer.is_some() {
        flag_str.push('x');
    }
    if slot.tied_peer.is_some() {
        flag_str.push('T');
    }
    if slot.flags.contains(VarFlags::EXPORT) && slot.tied_peer.is_none() {
        out.extend_from_slice(b"export ");
    } else {
        out.extend_from_slice(b"typeset ");
    }
    if in_fn && !slot.flags.contains(VarFlags::LOCAL) {
        out.extend_from_slice(b"-g ");
    }
    if !flag_str.is_empty() {
        out.push(b'-');
        out.extend_from_slice(flag_str.as_bytes());
        out.push(b' ');
    }
    if let Some((peer_sym, sep)) = slot.tied_peer
        && let Some(peer_name) = state.interner.try_resolve(peer_sym)
    {
        let (scalar_n, array_n, array_val) = if is_arr {
            (peer_name, name, slot.value.as_ref())
        } else {
            let peer_val = state
                .scopes
                .get(peer_sym, state.policy.scope_mode)
                .and_then(|s| s.value.as_ref());
            (name, peer_name, peer_val)
        };
        out.extend_from_slice(scalar_n);
        out.push(b' ');
        out.extend_from_slice(array_n);
        if let Some(av) = array_val {
            out.push(b'=');
            format_var_value_rhs(av, slot.flags, out);
        }
        if sep != b':' {
            out.push(b' ');
            if sep == 0 {
                out.extend_from_slice(b"''");
            } else {
                out.extend_from_slice(&quote_zsh_minimal(&[sep]));
            }
        }
        out.push(b'\n');
        return;
    }
    out.extend_from_slice(name);
    if let Some(ref val) = slot.value {
        out.push(b'=');
        format_var_value_rhs(val, slot.flags, out);
    } else {
        out.extend_from_slice(b"=''");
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
    host: &mut dyn osh_vm::EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if rest.len() != 2 {
        crate::util::write_stderr(world, "functions", "-c requires two arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(src_sym) = state.interner.lookup(rest[0].as_bytes()) else {
        crate::util::write_stderr(world, "functions", "no such function");
        return Ok(ExitStatus::FAILURE);
    };
    if !state.functions.contains(src_sym)
        && let Some(aspec) = state.autoloads.get(src_sym).cloned()
        && !crate::system::autoload_cmd::eager_load_autoload(
            rest[0].as_bytes(),
            src_sym,
            &aspec,
            state,
            world,
            host,
        )?
    {
        crate::util::write_stderr(
            world,
            &String::from_utf8_lossy(rest[0].as_bytes()),
            "function definition file not found",
        );
        return Ok(ExitStatus::FAILURE);
    }
    if let Some(entry) = state.functions.get(src_sym).cloned() {
        let dst_sym = state.intern(rest[1].as_bytes());
        let _ = state.functions_mut().define(
            dst_sym,
            entry.dialect,
            entry.hir.clone(),
            entry.defined_at,
            entry.source_text.clone(),
        );
        if entry.source_file.is_some() || entry.source_line > 0 {
            let _ = state.functions_mut().set_source(
                dst_sym,
                entry.source_file.clone(),
                entry.source_line,
            );
        }
        if entry.traced {
            let _ = state
                .functions_mut()
                .set_trace(dst_sym, entry.traced, entry.trace_local);
        }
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
            let lines: Vec<&str> = body.lines().collect();
            let single = lines.len() == 1;
            for line in lines {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                let l = if single {
                    l.strip_suffix(';').map(str::trim_end).unwrap_or(l)
                } else {
                    l
                };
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
