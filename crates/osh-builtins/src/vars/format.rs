//! Formatting and listing helpers for `typeset -p`, `export -p`, and `readonly -p`.

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::VmError;
use rustc_hash::FxHashMap;

pub(super) use super::funcs::list_functions;
pub(crate) use super::funcs::{
    apply_function_trace_flags, copy_function_entry, format_autoload_entry, format_function_entry,
};
use crate::util::{quote_zsh_minimal, single_quote_bytes, write_all_fd, write_builtin_stderr};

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
    BareTypeset,
    BareTypesetPlus,
    PatternAssign,
    PatternTypes,
    PatternPrintP { one_per_line: bool },
    ExplicitPrintP { one_per_line: bool },
    ExportReadonlyP { posix: bool, include_arrays: bool },
}

pub(super) fn collect_visible_slots(state: &ShellState) -> FxHashMap<Symbol, Option<&VarSlot>> {
    let active_local = state.scopes.active_local_frame_idx();
    let mut visible: FxHashMap<Symbol, Option<&VarSlot>> = FxHashMap::default();
    for (frame_idx, frame) in state.scopes.frames.iter().enumerate() {
        if let Some(ref index) = frame.index {
            for (&sym, &slot_idx) in index {
                match &frame.slots[slot_idx as usize] {
                    ScopeCell::Slot(slot)
                        if frame_idx == active_local || !slot.flags.contains(VarFlags::PRIVATE) =>
                    {
                        visible.insert(sym, Some(slot));
                    }
                    ScopeCell::Slot(_) => {}
                    ScopeCell::UnsetShadow => {
                        visible.insert(sym, None);
                    }
                    ScopeCell::Nameref { .. } => {}
                }
            }
        } else {
            for cell in &frame.slots {
                if let ScopeCell::Slot(slot) = cell
                    && (frame_idx == active_local || !slot.flags.contains(VarFlags::PRIVATE))
                {
                    visible.insert(slot.name, Some(slot));
                }
            }
        }
    }
    visible
}

