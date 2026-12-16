//! Variable declaration builtins (`export`, `readonly`, `local`, `typeset`, `declare`,
//! `integer`, `float`) plus option and emulation re-exports.

mod apply;
mod emulate;
pub(crate) mod format;
mod funcs;
mod opts;
mod tied;

pub(crate) use emulate::builtin_emulate;
pub(crate) use opts::{
    builtin_set, builtin_setopt, builtin_shift, builtin_unfunction, builtin_unset, builtin_unsetopt,
};

use apply::{
    GLOBAL_FRAME_IDX, apply_typeset_pattern_decl, apply_typeset_subscript, local_frame_idx,
    parse_opt_num, split_name_val, update_slot_flags,
};
pub(super) use format::print_vars_matching;
use format::{
    FLOAT_FIXED_BIT, FLOAT_PREC_MASK, INT_BASE_MASK, PrintVarMode, encode_float_fmt,
    encode_int_base, format_var_assign_only, list_functions, print_vars_with_mode,
};
use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;
use tied::{ensure_special_tied_initialized, handle_tied_typeset};

use crate::util::{eval_arith_int_arg, is_valid_ident, parse_int_arg, write_all_fd, write_stderr};

#[derive(Default)]
pub(super) struct TypesetOpts {
    pub(super) add_flags: VarFlags,
    pub(super) remove_flags: VarFlags,
    pub(super) int_base: Option<u8>,
    pub(super) float_fixed: Option<bool>,
    pub(super) float_prec: Option<u8>,
    pub(super) justify_width: Option<u16>,
    pub(super) global_flag: Option<bool>,
    pub(super) force_local: bool,
    pub(super) has_attr_flags: bool,
    pub(super) array: bool,
    pub(super) assoc: bool,
    pub(super) tied: bool,
    pub(super) untie_error: bool,
    pub(super) nameref: bool,
    pub(super) print_mode: bool,
    pub(super) print_one_per_line: bool,
    pub(super) functions: bool,
    pub(super) functions_names_only: bool,
    pub(super) func_trace: Option<bool>,
    pub(super) func_trace_local: Option<bool>,
    pub(super) pattern_mode: bool,
    pub(super) pattern_plus: bool,
    pub(super) unexport: bool,
}

/// `export [-pnap...] [name[=value] ...]`
pub(crate) fn builtin_export<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("export", args, VarFlags::EXPORT, false, state, world, host)
}

/// `readonly [-pap...] [name[=value] ...]`
pub(crate) fn builtin_readonly<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset(
        "readonly",
        args,
        VarFlags::READONLY,
        false,
        state,
        world,
        host,
    )
}

/// `local [opts] [name[=value] ...]`
pub(crate) fn builtin_local<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("local", args, VarFlags::empty(), true, state, world, host)
}

/// `typeset` / `declare`
pub(crate) fn builtin_typeset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset(
        "typeset",
        args,
        VarFlags::empty(),
        false,
        state,
        world,
        host,
    )
}

/// `integer [opts] [name[=value] ...]`
pub(crate) fn builtin_integer<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset(
        "integer",
        args,
        VarFlags::INTEGER,
        false,
        state,
        world,
        host,
    )
}

/// `float [opts] [name[=value] ...]`
pub(crate) fn builtin_float<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_typeset("float", args, VarFlags::FLOAT, false, state, world, host)
}