pub(super) fn print_vars_with_mode<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    required: VarFlags,
    filter_names: Option<&[&[u8]]>,
    prefix: &str,
    mode: PrintVarMode,
) -> Result<ExitStatus, VmError> {
    let visible = collect_visible_slots(state);
    let in_fn = state
        .scopes
        .frames
        .iter()
        .skip(1)
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }));

    let mut entries: Vec<(&[u8], &VarSlot)> = Vec::new();
    let mut status = ExitStatus::SUCCESS;

    let synth_eval_ctx_arr = VarSlot {
        name: state
            .interner
            .lookup(b"zsh_eval_context")
            .unwrap_or(osh_core::Symbol(0)),
        value: Some(Value::DenseArray(state.eval_context.clone())),
        flags: VarFlags::ARRAY | VarFlags::READONLY | VarFlags::SPECIAL,
        tied_peer: state
            .interner
            .lookup(b"ZSH_EVAL_CONTEXT")
            .map(|s| (s, b':')),
        justify_width: 0,
    };
    let synth_eval_ctx_scalar = {
        let mut joined = Vec::new();
        for (idx, tok) in state.eval_context.iter().enumerate() {
            if idx > 0 {
                joined.push(b':');
            }
            joined.extend_from_slice(tok.as_bytes());
        }
        VarSlot {
            name: state
                .interner
                .lookup(b"ZSH_EVAL_CONTEXT")
                .unwrap_or(osh_core::Symbol(0)),
            value: Some(Value::Scalar(SmallBytes::from(joined))),
            flags: VarFlags::READONLY | VarFlags::SPECIAL,
            tied_peer: state
                .interner
                .lookup(b"zsh_eval_context")
                .map(|s| (s, b':')),
            justify_width: 0,
        }
    };

    let is_bash = state.policy.dialect == osh_core::DialectId::Bash;
    let mut out = Vec::new();
    if let PrintVarMode::ExplicitPrintP { .. } = mode
        && let Some(names) = filter_names
    {
        for &want in names {
            if matches!(want, b"zsh_eval_context" | b"ZSH_EVAL_CONTEXT") {
                continue;
            }
            if is_bash
                && let Some(sym) = state.interner.lookup(want)
                && let Some((target, sub, flags)) = state
                    .scopes
                    .lookup_nameref_direct(sym, state.policy.scope_mode)
            {
                super::bash_format::format_bash_declare_p_nameref(
                    state, want, target, sub, flags, &mut out,
                );
                continue;
            }
            if let Some(sym) = state.interner.lookup(want)
                && let Some(Some(slot)) = visible.get(&sym)
            {
                if is_bash {
                    super::bash_format::format_bash_declare_p_slot(want, slot, &mut out);
                } else {
                    entries.push((want, slot));
                }
            } else {
                write_builtin_stderr(
                    state,
                    world,
                    if is_bash { "declare" } else { "typeset" },
                    &format!("no such variable: {}", String::from_utf8_lossy(want)),
                );
                status = ExitStatus::FAILURE;
            }
        }
    } else if matches!(
        mode,
        PrintVarMode::PatternAssign
            | PrintVarMode::PatternTypes
            | PrintVarMode::PatternPrintP { .. }
    ) && let Some(pats) = filter_names
    {
        let popts = PatternOpts {
            extended_glob: state.syntax.extended_glob,
            ksh_glob: state.syntax.ksh_glob,
            nocase: state.policy.glob_nocase,
        };
        let has_eval_ctx_arr = state
            .interner
            .lookup(b"zsh_eval_context")
            .is_some_and(|sym| visible.contains_key(&sym));
        let has_eval_ctx_scalar = state
            .interner
            .lookup(b"ZSH_EVAL_CONTEXT")
            .is_some_and(|sym| visible.contains_key(&sym));
        let mut all_slots: Vec<(&[u8], &VarSlot)> = Vec::new();
        for slot in visible.into_values().flatten() {
            if !slot.flags.contains(required) {
                continue;
            }
            if let Some(name) = state.interner.try_resolve(slot.name) {
                all_slots.push((name, slot));
            }
        }
        if !has_eval_ctx_arr
            && synth_eval_ctx_arr.flags.contains(required)
            && !all_slots.iter().any(|&(n, _)| n == b"zsh_eval_context")
        {
            all_slots.push((b"zsh_eval_context", &synth_eval_ctx_arr));
        }
        if !has_eval_ctx_scalar
            && synth_eval_ctx_scalar.flags.contains(required)
            && !all_slots.iter().any(|&(n, _)| n == b"ZSH_EVAL_CONTEXT")
        {
            all_slots.push((b"ZSH_EVAL_CONTEXT", &synth_eval_ctx_scalar));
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
            if !slot.flags.contains(required) {
                continue;
            }
            if slot.flags.contains(VarFlags::HIDE) && mode == PrintVarMode::Normal {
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

    for (name, slot) in entries {
        match mode {
            PrintVarMode::PatternAssign => format_var_assign_only(state, name, slot, &mut out),
            PrintVarMode::PatternTypes | PrintVarMode::BareTypesetPlus => {
                format_var_type_words(state, name, slot, in_fn, false, &mut out);
            }
            PrintVarMode::BareTypeset => {
                let show_val = !slot.flags.contains(VarFlags::HIDE) && slot.value.is_some();
                format_var_type_words(state, name, slot, in_fn, show_val, &mut out);
            }
            PrintVarMode::PatternPrintP { one_per_line }
            | PrintVarMode::ExplicitPrintP { one_per_line } => {
                if is_bash {
                    super::bash_format::format_bash_declare_p_slot(name, slot, &mut out);
                } else {
                    format_typeset_p_line(state, name, slot, in_fn, one_per_line, false, &mut out);
                }
            }
            PrintVarMode::ExportReadonlyP {
                posix,
                include_arrays,
            } => {
                format_export_readonly_p(
                    state,
                    name,
                    slot,
                    in_fn,
                    ExportPrintOpts {
                        prefix,
                        posix,
                        include_arrays,
                    },
                    &mut out,
                );
            }
            PrintVarMode::Normal => {
                if prefix == "typeset " {
                    format_typeset_p_line(state, name, slot, in_fn, false, false, &mut out);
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

struct ExportPrintOpts<'a> {
    prefix: &'a str,
    posix: bool,
    include_arrays: bool,
}

fn format_export_readonly_p(
    state: &ShellState,
    name: &[u8],
    slot: &VarSlot,
    in_fn: bool,
    opts: ExportPrintOpts<'_>,
    out: &mut Vec<u8>,
) {
    let is_arr = match slot.value {
        Some(Value::DenseArray(_) | Value::SparseArray(_)) => true,
        Some(_) => false,
        None => slot.flags.contains(VarFlags::ARRAY),
    };
    let is_assoc = match slot.value {
        Some(Value::AssocArray(_)) => true,
        Some(_) => false,
        None => slot.flags.contains(VarFlags::ASSOC),
    };
    if opts.posix {
        if is_assoc || (is_arr && !opts.include_arrays) {
            return;
        }
        out.extend_from_slice(opts.prefix.as_bytes());
        out.extend_from_slice(name);
        if let Some(ref val) = slot.value {
            out.push(b'=');
            format_var_value_rhs(val, slot.flags, false, out);
        }
        out.push(b'\n');
        return;
    }
    format_typeset_p_line(state, name, slot, in_fn, false, true, out);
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
        if let Some((mant, exp_s)) = s.split_once('e')
            && let Ok(e) = exp_s.parse::<i32>()
        {
            return format!("{mant}e{e:+03}");
        }
        s
    }
}

pub(super) fn format_var_value_rhs(
    val: &Value,
    flags: VarFlags,
    one_per_line: bool,
    out: &mut Vec<u8>,
) {
    match val {
        Value::Integer(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::Float(f) => out.extend_from_slice(format_float_for_display(*f, flags).as_bytes()),
        Value::Scalar(s) => out.extend_from_slice(&quote_zsh_minimal(s.as_bytes())),
        Value::DenseArray(elems) => {
            if elems.is_empty() {
                out.extend_from_slice(b"()");
                return;
            }
            let (open, pre, sep): (&[u8], &[u8], u8) = if one_per_line {
                (b"(\n", b"  ", b'\n')
            } else {
                (b"( ", b"", b' ')
            };
            out.extend_from_slice(open);
            for elem in elems {
                out.extend_from_slice(pre);
                out.extend_from_slice(&quote_zsh_minimal(elem.as_bytes()));
                out.push(sep);
            }
            out.push(b')');
        }
        Value::SparseArray(map) => {
            if map.is_empty() {
                out.extend_from_slice(b"()");
                return;
            }
            let (open, pre, sep): (&[u8], &[u8], u8) = if one_per_line {
                (b"(\n", b"  ", b'\n')
            } else {
                (b"( ", b"", b' ')
            };
            out.extend_from_slice(open);
            for elem in map.values() {
                out.extend_from_slice(pre);
                out.extend_from_slice(&quote_zsh_minimal(elem.as_bytes()));
                out.push(sep);
            }
            out.push(b')');
        }
        Value::AssocArray(map) => {
            if map.is_empty() {
                out.extend_from_slice(b"()");
                return;
            }
            let mut pairs: Vec<(&SmallBytes, &SmallBytes)> = map.iter().collect();
            pairs.sort_unstable_by_key(|(k, _)| *k);
            let (open, pre, sep): (&[u8], &[u8], u8) = if one_per_line {
                (b"(\n", b"  [", b'\n')
            } else {
                (b"( ", b"[", b' ')
            };
            out.extend_from_slice(open);
            for (k, v) in pairs {
                out.extend_from_slice(pre);
                out.extend_from_slice(&quote_zsh_minimal(k.as_bytes()));
                out.extend_from_slice(b"]=");
                out.extend_from_slice(&quote_zsh_minimal(v.as_bytes()));
                out.push(sep);
            }
            out.push(b')');
        }
    }
}

pub(super) fn format_var_assign_only(
    _state: &ShellState,
    name: &[u8],
    slot: &VarSlot,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(name);
    if let Some(ref val) = slot.value {
        out.push(b'=');
        format_var_value_rhs(val, slot.flags, false, out);
    } else {
        out.extend_from_slice(b"=''");
    }
    out.push(b'\n');
}

fn visible_tied_peer(state: &ShellState, name: &[u8], slot: &VarSlot) -> Option<(Symbol, u8)> {
    let (peer_sym, sep) = slot.tied_peer?;
    if super::tied::is_posix_sh_startup_emulation(state)
        && let Some((expected_peer, true)) = super::tied::special_tied_peer(name)
        && state.interner.try_resolve(peer_sym) == Some(expected_peer)
    {
        return None;
    }
    Some((peer_sym, sep))
}

fn format_var_type_words(
    state: &ShellState,
    name: &[u8],
    slot: &VarSlot,
    in_fn: bool,
    with_value: bool,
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
    ) || (slot.value.is_none() && slot.flags.contains(VarFlags::ARRAY))
    {
        words.push("array".to_owned());
    } else if matches!(slot.value, Some(Value::AssocArray(_)))
        || (slot.value.is_none() && slot.flags.contains(VarFlags::ASSOC))
    {
        words.push("association".to_owned());
    }
    if in_fn && slot.flags.contains(VarFlags::LOCAL) {
        words.push("local".to_owned());
    }
    if slot.flags.contains(VarFlags::READONLY) {
        words.push("readonly".to_owned());
    }
    if in_fn && slot.flags.contains(VarFlags::LOCAL) && slot.flags.contains(VarFlags::EXPORT) {
        words.push("exported".to_owned());
    }
    for (flag, label) in [
        (VarFlags::UNIQUE, "unique"),
        (VarFlags::UPPERCASE, "uppercase"),
        (VarFlags::LOWERCASE, "lowercase"),
    ] {
        if slot.flags.contains(flag) {
            words.push(label.to_owned());
        }
    }
    for (flag, label) in [
        (VarFlags::LEFT_JUSTIFY, "left justified"),
        (VarFlags::RIGHT_JUSTIFY, "right justified"),
    ] {
        if slot.flags.contains(flag) {
            words.push(label.to_owned());
            if slot.justify_width > 0 {
                words.push(slot.justify_width.to_string());
            }
            break;
        }
    }
    if slot.flags.contains(VarFlags::TAGGED) {
        words.push("tagged".to_owned());
    }
    if let Some((peer_sym, _)) = visible_tied_peer(state, name, slot)
        && let Some(peer_name) = state.interner.try_resolve(peer_sym)
    {
        words.push("tied".to_owned());
        words.push(String::from_utf8_lossy(peer_name).into_owned());
    } else if name == b"zsh_eval_context" {
        words.push("tied".to_owned());
        words.push("ZSH_EVAL_CONTEXT".to_owned());
    } else if name == b"ZSH_EVAL_CONTEXT" {
        words.push("tied".to_owned());
        words.push("zsh_eval_context".to_owned());
    }
    for w in &words {
        out.extend_from_slice(w.as_bytes());
        out.push(b' ');
    }
    out.extend_from_slice(name);
    if with_value && let Some(ref val) = slot.value {
        out.push(b'=');
        format_var_value_rhs(val, slot.flags, false, out);
    }
    out.push(b'\n');
}

fn format_typeset_p_line(
    state: &ShellState,
    name: &[u8],
    slot: &VarSlot,
    in_fn: bool,
    one_per_line: bool,
    prefer_local_kw: bool,
    out: &mut Vec<u8>,
) {
    let mut flag_str = String::new();
    let is_arr = match slot.value {
        Some(Value::DenseArray(_) | Value::SparseArray(_)) => true,
        Some(_) => false,
        None => slot.flags.contains(VarFlags::ARRAY),
    };
    let is_assoc = match slot.value {
        Some(Value::AssocArray(_)) => true,
        Some(_) => false,
        None => slot.flags.contains(VarFlags::ASSOC),
    };
    let active_local = state.scopes.active_local_frame_idx();
    let in_current_frame = active_local > 0
        && state.scopes.frames[active_local]
            .find_slot(slot.name)
            .is_some();
    let is_local = slot.flags.contains(VarFlags::LOCAL) && in_current_frame;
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
    } else if is_assoc {
        flag_str.push('A');
    }
    for (flag, ch) in [
        (VarFlags::READONLY, 'r'),
        (VarFlags::UNIQUE, 'U'),
        (VarFlags::LOWERCASE, 'l'),
        (VarFlags::UPPERCASE, 'u'),
    ] {
        if slot.flags.contains(flag) {
            flag_str.push(ch);
        }
    }
    for (flag, ch) in [
        (VarFlags::LEFT_JUSTIFY, 'L'),
        (VarFlags::RIGHT_JUSTIFY, 'R'),
        (VarFlags::ZERO_FILL, 'Z'),
    ] {
        if slot.flags.contains(flag) {
            flag_str.push(ch);
            if slot.justify_width > 0 {
                flag_str.push_str(&slot.justify_width.to_string());
            }
            break;
        }
    }

    let use_export_kw = slot.flags.contains(VarFlags::EXPORT)
        && !is_local
        && (!prefer_local_kw || (!is_arr && !is_assoc));
    let use_local_kw = in_fn && is_local && slot.flags.contains(VarFlags::EXPORT);

    if slot.flags.contains(VarFlags::EXPORT) && !use_export_kw {
        flag_str.push('x');
    }
    let tied_peer = visible_tied_peer(state, name, slot);
    if tied_peer.is_some() {
        flag_str.push('T');
    }

    if use_export_kw {
        out.extend_from_slice(b"export ");
    } else if use_local_kw {
        out.extend_from_slice(b"local ");
    } else {
        out.extend_from_slice(b"typeset ");
    }
    if in_fn && !is_local && !use_export_kw {
        out.extend_from_slice(b"-g ");
    }
    if !flag_str.is_empty() {
        out.push(b'-');
        out.extend_from_slice(flag_str.as_bytes());
        out.push(b' ');
    }
    if let Some((peer_sym, sep)) = tied_peer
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
            format_var_value_rhs(av, slot.flags, one_per_line, out);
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
        format_var_value_rhs(val, slot.flags, one_per_line, out);
    }
    out.push(b'\n');
}