fn run_typeset<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    base_flags: VarFlags,
    force_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut opts = TypesetOpts {
        add_flags: base_flags,
        force_local,
        ..TypesetOpts::default()
    };
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"+" {
            opts.pattern_plus = true;
            idx += 1;
            continue;
        }
        if b.len() < 2 || (b[0] != b'-' && b[0] != b'+') {
            break;
        }
        let adding = b[0] == b'-';
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'g' => {
                    opts.global_flag = Some(adding);
                    opts.has_attr_flags = true;
                }
                b'x' => {
                    set_flag(&mut opts, VarFlags::EXPORT, adding);
                    opts.has_attr_flags = true;
                }
                b'r' => {
                    set_flag(&mut opts, VarFlags::READONLY, adding);
                    opts.has_attr_flags = true;
                }
                b'i' => {
                    set_flag(&mut opts, VarFlags::INTEGER, adding);
                    opts.has_attr_flags = true;
                    if adding {
                        opts.remove_flags |= VarFlags::FLOAT;
                    }
                    if let Some(base) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 2, 36) {
                        if adding {
                            opts.int_base = Some(base as u8);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'F' | b'E' => {
                    let is_fixed = b[ci] == b'F';
                    set_flag(&mut opts, VarFlags::FLOAT, adding);
                    opts.has_attr_flags = true;
                    if adding {
                        opts.remove_flags |= VarFlags::INTEGER;
                        opts.float_fixed = Some(is_fixed);
                    }
                    if let Some(p) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 0, 63) {
                        if adding {
                            opts.float_prec = Some(p as u8);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'a' => {
                    opts.array = adding;
                    set_flag(&mut opts, VarFlags::ARRAY, adding);
                    opts.has_attr_flags = true;
                }
                b'A' => {
                    opts.assoc = adding;
                    set_flag(&mut opts, VarFlags::ASSOC, adding);
                    opts.has_attr_flags = true;
                }
                b'U' => {
                    set_flag(&mut opts, VarFlags::UNIQUE, adding);
                    opts.has_attr_flags = true;
                }
                b'l' => {
                    set_flag(&mut opts, VarFlags::LOWERCASE, adding);
                    opts.has_attr_flags = true;
                }
                b'u' => {
                    set_flag(&mut opts, VarFlags::UPPERCASE, adding);
                    opts.has_attr_flags = true;
                }
                b'H' => {
                    set_flag(&mut opts, VarFlags::HIDE, adding);
                    opts.has_attr_flags = true;
                }
                b'h' => {
                    set_flag(&mut opts, VarFlags::HIDE_SPECIAL, adding);
                    opts.has_attr_flags = true;
                }
                b'P' if state.modules.is_loaded(b"zsh/param/private") => {
                    set_flag(&mut opts, VarFlags::PRIVATE, adding);
                    opts.has_attr_flags = true;
                }
                b'T' => {
                    if opts.functions {
                        opts.func_trace_local = Some(adding);
                    } else if adding {
                        opts.tied = true;
                    } else {
                        opts.untie_error = true;
                    }
                }
                b'n' => {
                    if cmd_name == "export" {
                        opts.unexport = adding;
                        if adding {
                            opts.add_flags.remove(VarFlags::EXPORT);
                            opts.remove_flags |= VarFlags::EXPORT;
                        }
                    } else {
                        opts.nameref = adding;
                    }
                }
                b'p' => {
                    opts.print_mode = adding;
                    if adding
                        && let Some(n) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 1, 1)
                    {
                        opts.print_one_per_line = n == 1;
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                b'f' => {
                    if cmd_name != "export" {
                        opts.functions = true;
                        if !adding {
                            opts.functions_names_only = true;
                        }
                    }
                }
                b'm' => {
                    opts.pattern_mode = true;
                    if !adding {
                        opts.pattern_plus = true;
                    }
                }
                b't' if opts.functions => {
                    opts.func_trace = Some(adding);
                }
                b't' => {
                    set_flag(&mut opts, VarFlags::TAGGED, adding);
                    opts.has_attr_flags = true;
                }
                b'L' | b'R' | b'Z' => {
                    let flag = match b[ci] {
                        b'L' => VarFlags::LEFT_JUSTIFY,
                        b'R' => VarFlags::RIGHT_JUSTIFY,
                        _ => VarFlags::ZERO_FILL,
                    };
                    set_flag(&mut opts, flag, adding);
                    opts.has_attr_flags = true;
                    if adding && flag == VarFlags::LEFT_JUSTIFY {
                        opts.remove_flags |= VarFlags::RIGHT_JUSTIFY;
                    } else if adding && flag == VarFlags::RIGHT_JUSTIFY {
                        opts.remove_flags |= VarFlags::LEFT_JUSTIFY;
                    }
                    if let Some(w) = parse_opt_num(b, ci, args, idx, &mut consumed_next, 0, 65535) {
                        if adding {
                            opts.justify_width = Some(w as u16);
                        }
                        if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
                            break;
                        }
                    }
                }
                _ => {
                    write_stderr(
                        world,
                        cmd_name,
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let rest = &args[idx..];
    if opts.functions {
        if (opts.func_trace.is_some() || opts.func_trace_local.is_some())
            && !rest.is_empty()
            && !opts.pattern_mode
        {
            return format::apply_function_trace_flags(
                rest,
                opts.func_trace,
                opts.func_trace_local,
                state,
            );
        }
        return list_functions(
            rest,
            opts.functions_names_only,
            opts.pattern_mode,
            state,
            world,
        );
    }
    if opts.untie_error {
        write_stderr(world, cmd_name, "use unset to remove tied variables");
        return Ok(ExitStatus::FAILURE);
    }
    if opts.tied {
        return handle_tied_typeset(cmd_name, rest, &opts, state, world);
    }

    let is_global = resolve_is_global(cmd_name, &opts, state);
    let make_local = opts.force_local || (!is_global && is_in_function(state));

    if opts.pattern_mode && !rest.is_empty() {
        if !opts.print_mode && (opts.has_attr_flags || opts.force_local) {
            return apply_typeset_pattern_decl(cmd_name, rest, &opts, make_local, state, world);
        }
        let pats: Vec<&[u8]> = rest.iter().map(SmallBytes::as_bytes).collect();
        let mode = if opts.print_mode {
            PrintVarMode::PatternPrintP {
                one_per_line: opts.print_one_per_line,
            }
        } else if opts.pattern_plus {
            PrintVarMode::PatternTypes
        } else {
            PrintVarMode::PatternAssign
        };
        return print_vars_with_mode(state, world, opts.add_flags, Some(&pats), "typeset ", mode);
    }
    if rest.is_empty() {
        if cmd_name == "export" || cmd_name == "readonly" {
            let posix = state.extra_option("posixbuiltins", false);
            let req = if cmd_name == "export" {
                VarFlags::EXPORT
            } else {
                VarFlags::READONLY
            };
            let prefix = if cmd_name == "export" {
                "export "
            } else {
                "readonly "
            };
            let mode = if opts.print_mode {
                PrintVarMode::ExportReadonlyP {
                    posix,
                    include_arrays: opts.array,
                }
            } else if posix {
                PrintVarMode::ExportReadonlyP {
                    posix: true,
                    include_arrays: opts.array,
                }
            } else {
                PrintVarMode::Normal
            };
            return print_vars_with_mode(state, world, req, None, prefix, mode);
        }
        let mode = if opts.print_mode {
            PrintVarMode::PatternPrintP {
                one_per_line: opts.print_one_per_line,
            }
        } else if opts.pattern_plus {
            PrintVarMode::BareTypesetPlus
        } else {
            PrintVarMode::BareTypeset
        };
        return print_vars_with_mode(state, world, opts.add_flags, None, "typeset ", mode);
    }
    if opts.print_mode {
        if (cmd_name == "export" || cmd_name == "readonly")
            && state.extra_option("posixbuiltins", false)
        {
            return apply_typeset_args(cmd_name, rest, &opts, make_local, state, world, host);
        }
        for arg in rest {
            ensure_special_tied_initialized(state, arg.as_bytes());
        }
        let names: Vec<&[u8]> = rest.iter().map(SmallBytes::as_bytes).collect();
        return print_vars_with_mode(
            state,
            world,
            VarFlags::empty(),
            Some(&names),
            "typeset ",
            PrintVarMode::ExplicitPrintP {
                one_per_line: opts.print_one_per_line,
            },
        );
    }

    apply_typeset_args(cmd_name, rest, &opts, make_local, state, world, host)
}

fn resolve_is_global(cmd_name: &str, opts: &TypesetOpts, state: &ShellState) -> bool {
    match opts.global_flag {
        Some(g) => g,
        None => {
            !opts.force_local
                && ((opts.add_flags.contains(VarFlags::EXPORT)
                    && state.extra_option("globalexport", true))
                    || (cmd_name == "readonly" && state.extra_option("posixbuiltins", false)))
        }
    }
}

fn set_flag(opts: &mut TypesetOpts, flag: VarFlags, adding: bool) {
    if adding {
        opts.add_flags |= flag;
        opts.remove_flags.remove(flag);
    } else {
        opts.remove_flags |= flag;
        opts.add_flags.remove(flag);
    }
}

pub(super) fn is_in_function(state: &ShellState) -> bool {
    state
        .scopes
        .frames
        .iter()
        .skip(GLOBAL_FRAME_IDX + 1)
        .any(|f| matches!(f.kind, ScopeKind::Function { .. }))
}

fn apply_typeset_args<W: OsWorld>(
    cmd_name: &str,
    rest: &[SmallBytes],
    opts: &TypesetOpts,
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let typeset_to_unset = state.extra_option("typesettounset", false);
    let typeset_silent = state.extra_option("typesetsilent", false);
    let mut status = ExitStatus::SUCCESS;

    for arg in rest {
        let (name_b, val_opt) = split_name_val(arg.as_bytes());
        if let Some(lb) = name_b.iter().position(|&b| b == b'[')
            && name_b.ends_with(b"]")
            && is_valid_ident(&name_b[..lb])
        {
            if !apply_typeset_subscript(
                cmd_name,
                &name_b[..lb],
                &name_b[lb + 1..name_b.len() - 1],
                val_opt.unwrap_or(b""),
                make_local,
                state,
                world,
            )? {
                status = ExitStatus::FAILURE;
            }
            continue;
        }
        if !is_valid_ident(name_b) {
            write_stderr(
                world,
                cmd_name,
                &format!("not valid identifier: {}", String::from_utf8_lossy(name_b)),
            );
            status = ExitStatus::FAILURE;
            continue;
        }

        if !make_local && !opts.add_flags.contains(VarFlags::HIDE_SPECIAL) {
            ensure_special_tied_initialized(state, name_b);
        }

        let sym = state.intern(name_b);

        if opts.nameref {
            if let Some(target_b) = val_opt {
                let target = state.intern(target_b);
                state.scopes.declare_nameref(sym, target, opts.add_flags);
            }
            continue;
        }

        if val_opt.is_none()
            && !opts.has_attr_flags
            && opts.add_flags.is_empty()
            && opts.remove_flags.is_empty()
            && opts.global_flag.is_none()
            && !make_local
            && !typeset_silent
            && matches!(cmd_name, "typeset" | "declare")
            && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        {
            let mut out = Vec::new();
            format_var_assign_only(state, name_b, slot, &mut out);
            write_all_fd(world, Fd::STDOUT, &out)?;
            continue;
        }

        let existing_in_target = if make_local {
            let tf = local_frame_idx(state);
            state.scopes.frames[tf].find_slot(sym).and_then(|si| {
                match &state.scopes.frames[tf].slots[si] {
                    ScopeCell::Slot(s) => Some(s),
                    _ => None,
                }
            })
        } else {
            state.scopes.get(sym, state.policy.scope_mode)
        };
        let existing_is_assoc = existing_in_target
            .and_then(|s| s.value.as_ref())
            .is_some_and(|v| matches!(v, Value::AssocArray(_)));
        let existing_is_arr = existing_in_target
            .and_then(|s| s.value.as_ref())
            .is_some_and(|v| matches!(v, Value::DenseArray(_) | Value::SparseArray(_)));

        let initial_val = match val_opt {
            Some(v) => Some(if opts.assoc {
                Value::AssocArray(FxHashMap::default())
            } else if opts.array {
                Value::DenseArray(vec![SmallBytes::from_slice(v)])
            } else if opts.add_flags.contains(VarFlags::INTEGER) {
                let n = if let Some(simple) = parse_int_arg(v) {
                    simple
                } else {
                    eval_arith_int_arg(v, state, world, host)?
                        .unwrap_or_else(|| Value::Scalar(SmallBytes::from_slice(v)).to_int())
                };
                Value::Integer(n)
            } else if opts.add_flags.contains(VarFlags::FLOAT) {
                Value::Float(Value::Scalar(SmallBytes::from_slice(v)).to_float())
            } else {
                Value::Scalar(SmallBytes::from_slice(v))
            }),
            None => {
                if opts.assoc {
                    if existing_is_assoc || typeset_to_unset {
                        None
                    } else {
                        Some(Value::AssocArray(FxHashMap::default()))
                    }
                } else if opts.array {
                    if existing_is_arr || typeset_to_unset {
                        None
                    } else {
                        Some(Value::DenseArray(Vec::new()))
                    }
                } else {
                    None
                }
            }
        };

        if make_local {
            let target_frame = local_frame_idx(state);
            let exists_in_local = state.scopes.frames[target_frame].find_slot(sym).is_some();
            let val_to_set = match initial_val {
                Some(v) => Some(v),
                None if exists_in_local => None,
                None if typeset_to_unset => None,
                None if name_b == b"OPTIND" => Some(Value::Integer(1)),
                None if opts.add_flags.contains(VarFlags::INTEGER) => Some(Value::Integer(0)),
                None if opts.add_flags.contains(VarFlags::FLOAT) => Some(Value::Float(0.0)),
                None => Some(Value::Scalar(SmallBytes::empty())),
            };
            let mut effective_add = match opts.int_base {
                Some(b) => opts.add_flags | encode_int_base(b),
                None => opts.add_flags,
            };
            if let Some(fixed) = opts.float_fixed {
                effective_add |= encode_float_fmt(fixed, opts.float_prec);
            }
            if let Err(err) = state.scopes.declare_local(sym, val_to_set, effective_add) {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
                continue;
            }
            if opts.int_base.is_some()
                || opts.float_fixed.is_some()
                || opts.justify_width.is_some()
                || !opts.remove_flags.is_empty()
                || opts.add_flags.contains(VarFlags::UNIQUE)
            {
                let mut clear = opts.remove_flags;
                if opts.int_base.is_some() {
                    clear |= VarFlags::from_bits_retain(INT_BASE_MASK);
                }
                if opts.float_fixed.is_some() {
                    clear |= VarFlags::from_bits_retain(FLOAT_FIXED_BIT);
                }
                if opts.float_prec.is_some() {
                    clear |= VarFlags::from_bits_retain(FLOAT_PREC_MASK);
                }
                let mut add_b = opts.int_base.map_or(VarFlags::empty(), encode_int_base);
                if let Some(fixed) = opts.float_fixed {
                    add_b |= encode_float_fmt(fixed, opts.float_prec);
                }
                let _ = update_slot_flags(state, sym, add_b, clear, opts.justify_width, true);
            }
        } else {
            let mode = state.policy.scope_mode;
            let already_exists = state.scopes.get(sym, mode).is_some();
            let is_global_explicit = opts.global_flag == Some(true);
            if let Some(val) = initial_val {
                let policy = state.policy.clone();
                let scope = if is_global_explicit {
                    AssignScope::Global
                } else {
                    AssignScope::Default
                };
                if let Err(err) = state.scopes.set_var(sym, val, scope, &policy) {
                    write_stderr(world, cmd_name, &err.to_string());
                    status = ExitStatus::FAILURE;
                    continue;
                }
            } else if !already_exists {
                let default_val = if typeset_to_unset {
                    None
                } else if opts.add_flags.contains(VarFlags::INTEGER) {
                    Some(Value::Integer(0))
                } else if opts.add_flags.contains(VarFlags::FLOAT) {
                    Some(Value::Float(0.0))
                } else if opts.add_flags.contains(VarFlags::READONLY)
                    && state.extra_option("posixbuiltins", false)
                {
                    None
                } else {
                    Some(Value::Scalar(SmallBytes::empty()))
                };
                if let Some(v) = default_val {
                    let policy = state.policy.clone();
                    let _ = state.scopes.set_var(sym, v, AssignScope::Global, &policy);
                } else {
                    let slot = VarSlot::new(sym, None, opts.add_flags);
                    state.scopes.frames[GLOBAL_FRAME_IDX]
                        .slots
                        .push(ScopeCell::Slot(slot));
                    state.scopes.frames[GLOBAL_FRAME_IDX].index = None;
                    state.scopes.frames[GLOBAL_FRAME_IDX].ensure_index();
                }
            }
            let mut effective_add = match opts.int_base {
                Some(b) => opts.add_flags | encode_int_base(b),
                None => opts.add_flags,
            };
            if let Some(fixed) = opts.float_fixed {
                effective_add |= encode_float_fmt(fixed, opts.float_prec);
            }
            let mut effective_remove = opts.remove_flags;
            if opts.int_base.is_some() {
                effective_remove |= VarFlags::from_bits_retain(INT_BASE_MASK);
            }
            if opts.float_fixed.is_some() {
                effective_remove |= VarFlags::from_bits_retain(FLOAT_FIXED_BIT);
            }
            if opts.float_prec.is_some() {
                effective_remove |= VarFlags::from_bits_retain(FLOAT_PREC_MASK);
            }
            if (!effective_add.is_empty()
                || !effective_remove.is_empty()
                || opts.justify_width.is_some())
                && let Err(err) = update_slot_flags(
                    state,
                    sym,
                    effective_add,
                    effective_remove,
                    opts.justify_width,
                    false,
                )
            {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
                continue;
            }
        }

        if name_b == b"PATH" {
            state.path_cache.clear();
        }
    }

    Ok(status)
}
